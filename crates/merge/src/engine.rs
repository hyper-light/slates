//! The merge engine on one node (§4.16 "The verdict", "Splice", "Commit"; D-27). A green volume
//! is written only by its merge task. Agents clone a version, edit their clone, seal it, and
//! `submit` an increment against a base version. An increment is the deriver's canonical ops
//! document (`crate::ops_doc::OpsDoc`, every §4.16 operation kind, paths interned, content named by
//! offsets into the sealed post-state) plus that post-state's bytes. The engine resolves the
//! document, maps each content edit forward through everything committed since the base, decides the
//! pure verdict, splices the accepted edits into a new version, and commits it. Conflicts are
//! byte-exact windows (each with its class) the agent rebases against; the merge task never stalls.
//!
//! Consuming the whole ops document (rather than one change per path) is what lets every operation
//! kind merge, and merge together: a file can be edited and chmod'd and xattr'd in one increment; a
//! rename carries the file's edits; a directory move is the deriver's child renames plus mkdir and
//! rmdir, so it merges with no special case here; a hard link is a namespace edge (its content
//! sharing is the volume's concern at apply time, §4.16, not the merge's). The deriver has already
//! composed each path's operations and resolved their intra-increment ordering, so the engine sees
//! a clean, canonical set and only has to decide it against the intervening history.
//!
//! The dimensions merge independently, the way the deriver composes them:
//! - **Content**: each net op's base range is mapped forward; a range disjoint from every
//!   intervening change is accepted at the shifted position, a range that meets one is a conflict
//!   unless the agent produced exactly the green's current bytes for that file (both made the same
//!   edit, which accepts).
//! - **Create / unlink**: a create conflicts with an intervening differing create, accepts an
//!   identical one, else creates; an unlink accepts (or is a no-op if already gone), and a
//!   delete/modify conflict guards an intervening edit.
//! - **Directory, mode, symlink, hard link, xattr**: each is a per-path (xattr: per path and name)
//!   value; two differing changes since the base conflict, an identical one accepts; a file and a
//!   non-file at one path is a type conflict; a directory is removed only once the increment's own
//!   removals empty it.
//!
//! This is the laptop-degenerate engine (R8): one green, one merge task, an in-memory version chain
//! and a `seen` set for idempotent retries. The same pipeline runs in a fleet, where the commit is
//! a fenced ledger-register entry to the green's candidate holders (§4.8, `crate::` is pure here)
//! and holders recompute the verdict before serving — those are the engine's remaining pieces
//! (owed). The per-path content history kept for base reconstruction is a full byte copy per change;
//! the design's chain shares it copy-on-write, the measured optimization (owed).
//!
//! **The state is persistent maps (A-534).** Each dimension's current values are a persistent radix tree
//! ([`crate::dims`]), so a green made at another green's version ([`Lineage::branch`]) shares every node of the other's
//! state and costs what changed since that version, never the tree (§4.17.1 item 4).
//!
//! **One history rule (A-534).** A key with no history has held its current value since version 0. A key's first
//! recorded change first records, at version 0, the value it held, when it held one; a key that appears records only
//! its appearance. So a green seeded from its origin records no history for the origin's keys (until 2026-11-19 every
//! origin key had a version-0 entry, which held a second copy of every origin file's bytes), a green made at another's
//! version starts with none, and every reader of a key's value at a version answers from the history when the key has
//! one and from the current value when it has none.
//!
//! **Copies (A-586).** `Copy` copies a path's tree by reference, as Subversion's copy makes a branch or a tag, recorded
//! once at its destination and never key by key: a key in a copied tree reads by the latest copy above it while it holds
//! what that copy gave it, and its first change after the copy records that value at the copy's version, as the one
//! history rule records a key's first change at version 0 (`copy`, its module docs).
//!
//! **Computed anywhere, committed by position (A-658; A-645).** The verdict and the rebase are pure functions of the
//! versions they are judged over (the work's base, the head and the deltas between them, none of which changes once
//! committed) and of the work: [`Green::compute`] and [`Green::rebase`] read the green and change nothing, so the owner
//! or any copy that holds those versions (a holder's replica, rebuilt from the chain's entries) computes the same
//! answer. A [`Computed`] holds nothing of the green that computed it and names the head it was computed against, the
//! position the owner checks before it appends (A-635's rule). The owner judging an increment is the owner computing it
//! at its own head, its rejected-result cache around the computation ([`Green::judge`]).

use crate::special::SpecialNode;

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use crate::dims::{Dim, Files, Xattrs};
use crate::ops_doc::{NodeOrigin, Op, OpKind, OpsDoc};
use crate::range::Range;
use crate::verdict::MergeConflictClass;

/// An increment's encoding under way ([`Increment::encode_step`]): its bytes so far and where it stands, and the buffer
/// it writes into.
///
/// **Its buffer never grows** (A-920, main's ruling of 2026-11-28 01:38). The encoding is measured first, a piece of
/// its ops document a unit, and its buffer reserved once at that exact length: written as it went, the buffer doubled
/// through 64 KiB to 2 MiB for an import's 1,250,037-byte increment, and each doubling freed the last on the shard, one
/// of them inside a landing step whose footprint fell 29.8 MB (1.19 ms off its CPU, debug). A buffer handed in
/// ([`IncrementEncoding::with_buffer`]) is written into when it holds the measured length, and otherwise set aside for
/// the caller to free where it chooses ([`IncrementEncoding::take_outgrown`]).
#[derive(Debug, Default)]
pub struct IncrementEncoding {
  out: Vec<u8>,
  stage: EncodeStage,
  /// Where the header left the document's length to fill in.
  at: usize,
  /// The encoding's exact length, once measured.
  measured: Option<usize>,
  /// The handed-in buffer, when it was too small for the measured length.
  outgrown: Option<Vec<u8>>,
}

impl IncrementEncoding {
  /// An encoding that writes into `buffer`, emptied, when its room holds the encoding's exact length.
  pub fn with_buffer(mut buffer: Vec<u8>) -> IncrementEncoding {
    buffer.clear();
    IncrementEncoding {
      out: buffer,
      ..IncrementEncoding::default()
    }
  }

  /// The encoding's exact length, once its measure has ended: the room its buffer was reserved at.
  pub fn measured(&self) -> Option<usize> {
    self.measured
  }

  /// The handed-in buffer, when it was too small for the measured length and a buffer of that length was made in its
  /// place: the caller's to free where it chooses.
  pub fn take_outgrown(&mut self) -> Option<Vec<u8>> {
    self.outgrown.take()
  }
}

/// Where an [`IncrementEncoding`] is.
#[derive(Debug)]
enum EncodeStage {
  /// Its ops document's length summed from this piece, and the sum so far: the measure the buffer is reserved by.
  Measure { piece: usize, doc: usize },
  /// Its id, base and the document length's place.
  Header,
  /// Its ops document, from this piece.
  Doc(usize),
  /// Its inline bytes, from this offset.
  Inline(usize),
  /// Its evidence references, from this one.
  Evidence(usize),
  /// Its named runs, from this one.
  Runs(usize),
}

impl Default for EncodeStage {
  fn default() -> Self {
    EncodeStage::Measure { piece: 0, doc: 0 }
  }
}

/// Format: the bytes of an increment's encoded document length (a `u64`, [`Increment::encode`]).
const DOC_LEN_BYTES: usize = 8;

/// An increment submitted against a base version: the deriver's ops document and the sealed
/// post-state its content operations' `src` offsets index into, and the evidence references the
/// submitter attached (§4.16 `Increment.evidence`: "opaque to slates" — a green with
/// `require_evidence` refuses an increment without any; the engine never reads them).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Increment {
  /// The increment's identity (`blake3` of its declared work).
  pub id: [u8; 32],
  /// The version it was based on.
  pub base: u64,
  /// The canonical ops document (every declared operation, paths interned).
  pub doc: OpsDoc,
  /// The sealed post-state bytes; a content op adds `post_state[src .. src + len]`.
  pub post_state: Vec<u8>,
  /// The evidence references (BLAKE3 identities, opaque here) the submitter attached.
  pub evidence: Vec<[u8; 32]>,
  /// The runs of the post-state named by identity rather than carried (A-760, `crate::named`): the post-state holds
  /// their bytes only once they are read ([`Increment::read_step`]).
  pub named: crate::named::Named,
}

/// Format: the width of one evidence reference (a BLAKE3 identity) in the increment encoding — the
/// divisor a declared evidence count is checked against before allocation.
const EVIDENCE_BYTES: usize = size_of::<[u8; 32]>();

impl Increment {
  /// Serializes the increment for the durable green chain (§4.16, §4.8): the identity, the base
  /// version, then the ops document and the post-state, each length-delimited, then the evidence
  /// references as a count and the identities. The db stores these bytes opaquely (it never parses
  /// a merge structure); the server encodes here on commit and decodes on recovery. Little-endian
  /// and length-delimited so [`Increment::decode`] is exact.
  pub fn encode(&self) -> Vec<u8> {
    let doc = self.doc.encode();
    let mut out = Vec::with_capacity(self.encoded_len_with(doc.len()));
    out.extend_from_slice(&self.id);
    out.extend_from_slice(&self.base.to_le_bytes());
    out.extend_from_slice(&(doc.len() as u64).to_le_bytes());
    out.extend_from_slice(&doc);
    let inline = self.inline_post_state();
    out.extend_from_slice(&(inline.len() as u64).to_le_bytes());
    out.extend_from_slice(inline);
    out.extend_from_slice(&(self.evidence.len() as u64).to_le_bytes());
    for reference in &self.evidence {
      out.extend_from_slice(reference);
    }
    // The named runs (A-760) follow only when there are any, so a work naming none encodes as before.
    if !self.named.is_empty() {
      out.extend_from_slice(&(self.named.runs.len() as u64).to_le_bytes());
      for run in &self.named.runs {
        out.extend_from_slice(&run.identity.hash);
        out.extend_from_slice(&run.identity.len.to_le_bytes());
        out.extend_from_slice(&run.offset.to_le_bytes());
        out.extend_from_slice(&run.len.to_le_bytes());
      }
    }
    out
  }

  /// Begins encoding this increment cooperatively a bounded copy slice at a time
  /// ([`IncrementEncoder::step`]), producing bytes identical to [`Increment::encode`] without
  /// zero-filling or copying a large post-state in one shard turn.
  pub fn begin_encode(&self) -> IncrementEncoder {
    let doc_len = self.doc.encoded_len();
    let total = self.encoded_len_with(doc_len);
    IncrementEncoder {
      inner: IncrementEncoding {
        out: Vec::with_capacity(total),
        stage: EncodeStage::Header,
        at: 0,
        measured: Some(total),
        outgrown: None,
      },
      done: false,
    }
  }

  /// [`Increment::encode`] taken a slice at a time (A-920 6b: an import's revision of 9,000 files encoded whole in its
  /// landing's entry step), from `encoding` ([`IncrementEncoding::default`] or [`IncrementEncoding::with_buffer`]), a unit
  /// at least, until `spent`: its ops document measured a piece a unit and its buffer reserved at the exact length
  /// (A-920, [`IncrementEncoding`]'s "Its buffer never grows"), then its header,
  /// its ops document a piece a unit ([`crate::ops_doc::OpsDoc::encode_piece`], its length filled in once every piece
  /// is written), its inline bytes `chunk` a unit, then each evidence reference and named run a unit. Once it ends,
  /// [`Increment::encode`]'s bytes.
  pub fn encode_step(
    &self,
    encoding: &mut IncrementEncoding,
    chunk: usize,
    spent: &mut dyn FnMut() -> bool,
  ) -> Option<Vec<u8>> {
    loop {
      if !self.encode_unit(encoding, chunk.max(1)) {
        return Some(core::mem::take(&mut encoding.out));
      }
      if spent() {
        return None;
      }
    }
  }

  /// One unit of [`Increment::encode_step`]'s measure, at the ops document's `piece` with `doc` bytes summed before it:
  /// the piece's length added, or past the last piece, the buffer reserved at the encoding's exact length (the handed-in
  /// one set aside when it is too small) and the header next.
  fn measure_unit(&self, encoding: &mut IncrementEncoding, (piece, doc): (usize, usize)) {
    encoding.stage = match self.doc.piece_len(piece) {
      Some(len) => EncodeStage::Measure {
        piece: piece.saturating_add(1),
        doc: doc.saturating_add(len),
      },
      None => {
        let exact = self.encoded_len_with(doc);
        if encoding.out.capacity() < exact {
          let small = core::mem::replace(&mut encoding.out, Vec::with_capacity(exact));
          encoding.outgrown = (small.capacity() > 0).then_some(small);
        }
        encoding.measured = Some(exact);
        EncodeStage::Header
      }
    };
  }

  /// One unit of [`Increment::encode_step`]: whether any is left.
  fn encode_unit(&self, encoding: &mut IncrementEncoding, chunk: usize) -> bool {
    if let EncodeStage::Measure { piece, doc } = encoding.stage {
      self.measure_unit(encoding, (piece, doc));
      return true;
    }
    let IncrementEncoding { out, stage, at, .. } = encoding;
    match stage {
      // Measured above: this unit is the measure's.
      EncodeStage::Measure { .. } => {}
      EncodeStage::Header => {
        out.extend_from_slice(&self.id);
        out.extend_from_slice(&self.base.to_le_bytes());
        *at = out.len();
        out.extend_from_slice(&0u64.to_le_bytes());
        *stage = EncodeStage::Doc(0);
      }
      EncodeStage::Doc(piece) => {
        if self.doc.encode_piece(*piece, out) {
          *piece = piece.saturating_add(1);
        } else {
          // The document's length, now that its pieces are written, where the header left its place.
          let doc = out.len().saturating_sub(at.saturating_add(DOC_LEN_BYTES));
          if let Some(place) = out.get_mut(*at..at.saturating_add(DOC_LEN_BYTES)) {
            place.copy_from_slice(&(doc as u64).to_le_bytes());
          }
          let inline = self.inline_post_state();
          out.extend_from_slice(&(inline.len() as u64).to_le_bytes());
          *stage = EncodeStage::Inline(0);
        }
      }
      EncodeStage::Inline(from) => {
        let inline = self.inline_post_state();
        let to = from.saturating_add(chunk).min(inline.len());
        out.extend_from_slice(inline.get(*from..to).unwrap_or_default());
        *from = to;
        if to >= inline.len() {
          out.extend_from_slice(&(self.evidence.len() as u64).to_le_bytes());
          *stage = EncodeStage::Evidence(0);
        }
      }
      EncodeStage::Evidence(next) => match self.evidence.get(*next) {
        Some(reference) => {
          out.extend_from_slice(reference);
          *next = next.saturating_add(1);
        }
        None if self.named.is_empty() => return false,
        None => {
          out.extend_from_slice(&(self.named.runs.len() as u64).to_le_bytes());
          *stage = EncodeStage::Runs(0);
        }
      },
      EncodeStage::Runs(next) => {
        let Some(run) = self.named.runs.get(*next) else {
          return false;
        };
        out.extend_from_slice(&run.identity.hash);
        out.extend_from_slice(&run.identity.len.to_le_bytes());
        out.extend_from_slice(&run.offset.to_le_bytes());
        out.extend_from_slice(&run.len.to_le_bytes());
        *next = next.saturating_add(1);
      }
    }
    true
  }

  /// The post-state's inline bytes: the post-state itself, since a named run's bytes are read into a buffer of their
  /// own (A-760, `crate::named::Read`).
  fn inline_post_state(&self) -> &[u8] {
    &self.post_state
  }

  /// The post-state as the engine reads it: the inline bytes, then each named run's as read (A-760).
  pub fn post(&self) -> crate::named::Post<'_> {
    crate::named::Post::of(&self.post_state, &self.named.read, &self.named.runs)
  }

  /// The bytes of the `at`th named run read so far (A-760): what a turn's reader measures its progress by.
  pub fn read_run(&self, at: usize) -> Option<&[u8]> {
    self.named.read.run_known(at)
  }

  /// Names `run` as the post-state's next bytes (A-760): the offset an op's `src` gives them.
  pub fn push_named(&mut self, run: crate::named::NamedRun) -> Option<u64> {
    self.named.inline_len = u64::try_from(self.post_state.len()).ok()?;
    let src = self.named.inline_len.checked_add(self.named.len())?;
    self.named.runs.push(run);
    Some(src)
  }

  /// The first named run whose bytes are not all read yet (A-760): none once the post-state is whole.
  pub fn unread(&self) -> Option<&crate::named::NamedRun> {
    self.unread_among(&[])
  }

  /// Which of its named runs a replay of its chain entry reads (A-887; main 01a20182's ruling of 2026-11-24 02:17, one
  /// rule for A-760's replay): every run but one the entry's apply names whole, by its place, true where it is read. A
  /// run is named whole where a file the entry creates or splices is made of it alone whatever the file's length before
  /// (one operation adds bytes, from the run's first byte to its last, and the file's length after is that run's for
  /// any base), the run its object whole; and no other change of the entry, nor a payload of its document (an
  /// attribute's value, a node's, a link's), reads a byte of it. The apply keeps no byte of such a file
  /// (`Green::set_file`'s `insert_named`), so a replay that read the run would bring its text back only to drop it. A
  /// file whose length after depends on its base is read, as the apply may make it.
  pub fn replay_reads(&self, applied: &[crate::chain_entry::Applied]) -> Vec<bool> {
    // One choice, the stepped one's ([`ReplayReads`]), taken to its end here.
    let mut choosing = ReplayReads::default();
    while !choosing.step(self, applied) {}
    choosing.into_reads()
  }

  /// The files its chain entry's apply names whole ([`Increment::replay_reads`]'s rule), each with the object it is the
  /// whole of: what a recovery's plan holds named after the entry (A-887).
  pub fn named_whole_files(
    &self,
    applied: &[crate::chain_entry::Applied],
  ) -> Vec<(String, crate::named::Identity)> {
    let changed = changed_files(applied);
    self
      .named_wholes(&changed)
      .into_iter()
      .filter_map(|(change, run)| {
        let (path, _, _) = changed.get(change)?;
        let run = self.named.runs.get(run)?;
        Some(((*path).to_owned(), run.identity))
      })
      .collect()
  }

  /// Each run's place in the post-state's address space, from its first byte to past its last.
  fn run_spans(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
    let mut start = u64::try_from(self.post_state.len()).unwrap_or(u64::MAX);
    self.named.runs.iter().map(move |run| {
      let span = (start, start.saturating_add(run.len));
      start = span.1;
      span
    })
  }

  /// Each change of `changed` that makes its file of one run alone whatever its base, the run its object whole: the
  /// change's place and the run's.
  fn named_wholes(&self, changed: &[(&str, &[Op], bool)]) -> Vec<(usize, usize)> {
    let spans: Vec<(u64, u64)> = self.run_spans().collect();
    let mut wholes = Vec::new();
    for (change, (_, ops, created)) in changed.iter().enumerate() {
      let Some(op) = whole_adding_op(ops, *created) else {
        continue;
      };
      // The run beginning where the operation reads, found by halving the ascending spans.
      let Ok(run) = spans.binary_search_by_key(&op.src, |span| span.0) else {
        continue;
      };
      let whole = self.named.runs.get(run).is_some_and(|named| {
        op.len == named.len && named.offset == 0 && named.len == named.identity.len
      });
      if whole {
        wholes.push((change, run));
      }
    }
    wholes
  }

  /// [`Increment::unread`] among the runs `wanted` marks by place (a replay's, `Green::replay_reads`); every run where
  /// `wanted` does not reach it.
  pub fn unread_among(&self, wanted: &[bool]) -> Option<&crate::named::NamedRun> {
    // From the first run not read whole: the runs before it are, so where every run is it answers with no walk (A-920:
    // a landing's every apply scanned its 9,000 runs, all read).
    let whole = self.named.read.whole_runs();
    self
      .named
      .runs
      .iter()
      .enumerate()
      .skip(whole)
      .find_map(|(at, run)| {
        let read = self.named.read.read_len(at);
        let wants = wanted.get(at).copied().unwrap_or(true);
        (wants && u64::try_from(read).unwrap_or(u64::MAX) < run.len).then_some(run)
      })
  }

  /// Reads the next at most `slice` bytes of the named runs from `objects` (A-760; a step of the owner's, its copy
  /// slice), each run into a buffer of its own reserved once at the run's length (a large one is mapped, its pages made
  /// only as they are written): whether every run is read. A refused read appends nothing.
  pub fn read_step(
    &mut self,
    objects: &impl crate::named::Objects,
    slice: u64,
  ) -> Result<bool, crate::named::ObjectMissing> {
    self.read_step_among(objects, slice, &[])
  }

  /// [`Increment::read_step`] over the runs `wanted` marks by place (a replay's, `Green::replay_reads`): whether every
  /// one of them is read. A run `wanted` does not reach is read.
  ///
  /// One call reads on from the first run unread into the next, run after run, until its `slice` is spent, so reading
  /// R runs whole takes calls in proportion to their bytes over the slice, never one a run; and a call walks the runs
  /// once. Read a run a call, each call searching every run twice, a revision of 6,000 named files read in 713 ms on a
  /// debug build against 168 ms for 3,000 (quadratic), one step of an import's staging.
  pub fn read_step_among(
    &mut self,
    objects: &impl crate::named::Objects,
    slice: u64,
    wanted: &[bool],
  ) -> Result<bool, crate::named::ObjectMissing> {
    let mut budget = slice.max(1);
    // From the first run not read whole: every run before it is (A-920: from the first run each call, a revision of 9,000
    // runs read over many slices walked the runs read before at every one).
    let mut at = self.named.read.whole_runs();
    while let Some(run) = self.named.runs.get(at).copied() {
      self.named.read.visit();
      let read = self.named.read.read_len(at);
      let read = u64::try_from(read).unwrap_or(u64::MAX);
      if !wanted.get(at).copied().unwrap_or(true) || read >= run.len {
        at = at.saturating_add(1);
        continue;
      }
      // A run still owed, and nothing of the slice left for it.
      if budget == 0 {
        return Ok(false);
      }
      let took = self.read_into_run(objects, (at, run), budget)?;
      budget = budget.saturating_sub(took);
    }
    Ok(true)
  }

  /// Reads the next at most `budget` bytes of run `at` (`run`) from `objects` into its buffer, reserved once at the
  /// run's length: the bytes read. A refused read appends nothing.
  fn read_into_run(
    &mut self,
    objects: &impl crate::named::Objects,
    (at, run): (usize, crate::named::NamedRun),
    budget: u64,
  ) -> Result<u64, crate::named::ObjectMissing> {
    let missing = crate::named::ObjectMissing {
      identity: run.identity,
    };
    let done = self.named.read.read_len(at);
    let take = run
      .len
      .saturating_sub(u64::try_from(done).map_err(|_| missing)?)
      .min(budget);
    let room = usize::try_from(take).map_err(|_| missing)?;
    let total = usize::try_from(self.named.runs.total()).map_err(|_| missing)?;
    let into = self
      .named
      .read
      .next_room((at, total), room)
      .ok_or(missing)?;
    let from = run
      .offset
      .saturating_add(u64::try_from(done).map_err(|_| missing)?);
    let refused = objects.read(&run.identity, from, into).err();
    self.named.read.settle(at, (room, refused.is_none()));
    self.named.read.advance_whole(&self.named.runs);
    if let Some(refused) = refused {
      return Err(refused);
    }
    Ok(take)
  }

  /// The length of [`Increment::encode`]'s bytes, without making them: what a caller sizing an entry by it needs (A-728
  /// part 5: a push encoded each increment once only to read this length, a revision's bytes each time). Zero allocation:
  /// computes the ops document's exact encoded length directly (`OpsDoc::encoded_len`, Wave 8.2A).
  pub fn encoded_len(&self) -> usize {
    self.encoded_len_with(self.doc.encoded_len())
  }

  /// [`Increment::encoded_len`] given the ops document's encoded length.
  fn encoded_len_with(&self, doc: usize) -> usize {
    [
      self.id.len(),
      size_of::<u64>(), // the base version
      size_of::<u64>(), // the ops document's length
      size_of::<u64>(), // the post-state's length
      size_of::<u64>(), // the evidence count
      doc,
      self.inline_post_state().len(),
      self.evidence.len().saturating_mul(EVIDENCE_BYTES),
      if self.named.is_empty() {
        0
      } else {
        size_of::<u64>().saturating_add(
          self
            .named
            .runs
            .len()
            .saturating_mul(crate::named::RUN_BYTES),
        )
      },
    ]
    .into_iter()
    .fold(0, usize::saturating_add)
  }

  /// Decodes an increment persisted by [`Increment::encode`] — the inverse used to replay a green's
  /// chain on recovery. Every length is bounds-checked against the bytes that remain before it is
  /// read (a torn db entry never allocates a wild length; a wild evidence count is refused before
  /// its table is reserved), and any malformation is a typed [`crate::ops_doc::DocDecodeError`], never a panic.
  pub fn decode(bytes: &[u8]) -> Result<Increment, crate::ops_doc::DocDecodeError> {
    use crate::ops_doc::{DocDecodeError, OpsDoc, Reader};
    let mut reader = Reader::new(bytes);
    let mut id = [0u8; 32];
    let id_len = id.len();
    id.copy_from_slice(reader.bytes(id_len)?);
    let base = reader.u64()?;
    let doc_len = usize::try_from(reader.u64()?).map_err(|_| DocDecodeError::Truncated)?;
    let doc = OpsDoc::decode(reader.bytes(doc_len)?)?;
    let post_len = usize::try_from(reader.u64()?).map_err(|_| DocDecodeError::Truncated)?;
    let post_state = reader.bytes(post_len)?.to_vec();
    for op in doc.ops.iter().filter(|op| op.kind == OpKind::Mknod) {
      special_payload(&doc, crate::named::Post::inline(&post_state), op)?;
    }
    let evidence_count = usize::try_from(reader.u64()?).map_err(|_| DocDecodeError::Truncated)?;
    if evidence_count > reader.remaining() / EVIDENCE_BYTES {
      return Err(DocDecodeError::Truncated);
    }
    let mut evidence = Vec::with_capacity(evidence_count);
    for _ in 0..evidence_count {
      let mut reference = [0u8; 32];
      reference.copy_from_slice(reader.bytes(EVIDENCE_BYTES)?);
      evidence.push(reference);
    }
    let named = decode_named(&mut reader, post_state.len())?;
    if !reader.is_empty() {
      return Err(DocDecodeError::TrailingBytes);
    }
    Ok(Increment {
      id,
      base,
      doc,
      post_state,
      evidence,
      named,
    })
  }
}

/// The named runs after an increment's evidence (A-760), none where the bytes end there; each run's count checked
/// against the bytes left before its table is reserved.
fn decode_named(
  reader: &mut crate::ops_doc::Reader<'_>,
  inline: usize,
) -> Result<crate::named::Named, crate::ops_doc::DocDecodeError> {
  use crate::named::{Identity, Named, NamedRun, RUN_BYTES};
  use crate::ops_doc::DocDecodeError;
  if reader.is_empty() {
    return Ok(Named::default());
  }
  // Fewer bytes than a count are no table: trailing bytes, as before runs were named.
  if reader.remaining() < size_of::<u64>() {
    return Err(DocDecodeError::TrailingBytes);
  }
  let count = usize::try_from(reader.u64()?).map_err(|_| DocDecodeError::Truncated)?;
  if count == 0 || count > reader.remaining() / RUN_BYTES {
    return Err(DocDecodeError::Truncated);
  }
  let mut runs = crate::named::RunTable::default();
  for _ in 0..count {
    let mut hash = [0u8; 32];
    let hash_len = hash.len();
    hash.copy_from_slice(reader.bytes(hash_len)?);
    let len = reader.u64()?;
    let offset = reader.u64()?;
    let run_len = reader.u64()?;
    if offset.checked_add(run_len).is_none_or(|end| end > len) {
      return Err(DocDecodeError::Truncated);
    }
    runs.push(NamedRun {
      identity: Identity { hash, len },
      offset,
      len: run_len,
    });
  }
  Ok(Named {
    inline_len: u64::try_from(inline).map_err(|_| DocDecodeError::Truncated)?,
    runs,
    read: crate::named::Read::default(),
  })
}

/// A conflict window: the file, the range (base coordinates) that met an intervening change, and
/// the class of the conflict.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConflictWindow {
  /// The file.
  pub path: String,
  /// The conflicting range (a zero-length anchor for a whole-path namespace conflict).
  pub range: Range,
  /// The class of the conflict.
  pub class: MergeConflictClass,
}

/// The result of a submit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
  /// The increment was merged; the green's new head version.
  Accepted {
    /// The committed version.
    version: u64,
  },
  /// The increment was accepted and changed nothing: every operation it declared was already at the head, the same edit
  /// or a convergent one (D-27's "identical" verdict, A-782). It is committed as the next version, as an accept is, so a
  /// retry and the chain's replay answer alike; the version's effects are empty. Appended.
  Identical {
    /// The committed version.
    version: u64,
  },
  /// The increment conflicts; the windows to rebase against.
  Conflict {
    /// The conflicting windows.
    windows: Vec<ConflictWindow>,
  },
  /// The increment's base is below the version the green's chain was checkpointed at
  /// ([`Green::checkpoint`]): the deltas it would be mapped through are folded away, so it is never judged. No live
  /// reader is below that version (the service checkpoints at the reachable floor), so a caller meets this only with a
  /// base no longer anyone's; the service answers it `UnknownBase`. Or the base is past the head, a version the green
  /// never made, never judged as if the work were based at the head (A-658).
  BaseUnavailable {
    /// The increment's base.
    base: u64,
    /// The oldest base the green still judges.
    floor: u64,
  },
  /// A copy the increment declares is refused before any verdict, typed ([`CopyRefusal`]; main's ruling of
  /// 2026-11-20): no concurrent change caused it, so it is no conflict and no rebase answers it.
  CopyRefused {
    /// The copy's destination.
    path: String,
    /// Why.
    case: CopyRefusal,
  },
  /// A named run of the work's post-state is not read yet (A-760, `crate::named`): refused before any verdict, typed,
  /// never judged over missing bytes; its owner reads the runs first ([`Increment::read_step`]).
  ContentUnread {
    /// The run's object.
    identity: crate::named::Identity,
  },
}

/// Why [`Green::materialize`] refused a build, nothing applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unmaterialized {
  /// The green owes no push.
  NothingOwed,
  /// The work is not the owed push's: based elsewhere, or committing as another version.
  OtherWork,
  /// The work did not accept against the green's base.
  NotAccepted,
}

/// A verdict reached and held, not yet committed (A-635; §4.17.1 "A push is a work"): an increment this green accepted,
/// its effects kept until [`Green::commit_judged`] commits them as the version after the head it was judged at. A push
/// judges each of its greens' works so, and commits them only once every one of them accepted: git's atomic push ("Either
/// all refs are updated or none") and every Mercurial push, with nothing applied before. It commits into the green that
/// judged it, which its caller names: the engine has no name of its own.
pub struct Judged {
  /// The increment it judged.
  id: [u8; 32],
  /// The head it was judged at.
  at: u64,
  /// The accepted effects, applied at the commit.
  effects: Vec<Effect>,
  /// What the verdict resolved the increment to (`crate::chain_entry`).
  applied: Vec<crate::chain_entry::Applied>,
  /// The increment's post-state, from which the commit makes each mapped file ([`Effect::SetContent`]): its added bytes
  /// only, never a file.
  post_state: Vec<u8>,
  /// Its named runs' bytes, taken from the work ([`Green::judge_named`], A-760), one buffer for them all.
  read: crate::named::Read,
  /// Its named runs, which name the objects a file made whole of one is named for (A-760 (b), [`Green::name_of`]).
  runs: crate::named::RunTable,
  /// Its files made so far, a slice a step before the commit ([`Green::make_step`], A-760).
  making: Making,
  /// Whether its judge checked the reads its commit makes ([`Green::commit_reads`]); else its commit checks them a
  /// slice at a time ([`Green::judge_named_reads_later`], A-920 piece 3a).
  reads_checked: bool,
}

pub use crate::dims::NameHold;

/// How many tracked greens' blocks were dropped with a hold still live in this process (A-760 (b) 4d): a leaked hold's
/// bug signal, zero in every correct use, since the owner gives them back first ([`Green::give_back_name_holds`]).
pub fn dropped_with_name_holds() -> u64 {
  crate::dims::dropped_with_holds()
}

/// A file's current content as a reader outside the engine takes it (A-760 (b) 4b, main 01a20182's ruling of
/// 2026-11-23): its bytes, lent, or, for a file the green holds by its content-plane object alone (piece 4d), that
/// object's name, which the reader reads through its own plane. Only a Subversion green holds a file so; a reader of a
/// green of another tool refuses a named file typed ([`Content::bytes`] names it). A file at a version is a
/// [`ContentAt`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Content<'a> {
  /// The file's bytes, lent.
  Bytes(&'a [u8]),
  /// The object the file's bytes are the whole of, whose bytes the green does not hold.
  Named(crate::named::Identity),
}

impl<'a> Content<'a> {
  /// The file's length, read off its bytes or its name.
  pub fn len(&self) -> u64 {
    match self {
      Content::Bytes(bytes) => u64::try_from(bytes.len()).unwrap_or(u64::MAX),
      Content::Named(identity) => identity.len,
    }
  }

  /// Whether the file is empty.
  pub fn is_empty(&self) -> bool {
    self.len() == 0
  }

  /// The file's bytes, or the object it is held by when the green holds none: what a reader with no plane refuses.
  pub fn bytes(self) -> Result<&'a [u8], crate::named::Identity> {
    match self {
      Content::Bytes(bytes) => Ok(bytes),
      Content::Named(identity) => Err(identity),
    }
  }

  /// The file's length and the plain BLAKE3 of its bytes, its identity entry's (A-873): read off its name, or hashed.
  pub fn digest(&self) -> (u64, [u8; 32]) {
    match self {
      Content::Bytes(bytes) => (self.len(), *blake3::hash(bytes).as_bytes()),
      Content::Named(identity) => (identity.len, identity.hash),
    }
  }
}

/// A file's content at a version ([`Content`]'s, read off the history where the file changed since): its bytes, lent
/// from the head or copied, or the object's name for a file held by it alone (A-760 (b) 4b), a page's range of it for a
/// page ([`Green::content_page_at`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContentAt<'a> {
  /// The file's bytes, lent or copied.
  Bytes(Cow<'a, [u8]>),
  /// The object the file's bytes are the whole of, whose bytes the green does not hold.
  Named(crate::named::Identity),
}

impl<'a> ContentAt<'a> {
  /// The file's length, read off its bytes or its name (a page's: the page's bytes).
  pub fn len(&self) -> u64 {
    match self {
      ContentAt::Bytes(bytes) => u64::try_from(bytes.len()).unwrap_or(u64::MAX),
      ContentAt::Named(identity) => identity.len,
    }
  }

  /// Whether it is empty.
  pub fn is_empty(&self) -> bool {
    self.len() == 0
  }

  /// [`Content::digest`] of the file at the version.
  pub fn digest(&self) -> (u64, [u8; 32]) {
    match self {
      ContentAt::Bytes(bytes) => (self.len(), *blake3::hash(bytes).as_bytes()),
      ContentAt::Named(identity) => (identity.len, identity.hash),
    }
  }

  /// The bytes, or the object they are held by when the green holds none ([`Content::bytes`]).
  pub fn into_bytes(self) -> Result<Cow<'a, [u8]>, crate::named::Identity> {
    match self {
      ContentAt::Bytes(bytes) => Ok(bytes),
      ContentAt::Named(identity) => Err(identity),
    }
  }
}

impl<'a> From<Content<'a>> for ContentAt<'a> {
  fn from(content: Content<'a>) -> ContentAt<'a> {
    match content {
      Content::Bytes(bytes) => ContentAt::Bytes(Cow::Borrowed(bytes)),
      Content::Named(identity) => ContentAt::Named(identity),
    }
  }
}

/// A held verdict's files made a copy slice a step before its commit ([`Green::make_step`], A-760): the files a run
/// makes whole, found at the first step; the next effect to look at; the file under way.
#[derive(Default)]
struct Making {
  /// The files a run makes whole and their runs, once found.
  wholes: Option<Vec<(usize, usize)>>,
  /// The files named for the object they are made the whole of, once found ([`named_files`]).
  names: Option<Vec<(usize, crate::named::Identity)>>,
  /// The next effect to look at.
  next: usize,
  /// The file under way.
  /// Boxed: a verdict is held in [`Judgment::Accepted`] beside small variants, and the file under way is the most of
  /// it (clippy's `large_enum_variant`, 2026-11-22, once A-866 added the names).
  current: Option<Box<FileMaking>>,
}

/// One file under way ([`Making`]): its place among the effects, its bytes as pieces of its base and the post-state,
/// how far they are copied, and the bytes so far (reserved at the file's length once).
struct FileMaking {
  place: usize,
  segments: Vec<Segment>,
  segment: usize,
  offset: u64,
  out: Vec<u8>,
}

/// A piece of a file being made: a range of its base, or of the work's post-state.
#[derive(Clone, Copy)]
pub(crate) enum Segment {
  /// `len` bytes of the base from `start`.
  Base { start: u64, len: u64 },
  /// `len` bytes of the post-state from `src`.
  Post { src: u64, len: u64 },
}

/// What one [`Green::make_step`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Made {
  /// Whether every file is made, so the commit copies nothing.
  pub done: bool,
  /// The bytes this step copied: at most its slice.
  pub copied: u64,
}

/// Cooperative sliced encoder producing bytes identical to [`Increment::encode`] without copying
/// a multi-megabyte or 1 GiB post-state in a single shard turn, backed by [`IncrementEncoding`].
pub struct IncrementEncoder {
  inner: IncrementEncoding,
  done: bool,
}

impl IncrementEncoder {
  /// Advances encoding of `inc` by at most `slice_bytes` (at least one unit), returning `true`
  /// once the encoding is complete and ready for [`IncrementEncoder::finish`].
  pub fn step(&mut self, inc: &Increment, slice_bytes: u64) -> bool {
    if self.done {
      return true;
    }
    let budget = usize::try_from(slice_bytes.max(1)).unwrap_or(usize::MAX);
    let start = self.inner.out.len();
    while inc.encode_unit(&mut self.inner, budget) {
      if self.inner.out.len().saturating_sub(start) >= budget {
        return false;
      }
    }
    self.done = true;
    true
  }

  /// Returns the completed encoded bytes once [`IncrementEncoder::step`] returned `true`.
  pub fn finish(self) -> Vec<u8> {
    self.inner.out
  }
}

/// Cooperative sliced checkpoint encoder ([`Green::begin_checkpoint_encode`]): streams carried
/// file bytes directly from the green's content history into a single pre-sized encoding buffer a
/// `slice_bytes` slice at a time, eliminating both the synchronous 1 GiB clone (`Checkpoint.files`)
/// and the 450+ ms single-poll encode stall on large greens while producing bytes bit-for-bit
/// identical to [`Green::checkpoint`] followed by [`crate::checkpoint::Checkpoint::into_encoded`].
pub struct CheckpointEncoder {
  at: u64,
  meta: Option<crate::checkpoint::Checkpoint>,
  planned_files: Vec<crate::checkpoint::PlannedFile>,
  next_file: usize,
  file_off: usize,
  header_written: bool,
  out: Vec<u8>,
}

impl CheckpointEncoder {
  /// Advances encoding by at most `slice_bytes` (at least one entry/slice) against `green`.
  /// Returns `Some(true)` once the encoding is complete and ready for [`CheckpointEncoder::finish`],
  /// `Some(false)` when more slices remain, or `None` if `green` folded past the checkpoint
  /// version before encoding completed.
  pub fn step(&mut self, green: &Green, slice_bytes: u64) -> Option<bool> {
    if green.folded_below > self.at || green.owed.is_some() || self.at > green.head() {
      return None;
    }
    let budget = usize::try_from(slice_bytes.max(1)).unwrap_or(usize::MAX);
    let mut written = 0usize;
    while self.next_file < self.planned_files.len() && (written == 0 || written < budget) {
      let left = budget.saturating_sub(written).max(1);
      written = written.saturating_add(self.step_one_file(green, left)?);
    }
    if self.next_file < self.planned_files.len() {
      return Some(false);
    }
    if let Some(meta) = self.meta.take() {
      meta.encode_suffix_into(&mut self.out);
    }
    Some(true)
  }

  /// Writes one slice (up to `budget` bytes) of `self.planned_files[self.next_file]` into `self.out`.
  fn step_one_file(&mut self, green: &Green, budget: usize) -> Option<usize> {
    let Some(entry) = self.planned_files.get(self.next_file) else {
      return Some(0);
    };
    if !self.header_written {
      crate::checkpoint::Checkpoint::encode_file_header(&mut self.out, entry);
      self.header_written = true;
    }
    let Some(total_len) = entry.len else {
      self.next_file = self.next_file.saturating_add(1);
      self.file_off = 0;
      self.header_written = false;
      return Some(1);
    };
    let end = self.file_off.saturating_add(budget).min(total_len);
    let wrote = if end > self.file_off {
      green.append_history_slice(&entry.key, self.at, (self.file_off, end), &mut self.out)?
    } else {
      0
    };
    self.file_off = end;
    if self.file_off >= total_len {
      self.next_file = self.next_file.saturating_add(1);
      self.file_off = 0;
      self.header_written = false;
    }
    Some(wrote.max(1))
  }

  /// Returns the completed canonical checkpoint encoding once [`CheckpointEncoder::step`] returned
  /// `Ok(true)`.
  pub fn finish(self) -> Vec<u8> {
    self.out
  }
}

impl Judged {
  /// Its post-state as the engine reads it: the inline bytes and each named run's (A-760).
  fn post(&self) -> crate::named::Post<'_> {
    crate::named::Post::of(&self.post_state, &self.read, &self.runs)
  }

  /// The increment it judged.
  pub fn id(&self) -> [u8; 32] {
    self.id
  }

  /// The head it was judged at: it commits as the version after it.
  pub fn at(&self) -> u64 {
    self.at
  }

  /// What the verdict resolved the increment to: what the durable chain records of its version (`crate::chain_entry`).
  pub fn applied(&self) -> &[crate::chain_entry::Applied] {
    &self.applied
  }

  /// Recovers the moved `post_state` buffer (and named-run buffers) into `inc` if a pre-made
  /// verdict is discarded because the green's head moved before commit, avoiding any 1 GiB clone.
  pub fn into_buffers(self) -> (Vec<u8>, crate::named::Read) {
    (self.post_state, self.read)
  }

  /// Restores the moved `post_state` and named-run buffers onto `inc` while keeping all pre-made
  /// file buffers in `effects` intact for [`Green::commit_judged_for`].
  pub fn restore_buffers_into(&mut self, inc: &mut Increment) {
    inc.post_state = core::mem::take(&mut self.post_state);
    inc.named.read = core::mem::take(&mut self.read);
  }

  /// Consumes a discarded pre-made verdict and restores its moved buffers back onto `inc`.
  pub fn restore_into(self, inc: &mut Increment) {
    inc.post_state = self.post_state;
    inc.named.read = self.read;
  }
}

impl core::fmt::Debug for Judged {
  fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
    f.debug_struct("Judged")
      .field("id", &self.id)
      .field("at", &self.at)
      .field("effects", &self.effects.len())
      .finish()
  }
}

/// A verdict held (A-635): what [`Green::judge`] reached, nothing of it applied.
#[allow(
  clippy::large_enum_variant,
  reason = "an accepted verdict is the common outcome: boxing it would allocate per judgment, to shrink the rare refusals"
)]
#[derive(Debug)]
pub enum Judgment {
  /// Accepted, and held until [`Green::commit_judged`].
  Accepted(Judged),
  /// Accepted before, as `version`: the same increment again, after a lost answer; nothing to commit.
  AcceptedBefore {
    /// The version it was accepted as.
    version: u64,
  },
  /// The conflict windows, kept in the rejected-result cache as a submit's are.
  Conflict {
    /// The conflicting windows.
    windows: Vec<ConflictWindow>,
  },
  /// The increment's base is below the version the green's chain was checkpointed at, or past its head (as
  /// [`Outcome::BaseUnavailable`]).
  BaseUnavailable {
    /// The increment's base.
    base: u64,
    /// The oldest base the green still judges.
    floor: u64,
  },
  /// A copy it declares is refused before any verdict (as [`Outcome::CopyRefused`]).
  CopyRefused {
    /// The copy's destination.
    path: String,
    /// Why.
    case: CopyRefusal,
  },
  /// A named run of the work's post-state is not read yet (A-760, `crate::named`): refused before any verdict, typed,
  /// never judged over missing bytes; its owner reads the runs first ([`Increment::read_step`]).
  ContentUnread {
    /// The run's object.
    identity: crate::named::Identity,
  },
}

/// A held verdict whose green moved before it was committed (A-635): refused, nothing applied; judged again, it meets
/// what moved the green.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeadMoved {
  /// The head it was judged at.
  pub judged_at: u64,
  /// The green's head now.
  pub head: u64,
}

/// A held verdict's commit (or a step of its making) refused, nothing applied ([`Green::commit_judged`],
/// [`Green::make_step`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitRefused {
  /// The green moved since the verdict (A-635).
  Moved(HeadMoved),
  /// A file the commit makes over the head's bytes is held by its object's name alone and was let go since the verdict
  /// was lent it (A-760 (b) 4d): lent again ([`Green::commit_unlent`] names them all), the commit is the verdict's.
  Unlent {
    /// One such object.
    identity: crate::named::Identity,
  },
}

impl From<HeadMoved> for CommitRefused {
  fn from(moved: HeadMoved) -> CommitRefused {
    CommitRefused::Moved(moved)
  }
}

/// A verdict computed anywhere (A-658; A-645 "Merges computed anywhere, committed by position"): what
/// [`Green::compute`] reached for an increment at the head of the green that computed it. It holds nothing of that
/// green: the increment's identity and base, the head it was computed against (the position the green's owner checks
/// before it appends, A-635's rule), and the verdict, each accepted effect and what the chain records of it. A mapped
/// file is held as the ops that make it, never its bytes: the owner makes it at the commit from its head's file and the
/// increment's post-state ([`Green::make_mapped`]), so a conflict builds no file. Every version up to that head is
/// immutable and every copy of the green holds it alike, so the owner or any copy rebuilt from the chain's entries (a
/// holder's replica) computes the same result and moves it to the owner.
pub struct Computed {
  /// The increment it judged.
  id: [u8; 32],
  /// The increment's base.
  base: u64,
  /// The head it was computed against: the position the owner checks.
  at: u64,
  /// The fold floor of the green that computed it: a copy's verdict reads it (`position`).
  floor: u64,
  /// What the verdict reached there.
  reached: Reached,
}

/// What [`Green::hold_begin`] begins: the hold of a verdict, or the judgment the cache or the checkpoint answers at once
/// (an outcome, not a failure, so no `Result` carries it).
pub(crate) enum HoldBegun {
  /// Its verdict to hold ([`Green::hold_end`]).
  Holding(Holding),
  /// Answered at once.
  Judged(Judgment),
}

/// A verdict being held ([`Green::hold_begin`], [`Green::hold_end`]): its units brought to the head, their effects
/// and windows the verdict's flat lists (A-920 3l: gathered a unit at a time before, a list of each unit's moved and
/// freed, and the free that emptied the allocator's region cost one step 1.2 ms).
pub(crate) struct Holding {
  verdict: position::Verdict,
  /// What the chain records of the effects, where it was reached at the head with nothing since.
  reached: Option<Vec<crate::chain_entry::Applied>>,
  check_reads: bool,
}

/// What a computed verdict reached ([`Computed`]).
enum Reached {
  /// The green that computed it had accepted the same increment before, as this version.
  Before(u64),
  /// The verdict, unit by unit (`position`), with what the chain records of it when it accepts and its windows when it
  /// conflicts.
  Verdict {
    /// The units, in order.
    units: position::Verdict,
    /// What the chain records of every effect, when no unit holds a window.
    applied: Vec<crate::chain_entry::Applied>,
    /// Every unit's windows, in order.
    windows: Vec<ConflictWindow>,
  },
}

impl Reached {
  /// The verdict of `units`: its windows, and what the chain records of its effects while it holds none.
  fn of(units: position::Verdict) -> Reached {
    let windows = units.windows.clone();
    let applied = if windows.is_empty() {
      units.effects.iter().map(Effect::applied).collect()
    } else {
      Vec::new()
    };
    Reached::Verdict {
      units,
      applied,
      windows,
    }
  }
}

impl Computed {
  /// The increment it judged.
  pub fn id(&self) -> [u8; 32] {
    self.id
  }

  /// The increment's base.
  pub fn base(&self) -> u64 {
    self.base
  }

  /// The head it was computed against: the position the owner checks before it appends.
  pub fn at(&self) -> u64 {
    self.at
  }

  /// The version the green that computed it had accepted the same increment as, if it had.
  pub fn accepted_before(&self) -> Option<u64> {
    match &self.reached {
      Reached::Before(version) => Some(*version),
      Reached::Verdict { .. } => None,
    }
  }

  /// What the chain would record of the version it makes, when it accepts.
  pub fn applied(&self) -> Option<&[crate::chain_entry::Applied]> {
    match &self.reached {
      Reached::Verdict {
        applied, windows, ..
      } if windows.is_empty() => Some(applied),
      Reached::Before(_) | Reached::Verdict { .. } => None,
    }
  }

  /// The conflict windows, when it conflicts.
  pub fn windows(&self) -> Option<&[ConflictWindow]> {
    match &self.reached {
      Reached::Verdict { windows, .. } if !windows.is_empty() => Some(windows),
      Reached::Before(_) | Reached::Verdict { .. } => None,
    }
  }
}

impl core::fmt::Debug for Computed {
  fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
    f.debug_struct("Computed")
      .field("id", &self.id)
      .field("base", &self.base)
      .field("at", &self.at)
      .field("accepted_before", &self.accepted_before())
      .field("applied", &self.applied())
      .field("windows", &self.windows())
      .finish()
  }
}

/// Why a green computes no verdict for an increment ([`Green::compute`], A-658), typed: it does not hold every version
/// the increment is judged over. Neither is a verdict; the caller computes on a green that holds them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ComputeRefused {
  /// The base is below the version this green was restored at from a checkpoint: the deltas it would be mapped through
  /// are folded away.
  BaseUnavailable {
    /// The increment's base.
    base: u64,
    /// The oldest base this green judges.
    floor: u64,
  },
  /// The base is past this green's head: this copy has not reached the version the work was based on.
  BaseAhead {
    /// The increment's base.
    base: u64,
    /// This green's head.
    head: u64,
  },
  /// A copy the increment declares is refused before any verdict ([`CopyRefusal`]).
  CopyRefused {
    /// The copy's destination.
    path: String,
    /// Why.
    case: CopyRefusal,
  },
  /// A named run of the work's post-state is not read yet (A-760, `crate::named`): refused before any verdict, typed,
  /// never judged over missing bytes; its owner reads the runs first ([`Increment::read_step`]).
  ContentUnread {
    /// The run's object.
    identity: crate::named::Identity,
  },
}

/// The result of a rebase (§4.16 "Rebase, the only corrective path"). The green is never changed by
/// a rebase; only the work moves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Rebased {
  /// The work's pending operations all mapped cleanly onto the head. The work's base becomes
  /// `version`, its content becomes the head's with `changed` over it (the files the work's mapped
  /// edits leave different from the head's, and the head's files they remove), and its declared
  /// operations are restated in head coordinates as `journal` (so the next submit composes against
  /// the new base with no further mapping). O(what the work changed), never the head's other files
  /// (the whole content was cloned and restated before 2026-11-05).
  Rebased {
    /// The head the work is now based on.
    version: u64,
    /// Per path the work changed: its bytes after the rebase where they differ from the head's, or
    /// `None` where the work removes a file the head holds; and each link the work's removal or
    /// replacement of a file's home hands its node to, holding the node's bytes (A-669, A-677).
    changed: BTreeMap<String, Option<Vec<u8>>>,
    /// The work's declared operations restated relative to the new base.
    journal: Vec<crate::increment::VolumeOp>,
  },
  /// The pending operations conflict; the windows to resolve, nothing changed.
  Conflict {
    /// The conflicting windows.
    windows: Vec<ConflictWindow>,
  },
  /// The work's base is below the version the green's chain was checkpointed at ([`Outcome::BaseUnavailable`]).
  BaseUnavailable {
    /// The work's base.
    base: u64,
    /// The oldest base the green still maps.
    floor: u64,
  },
  /// The work's base is past the green's head (A-658): a copy of the green that has not reached the work's base
  /// rebases nothing, never onto an older version; on the owner it is a version the green never made.
  BaseAhead {
    /// The work's base.
    base: u64,
    /// The green's head.
    head: u64,
  },
  /// A copy the work declares is refused, typed, as its submit refuses it ([`Outcome::CopyRefused`]): no rebase
  /// answers it.
  CopyRefused {
    /// The copy's destination.
    path: String,
    /// Why.
    case: CopyRefusal,
  },
  /// A named run of the work's post-state is not read yet (A-760, `crate::named`): refused before any verdict, typed,
  /// never judged over missing bytes; its owner reads the runs first ([`Increment::read_step`]).
  ContentUnread {
    /// The run's object.
    identity: crate::named::Identity,
  },
}

/// One piece of a rebased file built directly from mapped ops without materializing the head file (Wave 8B).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RebasedPiece {
  /// `len` bytes from the head file starting at `at`.
  Base {
    /// Offset in the head file.
    at: u64,
    /// Byte length.
    len: u64,
  },
  /// `len` bytes from the file's `written` buffer starting at `at`.
  Own {
    /// Offset in `written`.
    at: u64,
    /// Byte length.
    len: u64,
  },
}

/// One changed file returned by [`Green::rebase_establishing_parts`]: either pre-built O(edit) pieces over the
/// head file (so every restated journal write is guaranteed `Own` with zero full-file allocation/scan), or a whole
/// buffer for copied/created/heir/named files.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RebasedFile {
  /// Whole materialized bytes (for created, copied, heir, or named-base files).
  Whole(Vec<u8>),
  /// Compact pieces over `origin` (the head path) plus only the written bytes.
  Parts {
    /// Head path referenced by `Base` pieces, if any.
    origin: Option<String>,
    /// Ordered pieces covering `0..len`.
    pieces: Vec<RebasedPiece>,
    /// Own bytes referenced by `Own` pieces.
    written: Vec<u8>,
    /// Total logical length after applying the restated ops.
    len: u64,
  },
}

/// The result of [`Green::rebase_establishing_parts`]: identical semantics to [`Rebased`], carrying [`RebasedFile`]
/// so mapped edits stay O(edit_size) without copying or diffing the head file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RebasedParts {
  /// Clean rebase onto `version`.
  Rebased {
    /// The head the work is now based on.
    version: u64,
    /// Changed files (or `None` for removals).
    changed: BTreeMap<String, Option<RebasedFile>>,
    /// Restated journal in head coordinates.
    journal: Vec<crate::increment::VolumeOp>,
  },
  /// Conflicting windows.
  Conflict {
    /// The conflicting windows.
    windows: Vec<ConflictWindow>,
  },
  /// Work's base is below the green's checkpoint floor.
  BaseUnavailable {
    /// The work's base.
    base: u64,
    /// The oldest base the green still maps.
    floor: u64,
  },
  /// Work's base is past the green's head.
  BaseAhead {
    /// The work's base.
    base: u64,
    /// The green's head.
    head: u64,
  },
  /// Copy refusal.
  CopyRefused {
    /// Refused path.
    path: String,
    /// Reason.
    case: CopyRefusal,
  },
  /// Unlent named object read.
  ContentUnread {
    /// Object identity.
    identity: crate::named::Identity,
  },
}

/// Format: presence bit for `PathVersions::last_changed`.
const PV_CONTENT: u8 = 1 << 0;
/// Format: presence bit for `PathVersions::file_removed`.
const PV_REMOVED: u8 = 1 << 1;
/// Format: presence bit for `PathVersions::mode_changed`.
const PV_MODE: u8 = 1 << 2;
/// Format: presence bit for `PathVersions::symlink_changed`.
const PV_SYMLINK: u8 = 1 << 3;
/// Format: presence bit for `PathVersions::hardlink_changed`.
const PV_HARDLINK: u8 = 1 << 4;
/// Format: presence bit for `PathVersions::special_changed`.
const PV_SPECIAL: u8 = 1 << 5;

/// Unified per-path version watermarks replacing six separate `BTreeMap<String, u64>` maps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct PathVersions {
  present: u8,
  last_changed: u64,
  file_removed: u64,
  mode_changed: u64,
  symlink_changed: u64,
  hardlink_changed: u64,
  special_changed: u64,
}

impl PathVersions {
  #[inline]
  fn get<'a>(&self, bit: u8, value: &'a u64) -> Option<&'a u64> {
    (self.present & bit != 0).then_some(value)
  }

  #[inline]
  pub(super) fn set_last_changed(&mut self, version: u64) {
    self.present |= PV_CONTENT;
    self.last_changed = version;
  }

  #[inline]
  pub(super) fn set_file_removed(&mut self, version: u64) {
    self.present |= PV_REMOVED;
    self.file_removed = version;
  }

  #[inline]
  pub(super) fn set_mode_changed(&mut self, version: u64) {
    self.present |= PV_MODE;
    self.mode_changed = version;
  }

  #[inline]
  pub(super) fn set_symlink_changed(&mut self, version: u64) {
    self.present |= PV_SYMLINK;
    self.symlink_changed = version;
  }

  #[inline]
  pub(super) fn set_hardlink_changed(&mut self, version: u64) {
    self.present |= PV_HARDLINK;
    self.hardlink_changed = version;
  }

  #[inline]
  pub(super) fn set_special_changed(&mut self, version: u64) {
    self.present |= PV_SPECIAL;
    self.special_changed = version;
  }

  /// Merges every watermark present in `other` over `self` (A-752 part 3c U4 publish).
  #[inline]
  pub(super) fn merge_from(&mut self, other: PathVersions) {
    if other.present & PV_CONTENT != 0 {
      self.set_last_changed(other.last_changed);
    }
    if other.present & PV_REMOVED != 0 {
      self.set_file_removed(other.file_removed);
    }
    if other.present & PV_MODE != 0 {
      self.set_mode_changed(other.mode_changed);
    }
    if other.present & PV_SYMLINK != 0 {
      self.set_symlink_changed(other.symlink_changed);
    }
    if other.present & PV_HARDLINK != 0 {
      self.set_hardlink_changed(other.hardlink_changed);
    }
    if other.present & PV_SPECIAL != 0 {
      self.set_special_changed(other.special_changed);
    }
  }

  #[inline]
  fn last_changed(&self) -> Option<&u64> {
    self.get(PV_CONTENT, &self.last_changed)
  }

  #[inline]
  fn file_removed(&self) -> Option<&u64> {
    self.get(PV_REMOVED, &self.file_removed)
  }

  #[inline]
  fn mode_changed(&self) -> Option<&u64> {
    self.get(PV_MODE, &self.mode_changed)
  }

  #[inline]
  fn symlink_changed(&self) -> Option<&u64> {
    self.get(PV_SYMLINK, &self.symlink_changed)
  }

  #[inline]
  fn hardlink_changed(&self) -> Option<&u64> {
    self.get(PV_HARDLINK, &self.hardlink_changed)
  }

  #[inline]
  fn special_changed(&self) -> Option<&u64> {
    self.get(PV_SPECIAL, &self.special_changed)
  }
}

/// A green's checkpoint being built a unit at a time ([`Green::checkpoint_begin`], [`Green::checkpoint_unit`]; A-920 8a:
/// built whole in one step, 52.5 ms of a wide import's checkpoint turn, debug, 48.3 of it its two copied trees' 18,002
/// keys).
#[derive(Debug)]
pub struct CheckpointBuild {
  /// The version it is the green's state at.
  at: u64,
  /// The copied trees' destinations whose keys it reads.
  trees: Vec<String>,
  /// The trees whose keys are gathered.
  gathered: usize,
  /// The gathered keys not yet read.
  keys: BTreeSet<IdentityKey>,
  /// The copied keys listed so far.
  copied: crate::checkpoint::Tables,
  /// The keys listed in [`CheckpointBuild::copied`].
  listed: BTreeSet<IdentityKey>,
}

impl CheckpointBuild {
  /// Whether its next unit is a whole part (a copied tree's keys gathered, or the checkpoint's rest made), which a
  /// paced caller begins a step with, never ends one past its quantum (A-920 piece 2c's rule); else a key's read.
  pub fn next_is_part(&self) -> bool {
    self.gathered < self.trees.len() || self.keys.is_empty()
  }
}

/// What a unit of [`Green::checkpoint_unit`] left.
#[derive(Debug)]
pub enum CheckpointStep {
  /// Units are left.
  More,
  /// The checkpoint, built.
  Built(Box<crate::checkpoint::Checkpoint>),
}

/// The content history: each path's [`crate::history::Entries`], a persistent map whose nodes live in the lineage's
/// arena (A-920 unit 1, [`crate::dims::Arenas`]), so a retired member's history frees no key or tree node to the heap.
/// A green's history is never shared with another green (a branch's starts empty), so its nodes are never copied.
type ContentHistory = crate::dims::Dim<crate::history::Entries>;

/// A per-path value history for a namespace dimension: the value at each version the path changed,
/// `None` marking a removal (mode, symlink target, hard-link target). Reconstructs a base version.
type ValueHistory<T> = BTreeMap<String, Vec<(u64, Option<T>)>>;

/// A per-`(path, name)` xattr value history: the value at each version it changed, `None` a removal.
type XattrHistory = BTreeMap<(String, String), Vec<(u64, Option<Vec<u8>>)>>;

/// A per-path directory-presence history: whether the directory existed at each version it changed.
type DirHistory = BTreeMap<String, Vec<(u64, bool)>>;

/// Format: the kind tags of [`Green::head_identity`]'s canonical encoding, one per dimension, so an
/// entry of one table can never hash as an entry of another (a file named `d` and a directory `d`
/// are distinct states).
const IDENTITY_TAG_FILE: &[u8] = b"F";
/// Format: see [`IDENTITY_TAG_FILE`].
const IDENTITY_TAG_DIR: &[u8] = b"D";
/// Format: see [`IDENTITY_TAG_FILE`].
const IDENTITY_TAG_MODE: &[u8] = b"M";
/// Format: see [`IDENTITY_TAG_FILE`].
const IDENTITY_TAG_SYMLINK: &[u8] = b"S";
/// Format: see [`IDENTITY_TAG_FILE`].
const IDENTITY_TAG_HARDLINK: &[u8] = b"L";
/// Format: see [`IDENTITY_TAG_FILE`].
const IDENTITY_TAG_XATTR: &[u8] = b"X";
/// Format: IPC metadata has a separate identity domain from regular files and links.
const IDENTITY_TAG_SPECIAL: &[u8] = b"I";
/// Format: a copy's entry (A-586), which stands for every entry the copy brought.
const IDENTITY_TAG_COPY: &[u8] = b"C";
/// A key of the green's state whose identity entry a commit changed (A-202): which dimension, and its path (and an
/// attribute's name); or the destination of a copy made since (A-586).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum IdentityKey {
  /// A file.
  File(String),
  /// A FIFO/socket inode.
  Special(String),
  /// A directory.
  Dir(String),
  /// A path's mode.
  Mode(String),
  /// A symlink.
  Symlink(String),
  /// A hard link.
  Hardlink(String),
  /// An extended attribute: its path and name.
  Xattr(String, String),
  /// The copies made at a destination (A-586).
  Copy(String),
}

/// A copy's identity entry (A-586): its tag, destination, source and the source's version. It stands for every entry the
/// copy brought, which the set hash never adds one by one (`copy`'s module docs, "The identity").
fn copy_entry(dst: &str, src: &str, source_version: u64) -> crate::identity::Entry {
  crate::identity::Entry::new(IDENTITY_TAG_COPY)
    .field(dst.as_bytes())
    .field(src.as_bytes())
    .fixed(&source_version.to_le_bytes())
}

/// A FIFO/socket inode's identity entry: its tag, path and canonical metadata.
fn special_entry(path: &str, node: &SpecialNode) -> crate::identity::Entry {
  crate::identity::Entry::new(IDENTITY_TAG_SPECIAL)
    .field(path.as_bytes())
    .field(&node.encode())
}

/// A file's identity entry: its tag, path and bytes.
fn file_entry(path: &str, (len, digest): (u64, [u8; 32])) -> crate::identity::Entry {
  crate::identity::Entry::new(IDENTITY_TAG_FILE)
    .field(path.as_bytes())
    .fixed(&len.to_le_bytes())
    .fixed(&digest)
}

/// Whether `bytes` (none: absent) are `content`'s: the same bytes, or the object a file is held by alone, told by its
/// digest (A-873; A-760 (b) 4d).
fn same_content(bytes: Option<&[u8]>, content: Option<Content<'_>>) -> bool {
  match (bytes, content) {
    (None, None) => true,
    (Some(bytes), Some(Content::Bytes(held))) => bytes == held,
    (Some(bytes), Some(Content::Named(identity))) => {
      identity.len == u64::try_from(bytes.len()).unwrap_or(u64::MAX)
        && identity.hash == *blake3::hash(bytes).as_bytes()
    }
    _ => false,
  }
}

/// [`file_entry`] of a file holding `bytes`: their length and plain BLAKE3, hashed now (an older version's bytes read from
/// the history, an origin's, a copy's fix, the from-scratch oracle). A current file's comes from its block
/// (`dims::Files::digest_of`), made once with it.
fn file_entry_of(path: &str, bytes: &[u8]) -> crate::identity::Entry {
  file_entry(
    path,
    (
      u64::try_from(bytes.len()).unwrap_or(u64::MAX),
      *blake3::hash(bytes).as_bytes(),
    ),
  )
}

/// A directory's identity entry: its tag and path.
fn dir_entry(path: &str) -> crate::identity::Entry {
  crate::identity::Entry::new(IDENTITY_TAG_DIR).field(path.as_bytes())
}

/// A mode's identity entry: its tag, path and the mode's four bytes.
fn mode_entry(path: &str, mode: u32) -> crate::identity::Entry {
  crate::identity::Entry::new(IDENTITY_TAG_MODE)
    .field(path.as_bytes())
    .fixed(&mode.to_le_bytes())
}

/// A symlink's or hard link's identity entry: its kind's tag, path and target.
fn link_entry(tag: &[u8], path: &str, target: &str) -> crate::identity::Entry {
  crate::identity::Entry::new(tag)
    .field(path.as_bytes())
    .field(target.as_bytes())
}

/// An extended attribute's identity entry: its tag, path, name and value.
fn xattr_entry(path: &str, name: &str, value: &[u8]) -> crate::identity::Entry {
  crate::identity::Entry::new(IDENTITY_TAG_XATTR)
    .field(path.as_bytes())
    .field(name.as_bytes())
    .field(value)
}

/// Derived: a retained IPC metadata payload occupies its Rust value's size, including alignment
/// padding. Anchor: the actual `SpecialNode` layout on the target, measured by `size_of`.
const SPECIAL_NODE_BYTES: usize = size_of::<SpecialNode>();

/// A green being seeded from its origin a share at a time (§4.16 "the origin version from a snapshot"; §4.3 "Bounded
/// work everywhere"): the origin's entries are moved into the engine — each one's identity added and its value set,
/// with no history, as the module's one history rule has it (A-534) — until a share's bytes are in, so a kernel-sized
/// origin (97,229 files) seeds over many of a shard's steps instead of one poll. The order entries go in does not reach
/// the result: the identity is a set hash and every table is keyed. [`Green::with_origin`] is the load run to its end.
#[derive(Debug)]
pub struct OriginLoad {
  green: Green,
  origin: crate::origin::Origin,
}

impl OriginLoad {
  /// A load of `origin`, canonicalized in place unless it already is (later declarations of a repeated key win, as
  /// [`crate::origin::Origin::canonicalize`] keeps them); a walk of a snapshot gives a canonical one.
  pub fn new(mut origin: crate::origin::Origin) -> OriginLoad {
    if !origin.is_canonical() {
      origin.canonicalize();
    }
    OriginLoad {
      green: Green::default(),
      origin,
    }
  }

  /// Moves entries in until at least `budget_bytes` of their values and paths have gone in, or the origin is empty (an
  /// entry is the unit, so a share overruns by at most one file); the seeded green once the last is in.
  pub fn step(&mut self, budget_bytes: usize) -> Option<Green> {
    let mut moved = 0usize;
    while moved < budget_bytes {
      match self.move_one() {
        Some(bytes) => moved = moved.saturating_add(bytes),
        None => return Some(std::mem::take(&mut self.green)),
      }
    }
    None
  }

  /// Moves one entry of the origin into the green, the files first; the bytes it moved, `None` once the origin is
  /// empty.
  fn move_one(&mut self) -> Option<usize> {
    let green = &mut self.green;
    let origin = &mut self.origin;
    if let Some((path, bytes)) = origin.files.pop() {
      let moved = path.len().saturating_add(bytes.len());
      green.content.insert(&path, bytes);
      // The block's digest, made as it was inserted: the origin's bytes are hashed once.
      if let Some(digest) = green.content.digest_of(&path) {
        green.identity.add(&file_entry(&path, digest));
      }
      return Some(moved);
    }
    if let Some((path, node)) = origin.specials.pop() {
      let moved = path.len();
      green.identity.add(&special_entry(&path, &node));
      green.specials.insert(&path, node);
      return Some(moved);
    }
    if let Some(path) = origin.dirs.pop() {
      let moved = path.len();
      if green.dirs.insert(&path, ()).is_none() {
        green.identity.add(&dir_entry(&path));
      }
      return Some(moved);
    }
    if let Some((path, mode)) = origin.modes.pop() {
      let moved = path.len();
      green.identity.add(&mode_entry(&path, mode));
      green.modes.insert(&path, mode);
      return Some(moved);
    }
    if let Some((path, target)) = origin.symlinks.pop() {
      let moved = path.len().saturating_add(target.len());
      green
        .identity
        .add(&link_entry(IDENTITY_TAG_SYMLINK, &path, &target));
      green.symlinks.insert(&path, target);
      return Some(moved);
    }
    if let Some((path, target)) = origin.hardlinks.pop() {
      let moved = path.len().saturating_add(target.len());
      green
        .identity
        .add(&link_entry(IDENTITY_TAG_HARDLINK, &path, &target));
      relink(&mut green.links_to, &path, None, Some(&target));
      green.hardlinks.insert(&path, target);
      return Some(moved);
    }
    if let Some((path, name, value)) = origin.xattrs.pop() {
      let moved = path
        .len()
        .saturating_add(name.len())
        .saturating_add(value.len());
      green.identity.add(&xattr_entry(&path, &name, &value));
      green.xattrs.insert(&path, &name, value);
      return Some(moved);
    }
    None
  }
}

/// What a green holds at its head under one directory ([`Green::head_under`]): each dimension's paths there (the
/// directory's own path among them where it holds one), a file with its length.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HeadUnder {
  /// Every file at or under the directory, with its length.
  pub files: Vec<(String, u64)>,
  /// Every directory at or under it.
  pub dirs: Vec<String>,
  /// Every symlink at or under it.
  pub symlinks: Vec<String>,
  /// Every special node (FIFO, socket, device) at or under it.
  pub specials: Vec<String>,
}

/// Extracts `(start, end, overlaps_start)` stamps when every content op in `ops` is either a non-empty `Overwrite`
/// (`overlaps_start = false`) or a same-length `[Delete(at, len), Insert(at, len)]` pair (`overlaps_start = true`).
/// Returns `None` if any content op shifts coordinates or has zero length.
fn pure_length_preserving_stamps(ops: &[Op]) -> Option<Vec<(u64, u64, bool)>> {
  let mut stamps = Vec::with_capacity(ops.len());
  let mut iter = ops.iter().peekable();
  while let Some(op) = iter.next() {
    if crate::map::effect_of(op).is_none() {
      continue;
    }
    if op.kind == OpKind::Overwrite && op.len > 0 {
      stamps.push((op.at, op.at.saturating_add(op.len), false));
      continue;
    }
    if op.kind == OpKind::Delete
      && op.len > 0
      && let Some(next) = iter.peek().copied()
      && next.kind == OpKind::Insert
      && next.at == op.at
      && next.len == op.len
    {
      iter.next();
      stamps.push((op.at, op.at.saturating_add(op.len), true));
      continue;
    }
    return None;
  }
  Some(stamps)
}

/// One disjoint byte interval `[start, end)` stamped by pure length-preserving overwrites after `last_shift`.
/// `version` is the highest version that overwrote every byte in `[start, end)`; `split_interior` is the highest
/// version of an overwrite that strictly crossed `start` (`op.at < start < op.at + op.len`), preserving exact
/// overlap semantics for zero-length point queries (`Range::new(p, 0)`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OverwriteSpan {
  end: u64,
  version: u64,
  split_interior: u64,
}

/// One path's content deltas in strictly increasing version order (Wave 8.2A), replacing per-version
/// `BTreeMap<String, Vec<Op>>` so `intervening` avoids per-version map lookups and, whenever `base >= last_shift`
/// (every intervening content op is a non-empty `Overwrite`), `overwritten` answers `map_range` in O(log intervals)
/// instead of O(intervening_deltas).
#[derive(Debug, Default)]
struct PathDeltas {
  entries: Vec<(u64, Vec<Op>)>,
  /// Highest version on this path that applied any length-changing or zero-length content op (`0` if none).
  last_shift: u64,
  /// Disjoint intervals overwritten strictly after `last_shift`, keyed by `start`.
  overwritten: BTreeMap<u64, OverwriteSpan>,
}

impl PathDeltas {
  /// Records `ops` committed at strictly increasing `version` on this path. Recognizes both pure non-empty
  /// `Overwrite` ops (`overlaps_start = false`, edge rule) and SDK same-length `[Delete(at, len), Insert(at, len)]`
  /// replacement pairs (`overlaps_start = true`, since `Insert` at `at` overlaps point `Range(at, 0)`), keeping the
  /// O(log intervals) overwrite index active across SDK edits (Wave 8.2A).
  fn record(&mut self, version: u64, ops: Vec<Op>) {
    if let Some(stamps) = pure_length_preserving_stamps(&ops) {
      for (start, end, overlaps_start) in stamps {
        self.stamp_overwrite(start, end, version, overlaps_start);
      }
    } else {
      self.last_shift = version;
      self.overwritten.clear();
    }
    self.entries.push((version, ops));
  }

  /// Splits any span starting strictly before `start` that straddles `start`, returning the `split_interior`
  /// version at `start` and `true` if that span also extended strictly past `end` (in which case `[start, end)`
  /// and its right remainder are already inserted).
  fn split_before(
    &mut self,
    start: u64,
    end: u64,
    version: u64,
    overlaps_start: bool,
  ) -> (u64, bool) {
    let prev = self
      .overwritten
      .range(..start)
      .next_back()
      .map(|(&s, &span)| (s, span));
    let Some((prev_start, prev_span)) = prev else {
      return (0, false);
    };
    if prev_span.end <= start {
      return (0, false);
    }
    if let Some(entry) = self.overwritten.get_mut(&prev_start) {
      entry.end = start;
    }
    if prev_span.end > end {
      self.overwritten.insert(
        start,
        OverwriteSpan {
          end,
          version,
          split_interior: if overlaps_start {
            version
          } else {
            prev_span.version
          },
        },
      );
      self.overwritten.insert(
        end,
        OverwriteSpan {
          end: prev_span.end,
          version: prev_span.version,
          split_interior: prev_span.version,
        },
      );
      return (prev_span.version, true);
    }
    (prev_span.version, false)
  }

  /// Stamps pure overwrite `[start, end)` (`start < end`) at strictly increasing `version`. When `overlaps_start`
  /// is true (a `[Delete(start, len), Insert(start, len)]` pair), `split_interior` at `start` is bumped to `version`
  /// so zero-length point queries at `start` match `map_range`'s overlap with the `Insert`.
  fn stamp_overwrite(&mut self, start: u64, end: u64, version: u64, overlaps_start: bool) {
    let (prev_si, straddled) = self.split_before(start, end, version, overlaps_start);
    if straddled {
      return;
    }
    let start_si = if overlaps_start {
      version
    } else if prev_si > 0 {
      prev_si
    } else {
      self
        .overwritten
        .get(&start)
        .map_or(0, |span| span.split_interior)
    };
    let covered: Vec<u64> = self
      .overwritten
      .range(start..end)
      .map(|(&key, _)| key)
      .collect();
    let mut right_tail: Option<OverwriteSpan> = None;
    for key in covered {
      if let Some(span) = self.overwritten.remove(&key)
        && span.end > end
      {
        right_tail = Some(OverwriteSpan {
          end: span.end,
          version: span.version,
          split_interior: span.version,
        });
      }
    }
    self.overwritten.insert(
      start,
      OverwriteSpan {
        end,
        version,
        split_interior: start_si,
      },
    );
    if let Some(tail) = right_tail {
      self.overwritten.insert(end, tail);
    }
  }

  /// Whether any pure-overwrite op in `(base, head]` overlaps `range` (requires `base >= self.last_shift`).
  fn overlaps_since(&self, base: u64, range: Range) -> bool {
    if range.len == 0 {
      let point = range.start;
      let inside_prev = self
        .overwritten
        .range(..point)
        .next_back()
        .is_some_and(|(_, span)| span.end > point && span.version > base);
      let crossed_boundary = self
        .overwritten
        .get(&point)
        .is_some_and(|span| span.split_interior > base);
      return inside_prev || crossed_boundary;
    }
    let lo = range.start;
    let hi = range.end();
    let from_prev = self
      .overwritten
      .range(..lo)
      .next_back()
      .is_some_and(|(_, span)| span.end > lo && span.version > base);
    if from_prev {
      return true;
    }
    self
      .overwritten
      .range(lo..hi)
      .any(|(_, span)| span.version > base)
  }

  /// Number of recorded deltas on this path with `version > base`.
  fn count_after(&self, base: u64) -> usize {
    let after = self.entries.partition_point(|(v, _)| *v <= base);
    self.entries.len().saturating_sub(after)
  }

  /// Deltas on this path with `version > base`, in version order.
  fn after(&self, base: u64) -> impl Iterator<Item = &[Op]> {
    let after = self.entries.partition_point(|(v, _)| *v <= base);
    self
      .entries
      .get(after..)
      .unwrap_or_default()
      .iter()
      .map(|(_, ops)| ops.as_slice())
  }

  /// The delta recorded at exact `version`, if any.
  fn delta_at(&self, version: u64) -> Option<&[Op]> {
    let at = self
      .entries
      .binary_search_by_key(&version, |(v, _)| *v)
      .ok()?;
    self.entries.get(at).map(|(_, ops)| ops.as_slice())
  }
}

/// A green volume's merge state. Each dimension is a current value plus the version it last changed
/// at (the base-comparison index), and a per-path/key *history* of `(version, value)` entries so any
/// base version can be reconstructed for a lagging work. The content dimension's history is copy-on-write
/// (`crate::history`, W2): each version of a file is pieces of shared immutable chunks, so a version costs the bytes it
/// added, not the file; the namespace dimensions' histories hold presence or the value. The current values are
/// persistent maps ([`crate::dims`]) and a key with no history has held its current value since version 0 (the module
/// docs, A-534).
#[derive(Debug, Default)]
pub struct Green {
  /// The push this green owes as its next version, not built yet (P2; [`Green::defer`]): its content is its base's until
  /// [`Green::materialize`] commits the build. None for every green but a created ref's waiting to be first read.
  owed: Option<crate::push::DeferredPush>,
  /// The versions recorded after the owed one, met while it is owed (a replay of a chain that went on once the green was
  /// materialized, then restarted): each applied, in order, once [`Green::materialize`] has committed the owed one.
  owed_tail: Vec<(Increment, Vec<crate::chain_entry::Applied>)>,
  /// The signature verdicts recorded for versions this green stands for while it owes a push (the owed one and its
  /// tail's, a replay's provenance, A-321): recorded once [`Green::materialize`] has applied them.
  owed_signatures: BTreeMap<u64, crate::chain_entry::Signature>,
  /// The set hash of every entry at `identity_version` (`crate::identity`, A-202): brought to the head only when
  /// the identity is read ([`Green::head_identity`]), by the keys in `identity_dirty`.
  identity: crate::identity::SetHash,
  /// The version `identity` is the set hash of.
  identity_version: u64,
  /// The keys whose entries any commit after `identity_version` changed: bounded by the keys the green's histories
  /// hold, each once however often it changed.
  identity_dirty: BTreeSet<IdentityKey>,
  /// The keys brought up to date alone since `identity_version` ([`Green::fold_identity_step`], A-579), each with the
  /// version its entry in `identity` was taken at: a key changed again since is moved from there, not from
  /// `identity_version`. Empty whenever `identity` is the set hash at `identity_version` whole.
  identity_folded: BTreeMap<IdentityKey, u64>,
  /// The dirty file keys whose own entry was taken out of `identity` when a commit first changed them (A-579 (b),
  /// [`Green::mark_dirty`]): the fold adds their entry at the head and gives back what a copy since gave them, and reads
  /// no history for them. Always a subset of `identity_dirty`.
  identity_out: BTreeSet<IdentityKey>,
  /// The file keys whose entry was taken out at their first change ([`Green::identities_taken_at_change`]).
  identities_taken_at_change: std::cell::Cell<u64>,
  /// The current files (persistent, [`crate::dims`]).
  content: Files,
  /// The texts held by content identity (A-716, [`crate::held`]): blocks of `content`'s arena, shared with the files
  /// that name them and kept while held whatever the files do.
  held: crate::held::Held,
  content_history: ContentHistory,
  /// The chunks the content history's values share (`crate::history`); a value stored whole names its file's block of
  /// `content`'s arena instead of a copy (A-728).
  chunks: crate::history::Chunks,
  /// The content history values that name a file's block instead of copying its bytes, and those bytes (A-728's
  /// non-vacuity counters: a block named by the history instead of copied).
  history_named: (u64, u64),
  /// The changes whose path's history was re-anchored on the file's new block, the earlier blocks let go, and the bytes
  /// copied out of them (A-793, `crate::history::reanchor`).
  history_reanchored: (u64, u64, u64),
  /// The history values re-anchors walked in all (A-803's measure: a change re-anchors every value its path holds).
  history_reanchored_values: u64,
  /// The bytes every content history value's piece list costs, a running total.
  history_lists: usize,
  /// The bytes of every path's latest content value and its piece list (the current files, as the history holds
  /// them), a running total: what [`Green::history_bytes`] leaves out, as the current values were always left out.
  specials: Dim<SpecialNode>,
  special_history: ValueHistory<SpecialNode>,
  dirs: Dim<()>,
  modes: Dim<u32>,
  symlinks: Dim<String>,
  hardlinks: Dim<String>,
  xattrs: Xattrs,
  dir_history: DirHistory,
  mode_history: ValueHistory<u32>,
  symlink_history: ValueHistory<String>,
  hardlink_history: ValueHistory<String>,
  xattr_history: XattrHistory,
  /// Per-path content deltas for versions after `deltas_from` (Wave 8.2A), indexed by path for zero-lookup
  /// slice walks and O(log intervals) pure-overwrite mapping when `base >= last_shift`.
  path_deltas: BTreeMap<String, PathDeltas>,
  /// The current head version (`deltas_from` plus the number of versions committed since).
  head_version: u64,
  /// Non-vacuity counter for O(log intervals) `PathDeltas::overlaps_since` hits in position mapping.
  overwrite_index_hits: std::cell::Cell<u64>,
  /// The version the green was restored at from a checkpoint ([`Green::restore`]), 0 for a green built from its origin:
  /// the deltas up to it are folded into the checkpoint, so a base below it is not mapped.
  deltas_from: u64,
  /// Unified per-path version watermarks across all six sparse path dimensions (`last_changed`,
  /// `file_removed`, `mode_changed`, `symlink_changed`, `hardlink_changed`, `special_changed`):
  /// stores each path string once and updates existing entries without cloning (Wave 8.2B).
  /// Unlike the content history, `file_removed` is never folded, so a base below the fold floor
  /// still meets it (A-612, A-631). Written by commits only through [`Green::aside`] at publish
  /// (A-752 part 3c U4) and by checkpoint restore.
  path_versions: BTreeMap<String, PathVersions>,
  xattr_changed: last_changes::Published<(String, String)>,
  /// The last changes the commit under way wrote, moved into `path_versions` and `xattr_changed` at its publish
  /// (A-752 part 3c U4, [`last_changes`]): written, never read.
  aside: last_changes::Aside,
  /// The identity marks of the commit under way, moved in at its publish (A-752 part 3c U5,
  /// [`last_changes::IdentityAside`]): written, never read.
  identity_aside: last_changes::IdentityAside,
  /// Every accepted increment's identity and the version it committed: the idempotency record a
  /// retry of an accepted submit is answered from. Bounded by the chain (one entry per committed
  /// version), which the partition caps in bytes; recovery rebuilds it by replaying the chain.
  accepted: BTreeMap<[u8; 32], u64>,
  /// How the signature of each version's submit was judged, for every version a signed submit committed (signed work,
  /// A-321): the version's provenance, kept with the accepted record and bounded as it is (at most one entry per
  /// committed version), carried by the chain entries and then by the checkpoint that folds them, so a version's verdict
  /// reads back for as long as the green answers its idempotency record.
  signatures: BTreeMap<u64, crate::chain_entry::Signature>,
  /// The **rejected-result cache** (§4.16; AUD-16): the conflict windows of increments that were
  /// refused, kept so a retry of the same increment is answered without re-judging — but a conflict
  /// is not in the chain, so nothing else bounds this; it is bounded here by `rejected_budget` bytes,
  /// the oldest entries evicted first (`rejected_order`). A retry of an evicted conflict is simply
  /// judged again: the verdict is deterministic in the increment, its base and the head, so the
  /// answer is the same while the head stands and honestly newer once it moved.
  rejected: BTreeMap<[u8; 32], Vec<ConflictWindow>>,
  /// The rejected identities in insertion order — the eviction order.
  rejected_order: std::collections::VecDeque<[u8; 32]>,
  /// The bytes the rejected cache holds ([`window_bytes`] per window, plus the identity).
  rejected_bytes: usize,
  /// The bytes the rejected cache may hold; zero keeps no rejected result (every conflict retry is
  /// judged again). Set by the service from its derived merge budget (`set_rejected_budget`).
  rejected_budget: usize,
  /// Rejected results evicted or never retained for want of budget — the non-vacuity counter the
  /// bound's regression asserts.
  rejected_evicted: u64,
  /// While a verdict is staged ([`Green::begin_staging`]), where each history it appends in place stood before its
  /// first touch, so a refusal takes the stage's entries back (A-752 part 3c U1). None otherwise.
  stage_marks: Option<Box<staging::Marks>>,
  /// The stage standing on the green between its owner's turns (A-752 part 3c Unit B, B3; [`Green::begin_standing`]),
  /// none otherwise.
  standing: Option<Box<staging::Standing>>,
  /// The last ticket a standing stage was given ([`Green::begin_standing`]).
  stage_tickets: u64,
  /// The standing stages given up, by writer ([`Green::give_up_standing`]).
  stages_given_up: staging::GivenUp,
  history_current: usize,
  /// The bytes the IPC (special node) history retains beyond the current values, a running total: with the content
  /// history's chunks and lists less its current values, [`Green::history_bytes`].
  special_history_bytes: usize,
  /// The version below which the histories have been **folded** (`fold_history_before`): values
  /// recorded before it survive only as the one entry in effect at it, so a version below the floor
  /// is no longer reconstructible. The service keeps the floor at the oldest version any live reader
  /// — a work's base, a pinned attachment — can still name.
  folded_below: u64,
  /// A fold of the histories below [`Green::folded_below`] still being taken a unit at a time ([`Green::fold_begin`],
  /// A-920 11a); every fold begun after finishes it first.
  folding: Option<Box<Folding>>,
  /// The paths merged through the content fast path (the non-vacuity counter). A cell, so the verdict stays a function
  /// of an immutable green (A-658), as `deltas_visited` is.
  fast_path_hits: std::cell::Cell<u64>,
  /// The effect lists a verdict's units allocated of their own (A-920 3l: none, since a unit writes into its verdict's
  /// flat lists; one each had been freed a unit at a time, and the free that emptied the allocator's region cost a
  /// gathering's step 1.2 ms). A cell, as `fast_path_hits` is.
  unit_effect_lists: std::cell::Cell<u64>,
  /// The children directory removals counted, and the units that counted them (A-920: a child a unit, never the
  /// directory's whole tree in its removal's one unit, 4.96 ms debug at 9,000 files). Cells, as `fast_path_hits` is.
  rmdir_children: std::cell::Cell<(u64, u64)>,
  /// The entries resolutions' ends took and the units that took them (A-920: an entry a unit in a judge's steps, never
  /// the end whole in one, 5.86 ms debug at 9,000 paths). A cell, as `fast_path_hits` is.
  resolution_ends: std::cell::Cell<(u64, u64)>,
  /// The changed paths a commit put in a tree set of its own (A-920 3m: none, since its paths are ordered a unit at a
  /// time with no tree; 9,000 String clones and their nodes had been 0.73-0.78 ms of one step, debug).
  commit_tree_paths: u64,
  /// The changed paths' Strings a commit made, each the one its change entry keeps (A-920 3m's non-vacuity count: one a
  /// distinct path the effects change, made once).
  commit_paths_made: u64,
  /// The layered re-anchors taken under a stage, their repoint held to its publish (A-752 part 3c Unit A).
  staged_layered: u64,
  /// The effects commits walked for their node moves ([`Green::node_moves`]; A-920: none where no node has a link and
  /// the version makes none, since then no link survives a home; a move of 9,000 files had walked its 18,000 effects in
  /// one unit, 7.99 ms debug, finding no move).
  node_moves_walked: u64,
  /// The units of commits' node moves that walked an effect (A-920, main's ruling of 2026-11-27 02:03): as many as the
  /// effects walked where each unit walks one; one for a move of 9,000 files, whole, which walked 18,000 in it.
  node_moves_units: u64,
  /// The plans of a replay's reads applies began ([`Increment::replay_reads`]; A-920: none where every named run is
  /// read already, as a landing reads them all before its apply begins; the plan, a pass over every effect and run, had
  /// been 4.46 ms of one step at 9,000 files, debug, answering that none was unread).
  replay_plans: u64,
  /// The byte buffers commits let go for files named for their run's object (A-920 3n's non-vacuity count: none, since
  /// such a file is given no bytes; each had been a run's own buffer, freed a commit unit at a time, and the free that
  /// emptied the allocator's region cost one unit about 1 ms of the kernel's time).
  named_buffers_freed: u64,
  /// The units of computed verdicts judged again because the green moved since they were computed
  /// ([`Green::judged_again`], A-658).
  judged_again: u64,
  /// The mapped files made once their verdict accepted ([`Green::make_mapped`]): the non-vacuity counter of the deferral
  /// (a conflict makes none). A cell, since a rebase's restatement makes them without changing the green.
  mapped_files_made: std::cell::Cell<u64>,
  /// The files held verdicts made a slice a step before their commits ([`Green::make_step`], A-760): the non-vacuity
  /// count of the sliced making.
  files_made_in_steps: std::cell::Cell<u64>,
  /// The change index (§4.16 `changed_since`, A-264): the paths each version changed in any dimension, each version's
  /// sorted and each path once, recorded as the version commits at the cost of its own changes, so what changed since a
  /// version is read in the changes since it and never the green's whole tree. A hard link is recorded at a version that
  /// changed the special it names, the rule [`Green::changed_between`] applies. Each entry carries whether its version
  /// is the last its path changed at (cleared on the earlier entry when a later version records the path again), and
  /// its place in its version's list as recorded, so a walk's cursor holds when a fold drops entries. Below the fold
  /// floor each path keeps only its last change before the floor, as the folded histories keep each key's value in
  /// effect at the floor, and a restore from a checkpoint indexes the same.
  changes: BTreeMap<u64, Vec<ChangeEntry>>,
  /// The last version in `changes` each path changed at: a path changed at several versions of a span is answered once,
  /// at the last of them. One entry a path ever changed, as the histories keep a key a path.
  latest_change: BTreeMap<String, u64>,
  /// Each path's last change below the fold floor, whose entry the change index keeps there ([`Green::fold_history_before`]).
  below_floor_last: BTreeMap<String, u64>,
  /// The hard links naming each target, the reverse of `hardlinks`: the links a special's change changes.
  links_to: Dim<BTreeSet<String>>,
  /// On a preview (A-805, [`Lineage::preview`]): the paths of its verdict, and their links, that were IPC nodes or had a
  /// special history in the green it was forked from, which a fork's empty histories cannot say ([`Green::was_special`]).
  /// None on every other green.
  special_seen: Option<BTreeSet<String>>,
  /// The bytes `changes` and `latest_change` hold, a running total counted in [`Green::history_bytes`], so the index
  /// folds under the same budget as the histories it indexes.
  changes_bytes: usize,
  /// The deltas the verdict's position mapping consulted (`intervening`): the non-vacuity count that it reads only the
  /// deltas that changed a path, never every delta since a base. A cell, as the deltas it counts are borrowed.
  deltas_visited: std::cell::Cell<u64>,
  /// Every copy committed (A-586), at its destination, in version order: one record a copy, never one a key. Each lives
  /// as long as the green, since a key it covers reads by it whatever the fold; its bytes are charged with the change
  /// index's (`changes_bytes`), and a green holding one is not checkpointed (`Green::checkpoint`), so the chain bounds
  /// them.
  copies: BTreeMap<String, Vec<copy::Appearance>>,
  /// What the identity's sum held beyond the state's own entries when the green was restored from a checkpoint
  /// (A-626 part 3): the entries of the copies made at or before the checkpoint, less their trees' entries, which the
  /// recount adds since their sources at their versions are no longer held. `None` where nothing was beyond.
  copies_before: Option<crate::identity::SetHash>,
  /// Copies whose maps brought a tree: the non-vacuity count of the copy's path.
  copies_grafted: u64,
  /// Copies a map refused at commit after the verdict judged them possible: zero in every correct use.
  copies_refused: u64,
}

/// The paths a node-exclusive operation changes, each with the class its conflict is named by (§4.17.4 item 3): the
/// operation's own path, and a move's source, which Subversion sends as a copy and a delete of the source.
fn node_exclusive_paths(op: &Op) -> impl Iterator<Item = (u64, MergeConflictClass)> {
  let class = match op.kind {
    OpKind::Create
    | OpKind::Mkdir
    | OpKind::Symlink
    | OpKind::Link
    | OpKind::Mknod
    | OpKind::Copy => MergeConflictClass::CreateCreate,
    OpKind::Unlink | OpKind::Rmdir => MergeConflictClass::DeleteModify,
    OpKind::Rename => MergeConflictClass::RenameRename,
    OpKind::SetMode | OpKind::SetXattr | OpKind::RemoveXattr => MergeConflictClass::MetaMeta,
    OpKind::Overwrite | OpKind::Extend | OpKind::Truncate | OpKind::Insert | OpKind::Delete => {
      MergeConflictClass::Overlap
    }
  };
  let source = (op.kind == OpKind::Rename).then_some((op.src, MergeConflictClass::RenameRename));
  std::iter::once((op.path, class)).chain(source)
}

/// The bytes a retained conflict window costs the rejected-result cache: its path, its range and
/// its class — what the cache actually holds for it.
fn window_bytes(window: &ConflictWindow) -> usize {
  window
    .path
    .len()
    .saturating_add(size_of::<Range>())
    .saturating_add(size_of::<MergeConflictClass>())
}

/// The bytes a rejected result costs: its identity plus its windows.
fn rejected_entry_bytes(windows: &[ConflictWindow]) -> usize {
  windows
    .iter()
    .map(window_bytes)
    .fold(size_of::<[u8; 32]>(), usize::saturating_add)
}

/// What a green holds in memory beyond its durable chain (§4.2 all-cost admission; AUD-16): the
/// current files, the history retained for reconstructing earlier versions, and the rejected-result
/// cache. The service charges `history` and `rejected` as retention against the shard's budget.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RetainedBytes {
  /// Current file bytes and fixed IPC metadata payloads.
  pub content: usize,
  /// Earlier file content and IPC metadata retained for reconstruction.
  pub history: usize,
  /// The change index's bytes: the paths each version above the fold floor changed (§4.16 `changed_since`).
  pub changes: usize,
  /// The rejected-result cache's bytes.
  pub rejected: usize,
}

/// Every key of `history` whose value in effect at `at` was set after the origin (version 0): the key, that version and
/// that value (`None`: removed), for a checkpoint at `at`.
fn changed_at<K: Clone, V: Clone>(
  history: &BTreeMap<K, Vec<(u64, Option<V>)>>,
  at: u64,
) -> Vec<crate::checkpoint::Changed<K, V>> {
  history
    .iter()
    .filter_map(|(key, entries)| {
      let (version, value) = entries.iter().rev().find(|(v, _)| *v <= at)?;
      (*version > 0).then(|| crate::checkpoint::Changed {
        key: key.clone(),
        at: *version,
        value: value.clone(),
      })
    })
    .collect()
}

/// What a path's latest content value counts among the current values ([`Green::history_bytes`] leaves them out): its
/// bytes and its piece list.
fn current_bytes(value: &crate::history::Value) -> usize {
  value.own_len().saturating_add(value.list_bytes())
}

#[cfg(test)]
thread_local! {
  /// The paths this thread's folds visited ([`Green::fold_history_before`]): the changes since each fold's last floor,
  /// never the green, which `fold_tests` counts.
  pub(crate) static FOLD_PATHS_VISITED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
  /// Count of `in_replay_order` calls that hit the non-`Base`-hardlink cycle fallback (`A-947`
  /// Round 24 `R23-P1`–`R23-P3`): asserted zero by `assert_posix_rebase_oracle`.
  pub(crate) static REPLAY_CYCLE_FALLBACKS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
  /// Count of full dependency graph builds executed inside `break_rename_cycles` (`A-947` Round 27
  /// `R26-M2`): asserted O(1) waves (`<= 2` builds) for disjoint rename swap pairs.
  pub(crate) static BREAK_CYCLE_GRAPH_BUILDS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// A fold of a green's histories below a floor being taken a unit at a time ([`Green::fold_begin`], A-920 11a).
#[derive(Debug, Default)]
struct Folding {
  /// The floor it folds to.
  floor: u64,
  /// The floor it folds from.
  previous: u64,
  /// The history and change-index bytes when it began, what it released counted from.
  before: usize,
  /// Where it stands.
  phase: FoldPhase,
  /// The versions whose change-index entries the phase walks: from the last floor to this one while gathering, the
  /// floor passed while moving them below it.
  versions: Vec<u64>,
  /// The version of [`Folding::versions`] being walked.
  version_at: usize,
  /// The entry of that version next.
  entry_at: usize,
  /// The paths of the version being moved below the floor, read once at its first unit.
  version_paths: Option<Vec<String>>,
  /// The paths gathered so far.
  touched: BTreeSet<String>,
  /// The paths to fold, in order, once gathered.
  paths: Vec<String>,
  /// The next of the phase's paths, values or alone paths.
  at: usize,
  /// The content values the content folds dropped, each let go a unit (taken as it is).
  dropped: Vec<Option<crate::history::Value>>,
  /// The paths the content folds left their latest value alone.
  alone: Vec<String>,
  /// The special nodes the folds dropped.
  specials: usize,
}

/// Where a [`Folding`] stands.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum FoldPhase {
  /// Gathering the paths the change index names from the last floor to this one.
  #[default]
  Touching,
  /// Letting the copies' kept fixes go.
  Fixes,
  /// Moving the versions the floor passed below the change index's floor.
  Changes,
  /// Folding each path's content history.
  Content,
  /// Letting go each content value dropped.
  Release,
  /// Naming whole each path left its latest value alone.
  Alone,
  /// Folding each path's other histories.
  Rest,
  /// Ended.
  Ended,
}

/// Folds `path`'s history in `histories` below `floor`, where it holds one ([`fold_entries`]).
fn fold_one<T>(histories: &mut BTreeMap<String, Vec<(u64, T)>>, path: &str, floor: u64) {
  if let Some(history) = histories.get_mut(path) {
    fold_entries(history, floor);
  }
}

/// Folds the history of each of `paths` that `histories` holds below `floor` ([`fold_entries`]).
#[cfg(test)]
fn fold_paths<T>(
  histories: &mut BTreeMap<String, Vec<(u64, T)>>,
  paths: &BTreeSet<String>,
  floor: u64,
) {
  for path in paths {
    if let Some(history) = histories.get_mut(path) {
      fold_entries(history, floor);
    }
  }
}

/// Folds one `(version, value)` history below `floor`: drops every entry recorded before `floor`
/// except the last of them (the value in effect at `floor`), so lookups at or above the floor are
/// unchanged. The dropped entries are returned, for the caller to release what they held. Entries are in version
/// order, as the histories keep them.
fn fold_entries<T>(history: &mut Vec<(u64, T)>, floor: u64) -> Vec<(u64, T)> {
  let below = history
    .iter()
    .take_while(|(version, _)| *version < floor)
    .count();
  // Every entry below the floor can go when one is recorded exactly at it (that one is the value at
  // the floor); otherwise the last entry below the floor is the value in effect there and stays.
  let at_floor = history
    .get(below)
    .is_some_and(|(version, _)| *version == floor);
  let drop = if at_floor {
    below
  } else {
    below.saturating_sub(1)
  };
  if drop == 0 {
    return Vec::new();
  }
  let drop = drop.min(history.len());
  history.drain(..drop).collect()
}

/// The value of a `(version, Option<value>)` history at `version`: the last entry recorded at or
/// before it, cloned. `None` when nothing was recorded by then or the last entry was a removal.
fn history_at<T: Clone>(history: &[(u64, Option<T>)], version: u64) -> Option<T> {
  history
    .get(..history.partition_point(|(recorded, _)| *recorded <= version))
    .and_then(<[_]>::last)
    .and_then(|(_, value)| value.clone())
}

/// Whether a per-version history has an entry at a version in `(from, to]`: the model's changed-path reads and a stack's
/// restatement (A-659, `stack::levels`) both ask it. Histories are in version order, so this is a seek to the first entry
/// past `from`, never a scan of the path's whole history (a file many clients edit has an entry a version until the fold).
fn history_touches<T>(history: &[(u64, T)], from: u64, to: u64) -> bool {
  history
    .get(history.partition_point(|(version, _)| *version <= from))
    .is_some_and(|(version, _)| *version <= to)
}

/// Moves hard link `alias` from naming `old` to naming `new` in the reverse map of the links naming each target.
fn relink(links_to: &mut Dim<BTreeSet<String>>, alias: &str, old: Option<&str>, new: Option<&str>) {
  if let Some(old) = old
    && let Some(aliases) = links_to.get(old)
  {
    let mut aliases = aliases.clone();
    aliases.remove(alias);
    if aliases.is_empty() {
      links_to.remove(old);
    } else {
      links_to.insert(old, aliases);
    }
  }
  if let Some(new) = new {
    let mut aliases = links_to.get(new).cloned().unwrap_or_default();
    aliases.insert(alias.to_owned());
    links_to.insert(new, aliases);
  }
}

/// What a history's entry records, as the copy rule reads it ([`Green::covered_since`], A-626): whether the entry is
/// the key's removal.
trait Recorded {
  /// Whether the entry records the key's removal.
  fn removed(&self) -> bool;
}

impl<T> Recorded for Option<T> {
  fn removed(&self) -> bool {
    self.is_none()
  }
}

impl Recorded for bool {
  fn removed(&self) -> bool {
    !*self
  }
}

/// A history's latest entry at or below `at`: its version, and whether it records the key's removal. `None` for a key
/// with none there. A reader names its version, the head (A-752 part 3c U0): an entry a commit appends before it
/// publishes is above the head, and no reader at the head takes it for the head's; the commit's own reads name its
/// version.
fn last_entry<T: Recorded>(history: Option<&Vec<(u64, T)>>, at: u64) -> Option<(u64, bool)> {
  history
    .and_then(|history| entries_to(history, at).last())
    .map(|(version, value)| (*version, value.removed()))
}

/// A history's entries at or below `at`: the prefix a reader at version `at` reads (A-752 part 3c U0).
fn entries_to<T>(history: &[(u64, T)], at: u64) -> &[(u64, T)] {
  history
    .get(..history.partition_point(|(recorded, _)| *recorded <= at))
    .unwrap_or_default()
}

/// Where a file's bytes at a version are read from ([`Green::content_read`]).
enum ContentRead<'a> {
  /// The head's: the file holds its current value then.
  Head,
  /// A value of its history: the file changed after the version.
  Value(&'a crate::history::Value),
  /// Nowhere: the file was absent then.
  Absent,
}

/// A key's value at `version` by the module's one history rule (A-534): from its history when it has one, else its
/// current value, which it has held since version 0.
fn value_at<T: Clone>(
  history: Option<&Vec<(u64, Option<T>)>>,
  current: Option<&T>,
  version: u64,
) -> Option<T> {
  match history {
    Some(history) => history_at(history, version),
    None => current.cloned(),
  }
}

/// When a key's held value is recorded before a change ([`seed`]): the version the value dates from, where the key's
/// history does not hold it already (`Green::seed_since`), and the change's version.
#[derive(Clone, Copy)]
struct Seed {
  since: Option<u64>,
  version: u64,
}

/// Before `key`'s first recorded change since it held a value it did not record, records at `at.since` the value it held
/// (`held`, `None` when it held nothing). At version 0 by the module's one history rule (A-534): a key that held a value
/// keeps it reconstructible at every version before the change, and a key that appears records only its appearance. At
/// the version of the copy that gave it the value, for a key in a copied tree (A-586). Nothing when its history holds
/// the value already, or when the copy is the change's own version, since the copy's value then never stood at one.
fn seed<K: Ord + Clone, T>(
  history: &mut BTreeMap<K, Vec<(u64, T)>>,
  key: &K,
  held: Option<T>,
  at: Seed,
) {
  if let Some(held) = held
    && let Some(since) = at.since.filter(|since| *since != at.version)
  {
    history.entry(key.clone()).or_default().push((since, held));
  }
}

/// A value history's entry for a key's current value, for [`seed`]: `None` when the key holds none.
fn held<T: Clone>(current: Option<&T>) -> Option<Option<T>> {
  current.map(|value| Some(value.clone()))
}

/// The keys of two sorted, distinct key sequences together, sorted and each once: a green's current keys and its
/// history's, which by the module's one history rule are every key it held at any version (A-534).
fn union_keys<K: Ord>(
  current: impl Iterator<Item = K>,
  recorded: impl Iterator<Item = K>,
) -> impl Iterator<Item = K> {
  let mut current = current.peekable();
  let mut recorded = recorded.peekable();
  std::iter::from_fn(move || match (current.peek(), recorded.peek()) {
    (Some(left), Some(right)) => match left.cmp(right) {
      std::cmp::Ordering::Less => current.next(),
      std::cmp::Ordering::Greater => recorded.next(),
      std::cmp::Ordering::Equal => {
        recorded.next();
        current.next()
      }
    },
    (Some(_), None) => current.next(),
    (None, _) => recorded.next(),
  })
}

/// Format: what the change index holds for each path a restore indexes: its entry in its version, its last change
/// (`latest_change`) and its last change below the floor (`below_floor_last`).
const RESTORED_INDEX_ENTRIES: usize = 3;

/// Notes in `last` that `path` changed at `version`, when that is after the origin and later than what it holds.
fn note_last(last: &mut BTreeMap<String, u64>, path: &str, version: Option<u64>) {
  if let Some(version) = version.filter(|version| *version > 0) {
    let at = last.entry(path.to_owned()).or_insert(version);
    *at = (*at).max(version);
  }
}

/// `paths` (sorted) as a version's entries of the change index, each numbered by its place and each its path's last.
/// A version holds far fewer than 2^32 paths: the green's memory is bounded long before.
fn numbered(paths: BTreeSet<String>) -> Vec<ChangeEntry> {
  paths
    .into_iter()
    .enumerate()
    .map(|(index, path)| ChangeEntry {
      index: u32::try_from(index).unwrap_or(u32::MAX),
      path,
      last: true,
    })
    .collect()
}

/// The bytes one path costs the change index, an entry of a version's list or of the last-change map: its own bytes and
/// the version beside it.
fn change_bytes(path: &str) -> usize {
  path.len().saturating_add(size_of::<u64>())
}

/// A path a version changed, in the change index (`Green::changes`).
#[derive(Clone, Debug)]
struct ChangeEntry {
  /// Its place in its version's sorted list as the version recorded it: kept when a fold drops the entries before it.
  index: u32,
  path: String,
  /// Whether its version is the last its path changed at.
  last: bool,
}

/// One entry of the change index ([`Green::changes_after`]): a path a version changed, where it stands in that version's
/// sorted list (a walk's cursor), and whether that version is the last the path changed at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChangeAt<'a> {
  /// The version that changed the path.
  pub version: u64,
  /// The path's place among the version's changed paths.
  pub index: usize,
  /// The path.
  pub path: &'a str,
  /// Whether `version` is the last version the path changed at: the entry a walk answers it at, once.
  pub last: bool,
}

/// The paths of a per-path history that changed at a version in `(from, to]` (the model's, `test-model`).
#[cfg(feature = "test-model")]
fn paths_changed_in<'a, T: 'a, K: Into<String>>(
  histories: impl Iterator<Item = (K, &'a Vec<(u64, T)>)> + 'a,
  from: u64,
  to: u64,
) -> impl Iterator<Item = String> + 'a {
  histories
    .filter(move |(_, history)| history_touches(history, from, to))
    .map(|(path, _)| path.into())
}

/// Whether a `(version, present)` history has the entity present at `version`: the last entry at or
/// before it says so (absent when nothing was recorded by then).
fn present_at(history: &[(u64, bool)], version: u64) -> bool {
  history
    .get(..history.partition_point(|(recorded, _)| *recorded <= version))
    .and_then(<[_]>::last)
    .is_some_and(|(_, present)| *present)
}

/// Appends `(version, value)` to a per-version history, updating the last entry in place if an
/// earlier step in the same version (such as dropping replaced metadata) already recorded one.
fn push_versioned<T>(history: &mut Vec<(u64, T)>, version: u64, value: T) {
  if let Some((last_version, last_value)) = history.last_mut()
    && *last_version == version
  {
    *last_value = value;
  } else {
    history.push((version, value));
  }
}

/// The node kind removed or created by an [`Effect`], used to detect any same-increment kind
/// replacement whose old mode and attributes must be dropped before new metadata applies.
#[derive(Clone, Copy, PartialEq, Eq)]
enum EffectKind {
  Content,
  Directory,
  Symlink,
  Hardlink,
  Special,
}

impl EffectKind {
  /// Shape: five distinct node-kind bits packed into a `u8`.
  const fn mask(self) -> u8 {
    match self {
      Self::Content => 1 << 0,
      Self::Directory => 1 << 1,
      Self::Symlink => 1 << 2,
      Self::Hardlink => 1 << 3,
      Self::Special => 1 << 4,
    }
  }
}

/// The node kind removed by `effect`, if it removes a node.
fn removed_kind(effect: &Effect) -> Option<EffectKind> {
  match effect {
    Effect::RemoveContent(_) => Some(EffectKind::Content),
    Effect::RemoveDir(_) => Some(EffectKind::Directory),
    Effect::RemoveSymlink(_) => Some(EffectKind::Symlink),
    Effect::RemoveHardlink(_) => Some(EffectKind::Hardlink),
    Effect::RemoveSpecial(_) => Some(EffectKind::Special),
    _ => None,
  }
}

/// The node kind created by `effect`, if it creates a node.
fn created_kind(effect: &Effect) -> Option<EffectKind> {
  match effect {
    Effect::SetContent(..) => Some(EffectKind::Content),
    Effect::MakeDir(_) => Some(EffectKind::Directory),
    Effect::Symlink(..) => Some(EffectKind::Symlink),
    Effect::Hardlink(..) => Some(EffectKind::Hardlink),
    Effect::Special(..) => Some(EffectKind::Special),
    _ => None,
  }
}

/// Paths in `effects` that remove one node kind and create a different node kind in the same
/// version (e.g. dir <-> file, symlink/hardlink/special <-> file/dir), computed through the
/// production [`PathOrder`] pass.
#[cfg(test)]
fn kind_replaced_paths(effects: &[Effect]) -> BTreeSet<String> {
  let mut order = PathOrder::default();
  if !effects.is_empty() {
    let mut at = 0usize;
    while !order.find_run(effects, at) {
      at = at.saturating_add(1);
    }
  }
  while order.merge_one(effects) {}
  order.replaced.into_iter().collect()
}

/// The base range an op touches, for overlap testing.
fn touched_range(op: &Op) -> Range {
  match op.kind {
    OpKind::Overwrite | OpKind::Delete | OpKind::Truncate => Range::new(op.at, op.len),
    _ => Range::new(op.at, 0),
  }
}

/// Whether an op kind carries content bytes (its `src` names post-state bytes).
pub(crate) fn is_content(kind: OpKind) -> bool {
  matches!(
    kind,
    OpKind::Overwrite | OpKind::Extend | OpKind::Truncate | OpKind::Insert | OpKind::Delete
  )
}

/// Whether a path's content ops are a net op set the deriver could have composed against `base_len` bytes of
/// base content and a post-state of `post_len` bytes (`derive::compose_content`, §4.16 "Composition at seal"):
/// every op starts within the base, a removal or overwrite ends within it, a truncate ends at its end, an extend
/// starts at its end, and the bytes an op adds lie in the post-state. An ops document arrives as bytes and is
/// not checked against the file it edits when decoded, so a document that fails this is refused typed rather
/// than spliced by clamping (2026-10-06: a delete of 20 bytes from a 10-byte base, then an insert at 30, was
/// accepted as "XXZ").
fn fits_base(ops: &[Op], base_len: u64, post_len: u64) -> bool {
  ops.iter().all(|op| {
    let end = op.at.checked_add(op.len);
    let within = op.at <= base_len;
    let fits = match op.kind {
      OpKind::Delete | OpKind::Overwrite => end.is_some_and(|end| end <= base_len),
      OpKind::Truncate => end == Some(base_len),
      OpKind::Extend => op.at == base_len,
      _ => true,
    };
    let adds = matches!(op.kind, OpKind::Overwrite | OpKind::Insert | OpKind::Extend);
    let sourced = !adds
      || op
        .src
        .checked_add(op.len)
        .is_some_and(|end| end <= post_len);
    within && fits && sourced
  })
}

/// Applies content ops to `base`, drawing added bytes from `post_state` — the byte splice. Its bytes are made in one
/// buffer sized once at their length ([`made_len`]; goal 93, P7 finding (2): grown a piece at a time it doubled, about
/// twice every file an import's increments made, the largest of its churners after A-862).
fn apply(base: &[u8], ops: &[Op], post_state: crate::named::Post<'_>) -> Vec<u8> {
  apply_over((base, base.len() as u64), ops, post_state)
}

/// Whether [`apply`] reads any byte of a base of `base_len` bytes under `ops`: a run of it the ops leave between them or
/// after the last. A file the ops replace whole reads none, so a base held by its object's name alone (A-760 (b) 4d) is
/// made over with its length alone, never brought back for bytes nothing keeps.
fn keeps_base(base_len: u64, ops: &[Op]) -> bool {
  let mut pos = 0u64;
  for op in ops {
    if op.at > pos && pos < base_len {
      return true;
    }
    pos = pos.max(op.at);
    match op.kind {
      OpKind::Delete | OpKind::Overwrite => pos = pos.saturating_add(op.len),
      OpKind::Truncate => pos = base_len,
      _ => {}
    }
  }
  pos < base_len
}

/// [`apply`] over a base of `base_len` bytes whose bytes are `base`: empty for one [`keeps_base`] says nothing reads.
fn apply_over(
  (base, base_len): (&[u8], u64),
  ops: &[Op],
  post_state: crate::named::Post<'_>,
) -> Vec<u8> {
  let made = made_len(base_len, ops, post_state.len());
  let mut out = Vec::with_capacity(usize::try_from(made).unwrap_or(0));
  let mut pos = 0u64;
  for op in ops {
    if op.at > pos {
      let start = usize::try_from(pos).unwrap_or(0);
      let end = usize::try_from(op.at).unwrap_or(start).min(base.len());
      out.extend_from_slice(base.get(start..end).unwrap_or_default());
      pos = op.at;
    }
    match op.kind {
      OpKind::Delete => pos = pos.saturating_add(op.len),
      OpKind::Truncate => pos = base_len,
      OpKind::Overwrite => {
        push_slice(&mut out, post_state, op.src, op.len);
        pos = pos.saturating_add(op.len);
      }
      OpKind::Insert | OpKind::Extend => push_slice(&mut out, post_state, op.src, op.len),
      _ => {}
    }
  }
  if pos < base_len {
    out.extend_from_slice(
      base
        .get(usize::try_from(pos).unwrap_or(usize::MAX)..)
        .unwrap_or_default(),
    );
  }
  out
}

/// The length [`apply`] makes of a base of `base_len` bytes under `ops` over a post-state of `post_len` bytes, with its
/// clamps: a base run to the base, an added run to the post-state (`named::Post::span`). An ops document is not checked
/// against its base when decoded, so this is what `apply` writes, never more, where [`applied_len`] trusts the ops.
fn made_len(base_len: u64, ops: &[Op], post_len: u64) -> u64 {
  let added = |op: &Op| {
    op.src
      .saturating_add(op.len)
      .min(post_len)
      .saturating_sub(op.src)
  };
  let mut out = 0u64;
  let mut pos = 0u64;
  for op in ops {
    if op.at > pos {
      out = out.saturating_add(op.at.min(base_len).saturating_sub(pos));
      pos = op.at;
    }
    match op.kind {
      OpKind::Delete => pos = pos.saturating_add(op.len),
      OpKind::Truncate => pos = base_len,
      OpKind::Overwrite => {
        out = out.saturating_add(added(op));
        pos = pos.saturating_add(op.len);
      }
      OpKind::Insert | OpKind::Extend => out = out.saturating_add(added(op)),
      _ => {}
    }
  }
  out.saturating_add(base_len.saturating_sub(pos))
}

/// The files a chain entry's changes make from the post-state: each one's path, its operations, and whether it is made
/// from nothing (a copy's destination is read from its source, so it counts as made over a base).
fn changed_files(applied: &[crate::chain_entry::Applied]) -> Vec<(&str, &[Op], bool)> {
  use crate::chain_entry::Applied;
  applied
    .iter()
    .filter_map(|change| match change {
      Applied::Spliced(path, ops) => Some((path.as_str(), ops.as_slice(), false)),
      Applied::Created(path, ops) => Some((path.as_str(), ops.as_slice(), true)),
      Applied::Copied { dst, ops, .. } => Some((dst.as_str(), ops.as_slice(), false)),
      _ => None,
    })
    .collect()
}

/// The one operation that makes a file under `ops` whole from the post-state whatever the file's length before (made
/// from nothing where `created`): it alone adds bytes, and the file's length after is its length from no base and
/// from any. None where a byte of the base may survive.
fn whole_adding_op(ops: &[Op], created: bool) -> Option<&Op> {
  let mut adding = ops.iter().filter(|op| adds_content(op.kind));
  let (Some(op), None) = (adding.next(), adding.next()) else {
    return None;
  };
  let bases: &[u64] = if created { &[0] } else { &[0, ANY_BASE_LEN] };
  bases
    .iter()
    .all(|base| applied_len(*base, ops) == op.len)
    .then_some(op)
}

/// Whether a splice of `ops` over a file reads its base: unless one operation makes the file whole whatever its length
/// before (A-887: a recovery brings back a named base only for a change that reads it).
pub fn splice_reads_base(ops: &[Op]) -> bool {
  whole_adding_op(ops, false).is_none()
}

/// Marks read every run of `spans` (ascending, each from its first byte to past its last) that `op` takes a byte of, but
/// `except`, the run its change makes whole ([`Increment::replay_reads`]): the first found by halving, the rest in turn.
fn mark_runs_read(spans: &[(u64, u64)], op: &Op, except: Option<usize>, read: &mut [bool]) {
  if op.src == u64::MAX {
    return;
  }
  let end = op.src.saturating_add(op.len);
  let first = spans.partition_point(|span| span.1 <= op.src);
  for (at, span) in spans.iter().enumerate().skip(first) {
    if span.0 >= end {
      break;
    }
    if Some(at) != except
      && let Some(marked) = read.get_mut(at)
    {
      *marked = true;
    }
  }
}

/// Whether an operation of `kind` adds bytes to a file from the post-state.
fn adds_content(kind: OpKind) -> bool {
  matches!(kind, OpKind::Overwrite | OpKind::Insert | OpKind::Extend)
}

/// Format: a file's length before a splice standing for any length but none ([`Increment::replay_reads`]): a splice
/// whose length after is the same from no base and from this one is the same from every base its operations reach.
const ANY_BASE_LEN: u64 = u64::MAX >> 1;

/// The length [`apply`] makes of a base of `base_len` bytes under `ops`, without making it (A-760).
fn applied_len(base_len: u64, ops: &[Op]) -> u64 {
  let mut out = 0u64;
  let mut pos = 0u64;
  for op in ops {
    if op.at > pos {
      out = out.saturating_add(op.at.min(base_len).saturating_sub(pos.min(base_len)));
      pos = op.at;
    }
    match op.kind {
      OpKind::Delete => pos = pos.saturating_add(op.len),
      OpKind::Truncate => pos = base_len,
      OpKind::Overwrite => {
        out = out.saturating_add(op.len);
        pos = pos.saturating_add(op.len);
      }
      OpKind::Insert | OpKind::Extend => out = out.saturating_add(op.len),
      _ => {}
    }
  }
  out.saturating_add(base_len.saturating_sub(pos))
}

/// The pieces [`apply`] makes a base of `base_len` bytes into under `ops`, in order, without copying a byte (A-760,
/// [`Green::make_step`]): ranges of the base and of the post-state.
pub(crate) fn segments(base_len: u64, ops: &[Op]) -> Vec<Segment> {
  let mut pieces = Vec::new();
  let mut pos = 0u64;
  for op in ops {
    if op.at > pos {
      let len = op.at.min(base_len).saturating_sub(pos.min(base_len));
      if len > 0 {
        pieces.push(Segment::Base { start: pos, len });
      }
      pos = op.at;
    }
    match op.kind {
      OpKind::Delete => pos = pos.saturating_add(op.len),
      OpKind::Truncate => pos = base_len,
      OpKind::Overwrite => {
        pieces.push(Segment::Post {
          src: op.src,
          len: op.len,
        });
        pos = pos.saturating_add(op.len);
      }
      OpKind::Insert | OpKind::Extend => pieces.push(Segment::Post {
        src: op.src,
        len: op.len,
      }),
      _ => {}
    }
  }
  if pos < base_len {
    pieces.push(Segment::Base {
      start: pos,
      len: base_len.saturating_sub(pos),
    });
  }
  pieces
}

/// The named run `ops` make a base of `base_len` bytes into, whole and alone, by its place in `post`: one op adds
/// exactly that run's bytes and the file is no longer than it, so nothing else of the base or the post-state is in it.
fn sole_run(base_len: u64, ops: &[Op], places: &BTreeMap<(u64, u64), usize>) -> Option<usize> {
  let mut adding = ops
    .iter()
    .filter(|op| matches!(op.kind, OpKind::Overwrite | OpKind::Insert | OpKind::Extend));
  let op = adding.next()?;
  if adding.next().is_some() || applied_len(base_len, ops) != op.len {
    return None;
  }
  places.get(&(op.src, op.len)).copied()
}

/// Each whole file's place with its run, and each file named for its run's object with that object's identity.
type WholesAndNames<'lists> = (
  &'lists [(usize, usize)],
  &'lists [(usize, crate::named::Identity)],
);

/// Gives each of `wholes`' files its run's bytes (A-760, [`alone`]): last, once every other file is made. A file named
/// for its run's object (`names`, [`named_files`]) holds it by its name alone and takes no bytes, so nothing is made for
/// it, nor let go at its commit (A-920 3n); any other takes a copy of its run's bytes, which it keeps.
fn move_whole_runs(
  effects: &mut [Effect],
  read: &crate::named::Read,
  (wholes, names): WholesAndNames<'_>,
) {
  for &(place, run) in wholes {
    if let Some(Effect::SetContent(_, bytes @ None, ..)) = effects.get_mut(place) {
      *bytes = Some(if holds_place(names, place) {
        Vec::new()
      } else {
        read.run(run).to_vec()
      });
    }
  }
}

/// The files of `sole` ([`Green::sole_runs`]) whose run no other file of the version is made of: the ones that take its
/// buffer ([`move_whole_runs`]), since a buffer moves into one file.
///
/// Each run's files counted once, so the choice is the files' count times its logarithm: counted file by file against
/// every other, a revision of 4,500 files spent 121 ms here on a debug build against 54 ms for 3,000 (goal 93).
fn alone(sole: Vec<(usize, usize)>) -> Vec<(usize, usize)> {
  let mut files_of: BTreeMap<usize, usize> = BTreeMap::new();
  for (_, run) in &sole {
    let count = files_of.entry(*run).or_insert(0);
    *count = count.saturating_add(1);
  }
  sole
    .into_iter()
    .filter(|(_, run)| files_of.get(run) == Some(&1))
    .collect()
}

/// Whether `place` is one of `places`' (each an effect's place first, ascending, as [`Green::sole_runs`] gives them
/// and [`alone`] and [`named_files`] keep them): a halving search, not a walk of every one.
fn holds_place<T>(places: &[(usize, T)], place: usize) -> bool {
  places
    .binary_search_by_key(&place, |(held, _)| *held)
    .is_ok()
}

/// The files of `sole` ([`Green::sole_runs`]) named for an object (A-760 (b), [`Green::name_of`]): each whose run of
/// `runs` is its object whole (from its first byte, its length the object's), whether it takes the run's buffer or a
/// copy of it, since a name says what the bytes are, not where they came from.
fn named_files(
  sole: &[(usize, usize)],
  runs: &[crate::named::NamedRun],
) -> Vec<(usize, crate::named::Identity)> {
  sole
    .iter()
    .filter_map(|(place, run)| Some((*place, whole_object(runs, *run)?)))
    .collect()
}

/// What the preparation keeps of its sole runs as it finds them ([`note_sole`]): each file's place and run, each run's
/// count of files, and each whole object's file and name.
type SoleNotes<'n> = (
  &'n mut Vec<(usize, usize)>,
  &'n mut BTreeMap<usize, usize>,
  &'n mut Vec<(usize, crate::named::Identity)>,
);

/// The file at `place`, made of run `found` alone, kept as the preparation finds it ([`Prep::Sole`]): its run, its
/// run's count of files ([`alone`]'s), and its name where the run is its object whole ([`named_files`]'s).
fn note_sole(
  (sole, files_of, names): SoleNotes<'_>,
  (place, found): (usize, usize),
  runs: &[crate::named::NamedRun],
) {
  sole.push((place, found));
  let count = files_of.entry(found).or_insert(0);
  *count = count.saturating_add(1);
  names.extend(whole_object(runs, found).map(|identity| (place, identity)));
}

/// The object run `run` of `runs` is whole, from its first byte, its length the object's: what a file made of it alone
/// is named for ([`named_files`]); none for a run that is part of its object.
fn whole_object(runs: &[crate::named::NamedRun], run: usize) -> Option<crate::named::Identity> {
  let run = runs.get(run)?;
  (run.offset == 0 && run.len == run.identity.len).then_some(run.identity)
}

/// [`apply`], for the history's oracle (`crate::history`'s tests).
#[cfg(test)]
pub(crate) fn apply_for_tests(base: &[u8], ops: &[Op], post_state: &[u8]) -> Vec<u8> {
  apply(base, ops, crate::named::Post::inline(post_state))
}

/// Appends `len` bytes at `src` of `from` to `out`, clamped to `from`'s bounds.
fn push_slice(out: &mut Vec<u8>, from: crate::named::Post<'_>, src: u64, len: u64) {
  out.extend_from_slice(&from.span(src, len));
}

/// The node a hard link names (A-646): the path of its node record, and whether the work makes
/// the node there (else it is the node at that path at the work's base).
#[derive(Clone, Debug, PartialEq, Eq)]
struct LinkTarget {
  path: String,
  made: bool,
}

/// The node a `Link` op names (A-646): its node record in `doc`'s node table, with that record's
/// path; `None` when the record or its path is missing, an invalid document.
fn link_target(doc: &OpsDoc, node: u64) -> Option<LinkTarget> {
  let node = doc.nodes.node(node)?;
  Some(LinkTarget {
    path: doc.paths.path(node.path)?.to_owned(),
    made: node.origin == NodeOrigin::Made,
  })
}

/// The changes an increment declares, resolved from the ops document into per-dimension groups by
/// path (xattrs by path and name). The deriver has already composed each path's operations.
#[derive(Default)]
struct Resolved {
  content: BTreeMap<String, Vec<Op>>,
  creates: BTreeSet<String>,
  specials: BTreeMap<String, SpecialNode>,
  invalid: BTreeSet<String>,
  /// The renames and hard links declared with an end in a copied tree (`Green::copy_refusal`, A-586).
  across_copies: BTreeSet<String>,
  unlinks: BTreeSet<String>,
  mkdirs: BTreeSet<String>,
  rmdirs: BTreeSet<String>,
  modes: BTreeMap<String, u32>,
  symlinks: BTreeMap<String, String>,
  hardlinks: BTreeMap<String, LinkTarget>,
  renames: BTreeMap<String, String>,
  xattr_sets: Vec<(String, String, Vec<u8>)>,
  xattr_removes: Vec<(String, String)>,
  /// Each copy's destination, with what it copies (A-586, A-626).
  copies: BTreeMap<String, copy::CopySpec>,
  /// The operations on paths in the copies' trees, judged against the copied trees (`copy`, its module docs).
  copied: Option<Box<Resolved>>,
  /// The paths a resolution's replacement brings into being at the head (A-796, AC-6.13): the work's kept metadata on
  /// them is judged as for a path the increment itself establishes, since the replacement establishes it.
  resolution_establishes: BTreeSet<String>,
}

impl Resolved {
  /// One entry of the resolution let go, from the first of its collections that holds any, its copies' resolution
  /// last: whether one was (A-920 piece 3h: let go whole, a revision of 9,000 files' resolution and decision took 1.5 ms
  /// of one step on a debug build and 1.1 ms on a release one, the judge's).
  pub(super) fn release_one(&mut self) -> bool {
    self.content.pop_first().is_some()
      || self.creates.pop_first().is_some()
      || self.specials.pop_first().is_some()
      || self.invalid.pop_first().is_some()
      || self.across_copies.pop_first().is_some()
      || self.unlinks.pop_first().is_some()
      || self.mkdirs.pop_first().is_some()
      || self.rmdirs.pop_first().is_some()
      || self.modes.pop_first().is_some()
      || self.symlinks.pop_first().is_some()
      || self.hardlinks.pop_first().is_some()
      || self.renames.pop_first().is_some()
      || self.xattr_sets.pop().is_some()
      || self.xattr_removes.pop().is_some()
      || self.copies.pop_first().is_some()
      || self.resolution_establishes.pop_first().is_some()
      || self.release_copied_one()
  }

  /// One entry of the copies' resolution let go, and it with its last: whether one was.
  fn release_copied_one(&mut self) -> bool {
    let Some(copied) = self.copied.as_mut() else {
      return false;
    };
    if !copied.release_one() {
      self.copied = None;
    }
    true
  }

  /// The resolution's end once every op is resolved ([`Green::resolve_some`]): each IPC node made at a path the work
  /// also does anything else at is invalid, and the copies split from what lands in their trees.
  fn finish_resolving(&mut self) {
    // One end, the stepped one's: taken to its end here ([`finishing::Finishing`], an entry a unit in a judge's steps).
    let mut finishing = finishing::Finishing::default();
    while !finishing.step(self) {}
  }

  /// The paths this increment removes (unlinks, rmdirs and rename sources) — a directory removal's
  /// emptiness check consults this so a directory emptied within the same increment is removable.
  fn cleared(&self) -> BTreeSet<String> {
    let mut cleared = self.unlinks.clone();
    cleared.extend(self.rmdirs.iter().cloned());
    cleared.extend(self.renames.values().cloned());
    cleared
  }

  /// Whether `self` adds or edits any node strictly beneath `prefix` (`"{path}/"` for a non-empty
  /// directory `path`, `""` for the root) in O(log N) via range lookups (`A-947` Round 13
  /// `R12-B1`): regular files, directories, symlinks, hard links, IPC nodes, rename destinations,
  /// copy destinations, or content edits.
  pub(super) fn adds_child_beneath(&self, prefix: &str) -> bool {
    set_has_strict_child(&self.creates, prefix)
      || set_has_strict_child(&self.mkdirs, prefix)
      || map_has_strict_child(&self.symlinks, prefix)
      || map_has_strict_child(&self.hardlinks, prefix)
      || map_has_strict_child(&self.specials, prefix)
      || map_has_strict_child(&self.renames, prefix)
      || map_has_strict_child(&self.copies, prefix)
      || map_has_strict_child(&self.content, prefix)
  }

  /// Whether `self` declares more than one mutually-exclusive node-kind creation or file-edit at
  /// `path` (e.g., `Create + Mkdir`, `Unlink + Mkdir + Overwrite`, `Create + Symlink`, `Create +
  /// Rename`), which would otherwise commit dual-kind corruption at `path` (`A-947` Round 13
  /// `R12-B2`).
  fn has_conflicting_creations(&self, path: &str) -> bool {
    let created = self.creates.contains(path);
    let renamed = self.renames.contains_key(path);
    let content_only = !created && !renamed && self.content.contains_key(path);
    [
      created,
      renamed,
      content_only,
      self.mkdirs.contains(path),
      self.symlinks.contains_key(path),
      self.hardlinks.contains_key(path),
      self.specials.contains_key(path),
    ]
    .into_iter()
    .filter(|&present| present)
    .count()
      > 1
  }

  /// Marks `path` invalid when `self` declares conflicting node-kind creations at `path`.
  fn check_kind_conflict(&mut self, path: &str) {
    if self.has_conflicting_creations(path) {
      self.invalid.insert(path.to_owned());
    }
  }

  /// Whether this increment declares anything of `path` beyond writes (A-669): it removes it or renames it away (one of
  /// `cleared`, [`Resolved::cleared`]), creates it, renames another file onto it, or makes a hard or symbolic link
  /// there. Writes declared at a link and nothing else of it are the ones a node passes on with (`Green::handed_home`).
  fn declares_more_than_writes(&self, path: &str, cleared: &BTreeSet<String>) -> bool {
    cleared.contains(path)
      || self.creates.contains(path)
      || self.renames.contains_key(path)
      || self.hardlinks.contains_key(path)
      || self.symlinks.contains_key(path)
  }

  /// The node a hard link to `target` names (A-646): the node at a path at the work's base,
  /// `(path, None)`, or a node the work makes, `(path, Some(path))`. A node the work makes is one
  /// it creates or makes as an IPC node; one it renames there is the source's node, at the base;
  /// one a link it makes names is that link's node, at most one step a link it makes. `None` when
  /// the document names a node the work does not make, or links that never reach one: an invalid
  /// work. A rename resolved to its source keeps the link on the moved node, which the commit's
  /// node moves carry to the rename's destination (`Green::node_moves`).
  fn link_node<'a>(&'a self, target: &'a LinkTarget) -> Option<(&'a str, Option<&'a str>)> {
    let mut node = target;
    for _ in 0..=self.hardlinks.len() {
      let path = node.path.as_str();
      if !node.made {
        return Some((path, None));
      }
      if let Some(source) = self.renames.get(path) {
        return Some((source.as_str(), None));
      }
      match self.hardlinks.get(path) {
        Some(next) => node = next,
        None => {
          let made = self.creates.contains(path) || self.specials.contains_key(path);
          return made.then_some((path, Some(path)));
        }
      }
    }
    None
  }

  /// Whether this increment itself brings `path` into being — a file it creates or renames into, or a
  /// directory it makes. The metadata dimensions (mode, xattr) consult this so a file created and
  /// chmod'd (or xattr'd) in one increment is not a delete/modify conflict against the not-yet-
  /// committed path: the deriver composed them into one increment, so they belong together.
  fn establishes(&self, path: &str) -> bool {
    self.creates.contains(path)
      || self.mkdirs.contains(path)
      || self.renames.contains_key(path)
      || self.specials.contains_key(path)
      || self.resolution_establishes.contains(path)
  }

  /// Notes a copy to `dst` (A-586); a second copy onto one destination in one increment is no copy anyone can mean, so
  /// the destination is invalid.
  fn declare_copy(&mut self, dst: String, spec: copy::CopySpec) {
    if self.copies.insert(dst.clone(), spec).is_some() {
      self.invalid.insert(dst);
    }
  }
}

/// Whether `set` contains any key strictly greater than `prefix` that begins with `prefix`.
fn set_has_strict_child(set: &BTreeSet<String>, prefix: &str) -> bool {
  set
    .range::<str, _>((
      std::ops::Bound::Excluded(prefix),
      std::ops::Bound::Unbounded,
    ))
    .next()
    .is_some_and(|candidate| candidate.starts_with(prefix))
}

/// Whether `map` contains any key strictly greater than `prefix` that begins with `prefix`.
fn map_has_strict_child<V>(map: &BTreeMap<String, V>, prefix: &str) -> bool {
  map
    .range::<str, _>((
      std::ops::Bound::Excluded(prefix),
      std::ops::Bound::Unbounded,
    ))
    .next()
    .is_some_and(|(candidate, _)| candidate.starts_with(prefix))
}

/// What a commit applies once every other effect has landed ([`Green::commit_step`]): the files it removes, then the files it
/// sets. Removals come first, so a rename's source removal never deletes a file the same increment recreates or renames
/// into at that path.
/// A held verdict being committed a slice at a time ([`Green::begin_committing`]): the run that commits it, its
/// increment's post-state and named runs, and what its verdict resolved it to.
pub(crate) struct CommitWork {
  run: Run,
  post_state: Vec<u8>,
  runs: crate::named::RunTable,
  applied: Vec<crate::chain_entry::Applied>,
}

impl core::fmt::Debug for CommitWork {
  fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
    formatter
      .debug_struct("CommitWork")
      .field("run", &self.run)
      .finish()
  }
}

/// What [`Green::begin_applying`] makes of a recorded version: a run to take on a slice at a time, or the version its
/// entry is answered with at once, nothing begun.
pub enum Begun {
  /// Begun: taken on by [`Green::apply_step`] until it ends.
  Applying(Box<Staging>),
  /// Answered at once: the version the green owing a push stands for, an accepted increment's, or the head.
  Answered(u64),
}

/// What one [`Green::apply_step`] came to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApplyStep {
  /// More of the run is left.
  More,
  /// The run ended: the version it committed.
  Done(u64),
  /// The run ended committing nothing: the head (an apply with no owner to lend it texts, [`Green::apply_recorded`]).
  Answered(u64),
  /// The run waits for these texts, held by name alone with no bytes lent (A-760 (b) 4d), and has undone the slice that
  /// met them: its owner lends them (`Green::lend`) and takes it on again, which makes that slice again. What the owner
  /// learned by walking every effect first (`Green::recorded_unlent`), met a slice at a time instead.
  Lend(BTreeSet<crate::named::Identity>),
}

/// What a step of [`Green::committing_step`] left.
#[derive(Debug)]
pub enum CommitStep {
  /// More of the commit is left.
  More,
  /// The commit waits for these texts, held by name alone with no bytes lent, met by its check of its reads, and has
  /// undone the slice that met them: its owner lends them (`Green::lend`) and takes it on again (as [`ApplyStep::Lend`]).
  Lend(BTreeSet<crate::named::Identity>),
  /// Committed: its version, and what the chain records of it.
  Committed(u64, Vec<crate::chain_entry::Applied>),
}

/// A recorded version being applied a slice at a time ([`Green::begin_applying`]; its contract is there): the places of
/// its entry's copies, the effects made so far and the next to make, then its commit under way.
pub(crate) struct Run {
  id: [u8; 32],
  copies: Vec<usize>,
  effects: Vec<Effect>,
  at: usize,
  /// The commit's preparation, once every effect is made: a phase at a time, each a slice of the effects at a time.
  prep: Prep,
  /// The named runs' bytes, read for this apply (A-760), taken from the increment as the preparation begins.
  read: crate::named::Read,
  /// Whether the preparation checks each effect's read of a text held by name alone: a recorded version's apply does; a
  /// judged verdict's commit does not, its judge having checked them ([`Green::commit_reads`]).
  check_reads: bool,
  commit: Option<CommitRun>,
}

impl Prep {
  /// The preparation's first phase over `post`: its runs' places, found a run at a time ([`Prep::Places`]; none where
  /// it names no run).
  fn sole(post: crate::named::Post<'_>) -> Prep {
    if post.runs.is_empty() && post.declared.is_empty() {
      return Prep::Sole {
        places: BTreeMap::new(),
        sole: Vec::new(),
        files_of: BTreeMap::new(),
        names: Vec::new(),
        at: 0,
      };
    }
    Prep::Places {
      places: BTreeMap::new(),
      at: 0,
    }
  }
}

/// Where an [`Applying`] run's commit preparation is: each phase an effect at a time ([`Green::apply_step`]).
enum Prep {
  /// The entry's effects still being made.
  Effects,
  /// The runs' places found, a run a unit, from the next ([`crate::named::Post::run_place`]; A-920 piece 3d: 4.1 ms
  /// whole at 9,000 runs, debug, the import judge's last step).
  Places {
    places: BTreeMap<(u64, u64), usize>,
    at: usize,
  },
  /// Each effect's sole run ([`Green::sole_run_of`]) found, by the runs' places.
  Sole {
    places: BTreeMap<(u64, u64), usize>,
    sole: Vec<(usize, usize)>,
    /// How many of the files found so far each run makes ([`alone`]'s count, kept as they are found).
    files_of: BTreeMap<usize, usize>,
    /// The files found so far named for their run's object ([`named_files`], kept as they are found).
    names: Vec<(usize, crate::named::Identity)>,
    at: usize,
  },
  /// The files whose run makes no other file kept ([`alone`]), a file a unit (A-920 piece 3e).
  Alone {
    names: Vec<(usize, crate::named::Identity)>,
    sole: Vec<(usize, usize)>,
    files_of: BTreeMap<usize, usize>,
    wholes: Vec<(usize, usize)>,
    at: usize,
  },
  /// Each effect's read of a text held by name alone checked ([`Green::note_unlent_read`]).
  Reads {
    names: Vec<(usize, crate::named::Identity)>,
    wholes: Vec<(usize, usize)>,
    at: usize,
  },
  /// Each mapped file made ([`Green::make_mapped_one`]).
  Mapped {
    names: Vec<(usize, crate::named::Identity)>,
    wholes: Vec<(usize, usize)>,
    at: usize,
  },
  /// The whole runs' buffers moved into their files, a run a unit ([`move_whole_runs`]), once every other file is made.
  Moving {
    names: Vec<(usize, crate::named::Identity)>,
    wholes: Vec<(usize, usize)>,
    at: usize,
  },
  /// The commit begun over the effects, a part a step ([`Beginning`]).
  Beginning(Box<Beginning>),
}

/// A commit being begun over its effects, a part a step (A-920 3m): whole, its beginning had been the commit's longest
/// step, 1.2 ms at 9,000 effects (debug), and its changed-path set of String clones 0.73-0.78 ms of it. Each mapped file
/// made from the head the verdict judged, a file a unit; the node moves, the copied trees' links and the copies each a
/// whole part, beginning a step of its own; then the effects' paths put in order a unit at a time ([`PathOrder`]).
struct Beginning {
  names: Vec<(usize, crate::named::Identity)>,
  stage: BeginStage,
  /// The version's own link effects, counted as [`BeginStage::Remapping`] visits each: with none, and no link in the
  /// head, the node moves are none and walk nothing ([`BeginStage::Moves`], A-920).
  links: usize,
  /// The node moves being found, an effect a unit ([`BeginStage::Moves`]).
  moves: Option<Box<node_moves::NodeMoves>>,
  /// The paths the copies changed, in path order, once they are committed.
  copied: Vec<String>,
  /// Effect index where derived post-work effects (`node_moves`, `copy_link_effects`) begin so
  /// heir `RemoveHardlink` effects apply after the work's own `Hardlink` writes (`A-947` Round 19
  /// `R18-P3`).
  post_effects_at: usize,
  order: PathOrder,
}

/// Where a [`Beginning`] is.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BeginStage {
  /// Each mapped file made, from this effect.
  Remapping(usize),
  /// The node moves the version's effects add.
  Moves,
  /// The links a copied tree's hard links add.
  Links,
  /// The copies committed.
  Copies,
  /// The effects' paths' sorted runs found, from this effect.
  Runs(usize),
  /// The runs merged in path order, a path a unit.
  Merging,
}

/// The effects' paths put in path order, each once, a unit at a time and with no tree (A-920 3m): the paths' sorted runs
/// found an effect a unit (the verdict pushes each dimension's in path order), then merged by a heap of the runs, least
/// path first, a path a unit, each distinct path ranked. A rank is where its String goes once its effect is applied
/// ([`ChangedPaths`]), so each is made once, the one its change entry keeps.
#[derive(Default)]
struct PathOrder {
  /// Each run's next place and its end.
  runs: Vec<(usize, usize)>,
  /// The runs' indices not yet merged out, a heap by each one's next path, least at the top.
  heap: Vec<usize>,
  /// Each effect's rank among the distinct paths, by place; `u32::MAX` where an effect earlier in the order has its path.
  slot_of: Vec<u32>,
  /// The distinct paths ranked.
  ranked: u32,
  /// The place of the last path ranked.
  last: Option<usize>,
  /// Where the run being found begins.
  run_start: usize,
  /// Node kinds removed on the current path group (`EffectKind::mask` bits).
  removed_kinds: u8,
  /// Node kinds created on the current path group (`EffectKind::mask` bits).
  created_kinds: u8,
  /// Whether the current path group creates a brand-new regular file (`ContentSource::Created`),
  /// as opposed to a file-over-file rename (`ContentSource::Copied`, `A-618`).
  created_fresh_file: bool,
  /// Paths with a same-increment replacement (cross-kind transition, `RemoveDir + MakeDir`, or
  /// `RemoveContent + SetContent(_, _, _, ContentSource::Created(_))`), whose old mode and
  /// attributes must be dropped before [`CommitPhase::Effects`] runs (`A-947` Round-29 `R28-M1`).
  replaced: Vec<String>,
}

/// Format: no rank, for an effect whose path an earlier one in the order has ([`PathOrder::slot_of`]).
const NO_RANK: u32 = u32::MAX;

impl PathOrder {
  /// The path of the next place of run `run`.
  fn key<'e>(&self, effects: &'e [Effect], run: usize) -> Option<&'e str> {
    let (next, _) = *self.runs.get(run)?;
    effects.get(next).map(Effect::path)
  }

  /// Whether the heap's entry at `a` goes before the one at `b`.
  fn before(&self, effects: &[Effect], (a, b): (usize, usize)) -> bool {
    let (Some(&a), Some(&b)) = (self.heap.get(a), self.heap.get(b)) else {
      return false;
    };
    self.key(effects, a) < self.key(effects, b)
  }

  /// Run `run` added to the heap.
  fn push(&mut self, effects: &[Effect], run: usize) {
    self.heap.push(run);
    let mut at = self.heap.len().saturating_sub(1);
    while at > 0 {
      let parent = at.saturating_sub(1) / 2;
      if !self.before(effects, (at, parent)) {
        break;
      }
      self.heap.swap(at, parent);
      at = parent;
    }
  }

  /// The heap's top moved down to its place.
  fn sift_down(&mut self, effects: &[Effect]) {
    let mut at = 0usize;
    loop {
      let left = at.saturating_mul(2).saturating_add(1);
      let right = left.saturating_add(1);
      let mut least = at;
      if left < self.heap.len() && self.before(effects, (left, least)) {
        least = left;
      }
      if right < self.heap.len() && self.before(effects, (right, least)) {
        least = right;
      }
      if least == at {
        return;
      }
      self.heap.swap(at, least);
      at = least;
    }
  }

  /// The effect at `at` met in the runs' walk: a run ends before it where its path goes before the one before it.
  /// Whether it was the last.
  fn find_run(&mut self, effects: &[Effect], at: usize) -> bool {
    if self.slot_of.len() != effects.len() {
      self.slot_of = vec![NO_RANK; effects.len()];
    }
    let earlier = at.checked_sub(1).and_then(|before| effects.get(before));
    if let (Some(earlier), Some(effect)) = (earlier, effects.get(at))
      && effect.path() < earlier.path()
    {
      self.close_run(effects, at);
    }
    let last = at.saturating_add(1) >= effects.len();
    if last {
      self.close_run(effects, effects.len());
    }
    last
  }

  /// The run being found ends before `end`, a run of the heap where it holds any path.
  fn close_run(&mut self, effects: &[Effect], end: usize) {
    if end > self.run_start {
      let run = self.runs.len();
      self.runs.push((self.run_start, end));
      self.push(effects, run);
    }
    self.run_start = end;
  }

  /// Records the previous path group in [`Self::replaced`] when it removed one node kind and
  /// created a different node kind in the same version, replaced a directory via same-increment
  /// `RemoveDir + MakeDir`, replaced a special node via same-increment `RemoveSpecial + Special`
  /// (`A-947` Round-35 `R34-M1`), or replaced a removed regular file with a fresh `Create`
  /// (`RemoveContent + SetContent(_, _, _, ContentSource::Created(_))`, `A-947` Round-29 `R28-M1`,
  /// while keeping `A-618` file-over-file `ContentSource::Copied` renames untouched), then clears
  /// the per-path replacement trackers.
  fn flush_replaced(&mut self, effects: &[Effect]) {
    let dir_mask = EffectKind::Directory.mask();
    let file_mask = EffectKind::Content.mask();
    let special_mask = EffectKind::Special.mask();
    let replaced = self.removed_kinds != 0
      && self.created_kinds != 0
      && (self.removed_kinds != self.created_kinds
        || self.removed_kinds.count_ones() > 1
        || (self.removed_kinds == dir_mask && self.created_kinds == dir_mask)
        || (self.removed_kinds == special_mask && self.created_kinds == special_mask)
        || (self.removed_kinds & file_mask != 0 && self.created_fresh_file));
    if replaced
      && let Some(place) = self.last
      && let Some(effect) = effects.get(place)
    {
      self.replaced.push(effect.path().to_owned());
    }
    self.removed_kinds = 0;
    self.created_kinds = 0;
    self.created_fresh_file = false;
  }

  /// Tracks node-kind removals, creations, and fresh-file creations on the current path group.
  fn note_kind(&mut self, effect: &Effect) {
    if let Some(kind) = removed_kind(effect) {
      self.removed_kinds |= kind.mask();
    }
    if let Some(kind) = created_kind(effect) {
      self.created_kinds |= kind.mask();
    }
    if matches!(
      effect,
      Effect::SetContent(_, _, _, ContentSource::Created(_))
    ) {
      self.created_fresh_file = true;
    }
  }

  /// Ranks `next` when it begins a new path group (flushing the previous group's cross-kind
  /// replacement check) and records its node-kind transition.
  fn advance_path(&mut self, effects: &[Effect], next: usize) {
    let effect = effects.get(next);
    let path = effect.map(Effect::path);
    let last = self
      .last
      .and_then(|last| effects.get(last))
      .map(Effect::path);
    if last != path {
      self.flush_replaced(effects);
      if let Some(slot) = self.slot_of.get_mut(next) {
        *slot = self.ranked;
        self.ranked = self.ranked.saturating_add(1);
        self.last = Some(next);
      }
    }
    if let Some(effect) = effect {
      self.note_kind(effect);
    }
  }

  /// The least path left ranked, unless it is the last one's: whether any was left.
  fn merge_one(&mut self, effects: &[Effect]) -> bool {
    let Some(&top) = self.heap.first() else {
      self.flush_replaced(effects);
      return false;
    };
    let Some(&(next, end)) = self.runs.get(top) else {
      self.flush_replaced(effects);
      return false;
    };
    self.advance_path(effects, next);
    let after = next.saturating_add(1);
    if let Some(run) = self.runs.get_mut(top) {
      run.0 = after;
    }
    if after >= end {
      self.heap.swap_remove(0);
    }
    self.sift_down(effects);
    true
  }
}

/// A commit's changed paths, each once, walked in path order with no tree (A-920 3m): the effects' distinct paths in the
/// order [`PathOrder`] ranked them, each String made as its effect is applied, the one its change entry keeps; the
/// paths the copies changed; and the hard links naming a changed special, once found.
#[derive(Default)]
struct ChangedPaths {
  paths: Vec<String>,
  /// Each effect's rank in `paths`, by place ([`PathOrder::slot_of`]).
  slot_of: Vec<u32>,
  copied: Vec<String>,
  links: Vec<String>,
  /// The walk's next of `paths`, `copied` and `links`.
  at: [usize; 3],
}

impl ChangedPaths {
  /// Its next path in path order, taken from whichever list holds it ([`Green::change_one`]): none once every one is.
  fn take_next(&mut self) -> Option<String> {
    let [paths, copied, links] = self.at;
    let candidates = [
      self.paths.get(paths),
      self.copied.get(copied),
      self.links.get(links),
    ];
    let (least, _) = candidates
      .iter()
      .enumerate()
      .filter_map(|(list, path)| path.map(|path| (list, path)))
      .min_by(|(_, a), (_, b)| a.cmp(b))?;
    let (list, at) = match least {
      0 => (&mut self.paths, &mut self.at[0]),
      1 => (&mut self.copied, &mut self.at[1]),
      _ => (&mut self.links, &mut self.at[2]),
    };
    let path = list.get_mut(*at).map(core::mem::take);
    *at = at.saturating_add(1);
    path
  }
}

impl core::fmt::Debug for Run {
  fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
    formatter
      .debug_struct("Run")
      .field("made", &self.effects.len())
      .field("at", &self.at)
      .field("committing", &self.commit.is_some())
      .finish()
  }
}

/// A commit under way ([`Green::beginning_some`], [`Green::commit_step`]): its version, the effects left to apply and the
/// place of the next, the names of the files named whole, what it staged and the paths it changed.
struct CommitRun {
  version: u64,
  effects: std::vec::IntoIter<Effect>,
  place: usize,
  /// Effect index where derived post-work effects (`node_moves`, `copy_link_effects`) begin.
  post_effects_at: usize,
  names: Vec<(usize, crate::named::Identity)>,
  /// Same-increment cross-kind replacement paths whose old mode and attributes are dropped before
  /// [`CommitPhase::Effects`] applies the replacement node's own metadata.
  replaced: Vec<String>,
  staged: Staged,
  /// The paths it changed, in path order with no tree (A-920 3m); the hard links naming one that was a special join them
  /// once found (A-920 piece 1b).
  changed: ChangedPaths,
  /// The version's change entries recorded so far, in path order.
  entries: Vec<ChangeEntry>,
  /// The earlier entries its paths' change makes no longer their paths' last, each its version and path: marked at its
  /// publish, so no reader at the head sees the walk change before the head does (A-752 part 3c U3). Bounded by the
  /// paths it changed.
  unmarked: Vec<(u64, String)>,
  /// Content deltas staged during `CommitPhase::Set` and recorded into `Green::path_deltas` only at publish
  /// (`Green::publish_run`), so a staged commit abandoned mid-flight leaves `path_deltas` untouched.
  staged_deltas: Vec<(String, Vec<Op>)>,
  phase: CommitPhase,
}

/// Where a [`CommitRun`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CommitPhase {
  /// Dropping old mode and attributes on same-increment cross-kind replacement paths before their
  /// replacement metadata effects apply.
  Replaced,
  /// Applying its effects in order.
  Effects,
  /// Removing the files staged removed.
  Removed,
  /// Setting the files staged with new bytes.
  Set,
  /// Dropping the metadata of each path emptied where nothing stands there now.
  Emptied,
  /// Finding the hard links naming each changed path that was a special.
  Links,
  /// Recording each changed path in the change index.
  Changes,
  /// Ended.
  Ended,
}

/// Builds a [`CommitRun`] once [`Beginning`] has ordered the effects and collected any
/// same-increment cross-kind replacement paths.
fn finish_beginning(version: u64, effects: Vec<Effect>, begun: Beginning) -> CommitRun {
  let Beginning {
    names,
    copied,
    post_effects_at,
    order,
    ..
  } = begun;
  let ranked = usize::try_from(order.ranked).unwrap_or(0);
  let mut replaced = order.replaced;
  replaced.reverse();
  let phase = if replaced.is_empty() {
    CommitPhase::Effects
  } else {
    CommitPhase::Replaced
  };
  CommitRun {
    version,
    effects: effects.into_iter(),
    place: 0,
    post_effects_at,
    names,
    replaced,
    staged: Staged::default(),
    changed: ChangedPaths {
      paths: std::iter::repeat_with(String::new).take(ranked).collect(),
      slot_of: order.slot_of,
      copied,
      links: Vec::new(),
      at: [0; 3],
    },
    entries: Vec::new(),
    unmarked: Vec::new(),
    staged_deltas: Vec::new(),
    phase,
  }
}

/// A file, symlink, hardlink, or special removal staged for [`CommitPhase::Removed`] so every
/// removal completes before [`CommitPhase::Set`] writes any new node (`A-947` Round 19 `R18-P3`,
/// Round 35 `R34-M1`).
enum StagedRemoval {
  Content(String),
  Symlink(String),
  Hardlink(String),
  Special(String),
}

/// A file, symlink, hardlink, or special write (or derived post-work heir `RemoveHardlink`) staged
/// for [`CommitPhase::Set`] after every work removal in [`CommitPhase::Removed`] has finished
/// (`A-947` Round 19 `R18-P3`, Round 35 `R34-M1`).
enum StagedWrite {
  File(StagedFile),
  Symlink(String, String),
  Hardlink {
    path: String,
    target: String,
    made: bool,
    post_effect: bool,
  },
  RemoveHardlink(String),
  Special(String, SpecialNode),
}

#[derive(Default)]
struct Staged {
  removed: Vec<StagedRemoval>,
  set: Vec<StagedWrite>,
  /// The paths whose file, directory or link the commit removes: their mode and attributes go with them once nothing
  /// stands there (A-618).
  emptied: Vec<String>,
}

/// A file's new bytes, staged ([`Staged`]): with the ops that make them (head coordinates), and whether a rename or a
/// copied tree's edit brought them (`ContentSource::Copied`), which A-612's rule reads.
struct StagedFile {
  path: String,
  bytes: Vec<u8>,
  ops: Vec<Op>,
  renamed: bool,
  /// The object its bytes are the whole of, when a named run made it so (A-760 (b), [`Green::name_of`]).
  name: Option<crate::named::Identity>,
}

/// One accepted per-path effect to apply at commit.
enum Effect {
  /// Set an IPC inode without acquiring a live endpoint.
  Special(String, SpecialNode),
  /// Remove an IPC inode.
  RemoveSpecial(String),
  /// Set the file to these bytes, recording these ops (head coordinates) as its content delta; the last field says how a
  /// replay arrives at the same bytes (`crate::chain_entry`). The bytes are `None` only for a verdict's mapped file
  /// (`ContentSource::Mapped`): the head's file with these ops, its added bytes from the increment's post-state, made
  /// only once the verdict accepts (`Green::make_mapped`, at the start of a commit or a rebase's restatement), so a
  /// conflict, most of a busy green's verdicts, never builds a file it throws away.
  SetContent(String, Option<Vec<u8>>, Vec<Op>, ContentSource),
  /// Remove the file.
  RemoveContent(String),
  /// Create a directory.
  MakeDir(String),
  /// Remove a directory.
  RemoveDir(String),
  /// Set a path's mode.
  Mode(String, u32),
  /// Create or retarget a symlink.
  Symlink(String, String),
  /// Remove a symlink (its path is unlinked).
  RemoveSymlink(String),
  /// Create or retarget a hard link (a namespace edge to the target file); the flag is `true` when
  /// the link targets a node created in the same increment (`NodeOrigin::Made`), so [`NodeMoves`]
  /// and [`in_replay_order`] never conflate it with a removed or renamed base node at the same
  /// path (`A-947` Round 21 `R20-P2`).
  Hardlink(String, String, bool),
  /// Remove a hard link's name (the shared file's fate is the volume's concern at apply time).
  RemoveHardlink(String),
  /// Set an xattr value.
  SetXattr(String, String, Vec<u8>),
  /// Remove an xattr.
  RemoveXattr(String, String),
  /// Copy a tree by reference (A-586): its destination, its source, the source's version, whether it replaces what the
  /// destination holds (A-626), and what it changes in the head's tree it grafts when the source changed after the
  /// version (A-626 part 2).
  CopyTree {
    dst: String,
    from: String,
    version: u64,
    replace: bool,
    fix: Option<Box<crate::chain_entry::CopyFix>>,
  },
}

/// How a [`Effect::SetContent`]'s bytes come from what a chain entry records (`crate::chain_entry`).
#[derive(Clone, Debug)]
enum ContentSource {
  /// The effect's mapped ops, spliced into the file, from the increment's post-state.
  Mapped,
  /// These declared ops over nothing, from the increment's post-state.
  Created(Vec<Op>),
  /// The bytes another file holds at this version, with these ops, in those bytes' coordinates, spliced into them from
  /// the increment's post-state (A-547: a rename's destination the work edited after the rename; none for a rename
  /// alone).
  Copied(String, Vec<Op>),
}

impl Effect {
  /// What a chain entry records of this effect: no file's bytes, only how to arrive at them from the increment.
  fn applied(&self) -> crate::chain_entry::Applied {
    use crate::chain_entry::Applied;
    match self {
      Effect::Special(path, node) => Applied::Special(path.clone(), *node),
      Effect::RemoveSpecial(path) => Applied::RemoveSpecial(path.clone()),
      Effect::SetContent(path, _, ops, ContentSource::Mapped) => {
        Applied::Spliced(path.clone(), ops.clone())
      }
      Effect::SetContent(path, _, _, ContentSource::Created(declared)) => {
        Applied::Created(path.clone(), declared.clone())
      }
      Effect::SetContent(path, _, _, ContentSource::Copied(from, ops)) => Applied::Copied {
        dst: path.clone(),
        from: from.clone(),
        ops: ops.clone(),
      },
      Effect::RemoveContent(path) => Applied::RemoveContent(path.clone()),
      Effect::MakeDir(path) => Applied::MakeDir(path.clone()),
      Effect::RemoveDir(path) => Applied::RemoveDir(path.clone()),
      Effect::Mode(path, mode) => Applied::Mode(path.clone(), *mode),
      Effect::Symlink(path, target) => Applied::Symlink(path.clone(), target.clone()),
      Effect::RemoveSymlink(path) => Applied::RemoveSymlink(path.clone()),
      Effect::Hardlink(path, target, _) => Applied::Hardlink(path.clone(), target.clone()),
      Effect::RemoveHardlink(path) => Applied::RemoveHardlink(path.clone()),
      Effect::SetXattr(path, name, value) => {
        Applied::SetXattr(path.clone(), name.clone(), value.clone())
      }
      Effect::RemoveXattr(path, name) => Applied::RemoveXattr(path.clone(), name.clone()),
      Effect::CopyTree {
        dst,
        from,
        version,
        replace,
        fix,
      } => Applied::CopyTree {
        dst: dst.clone(),
        from: from.clone(),
        version: *version,
        replace: *replace,
        fix: fix.clone(),
      },
    }
  }

  /// The one key of the green's state this effect sets or removes (A-202).
  /// The path the effect changes: the key of the history it records an entry in (an xattr's, the path it is on).
  fn path(&self) -> &str {
    match self {
      Effect::Special(path, _)
      | Effect::RemoveSpecial(path)
      | Effect::SetContent(path, ..)
      | Effect::RemoveContent(path)
      | Effect::MakeDir(path)
      | Effect::RemoveDir(path)
      | Effect::Mode(path, _)
      | Effect::Symlink(path, _)
      | Effect::RemoveSymlink(path)
      | Effect::Hardlink(path, _, _)
      | Effect::RemoveHardlink(path)
      | Effect::SetXattr(path, ..)
      | Effect::RemoveXattr(path, _)
      | Effect::CopyTree { dst: path, .. } => path,
    }
  }

  /// The homes this effect moves a node away from or removes one at (A-646's node model; A-663): a rename's source, the
  /// file its destination held, and a removed file or IPC node.
  fn unhomes(&self) -> [Option<&str>; 2] {
    match self {
      Effect::SetContent(dst, _, _, ContentSource::Copied(from, _)) => {
        [Some(from.as_str()), Some(dst.as_str())]
      }
      Effect::RemoveContent(path) | Effect::RemoveSpecial(path) => [Some(path.as_str()), None],
      _ => [None, None],
    }
  }

  fn identity_key(&self) -> IdentityKey {
    match self {
      Effect::Special(path, _) | Effect::RemoveSpecial(path) => IdentityKey::Special(path.clone()),
      Effect::SetContent(path, ..) | Effect::RemoveContent(path) => IdentityKey::File(path.clone()),
      Effect::MakeDir(path) | Effect::RemoveDir(path) => IdentityKey::Dir(path.clone()),
      Effect::Mode(path, _) => IdentityKey::Mode(path.clone()),
      Effect::Symlink(path, _) | Effect::RemoveSymlink(path) => IdentityKey::Symlink(path.clone()),
      Effect::Hardlink(path, _, _) | Effect::RemoveHardlink(path) => {
        IdentityKey::Hardlink(path.clone())
      }
      Effect::SetXattr(path, name, _) | Effect::RemoveXattr(path, name) => {
        IdentityKey::Xattr(path.clone(), name.clone())
      }
      Effect::CopyTree { dst, .. } => IdentityKey::Copy(dst.clone()),
    }
  }
}

impl Green {
  /// An empty green volume at version 0.
  pub fn new() -> Green {
    Green::default()
  }

  /// Sets the most texts the green may hold by identity ([`crate::held`]), its owner's to derive; zero until set, so
  /// every hold is refused until the owner says what the green may hold. Entries held past a smaller room stay.
  pub fn set_held_room(&mut self, entries: usize) {
    self.held.room = entries;
  }

  /// Holds the head's file at `path` under `identity` (A-716; [`crate::held`]): one more holder of the block the file
  /// holds, so no byte is copied, or of the block the identity already holds. The caller names the file's bytes by
  /// `identity`; the engine does not hash them. Refused typed, nothing held: no file at `path`, the table at its room,
  /// or the identity's holders at the most a count holds.
  ///
  /// # Errors
  /// [`crate::held::HeldRefused`].
  pub fn hold_path(
    &mut self,
    identity: crate::held::Identity,
    path: &str,
  ) -> Result<(), crate::held::HeldRefused> {
    if !self.content.contains_key(path) {
      return Err(crate::held::HeldRefused::NoFile);
    }
    if self.held.hold_again(&identity)? {
      return Ok(());
    }
    self.held.room_for_one()?;
    let block = self
      .content
      .hold_block_of(path)
      .ok_or(crate::held::HeldRefused::NoFile)?;
    self
      .held
      .entries
      .insert(identity, crate::held::Entry { block, holders: 1 });
    Ok(())
  }

  /// Starts a text staged a piece at a time (A-716; [`crate::held`]): a new block named by no path, empty, which
  /// [`Green::append_staged`] fills and [`Green::seal_staged`] names or [`Green::discard_staged`] gives back.
  pub fn stage(&mut self) -> crate::held::Staged {
    crate::held::Staged {
      block: self.content.add_unnamed_block(Vec::new()),
      length: 0,
    }
  }

  /// Appends `bytes` to the staged text: a commit's svndiff window, applied, as it arrives.
  pub fn append_staged(&mut self, staged: &mut crate::held::Staged, bytes: &[u8]) {
    self.content.append_to_block(staged.block, bytes);
    let added = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    staged.length = staged.length.saturating_add(added);
  }

  /// Names the staged text `identity` (the caller names its bytes, as [`Green::hold_bytes`]'s caller does): held, one
  /// holder; or, where `identity` is held already, one more holder of that block and the staged block given back.
  /// Refused typed, the staged block given back and nothing held: the table at its room, or the identity's holders at
  /// the most a count holds.
  ///
  /// # Errors
  /// [`crate::held::HeldRefused`].
  pub fn seal_staged(
    &mut self,
    staged: crate::held::Staged,
    identity: crate::held::Identity,
  ) -> Result<(), crate::held::HeldRefused> {
    let crate::held::Staged { block, .. } = staged;
    let held = match self.held.hold_again(&identity) {
      Ok(true) => Ok(true),
      Ok(false) => self.held.room_for_one().map(|()| false),
      Err(refused) => Err(refused),
    };
    match held {
      Ok(false) => {
        self
          .held
          .entries
          .insert(identity, crate::held::Entry { block, holders: 1 });
        Ok(())
      }
      Ok(true) => {
        self.content.release_block(block);
        Ok(())
      }
      Err(refused) => {
        self.content.release_block(block);
        Err(refused)
      }
    }
  }

  /// Gives a staged text's block back: its commit aborted or was refused.
  pub fn discard_staged(&mut self, staged: crate::held::Staged) {
    self.content.release_block(staged.block);
  }

  /// Holds `bytes` under `identity` with no path naming them (A-716; [`crate::held`]): an intake's object before any
  /// tree names it. Kept once: an identity already held gains a holder and its block stays. Refused typed, nothing held:
  /// the table at its room, or the identity's holders at the most a count holds.
  ///
  /// # Errors
  /// [`crate::held::HeldRefused`].
  pub fn hold_bytes(
    &mut self,
    identity: crate::held::Identity,
    bytes: &[u8],
  ) -> Result<(), crate::held::HeldRefused> {
    if self.held.hold_again(&identity)? {
      return Ok(());
    }
    self.held.room_for_one()?;
    let block = self.content.add_unnamed_block(bytes.to_vec());
    self
      .held
      .entries
      .insert(identity, crate::held::Entry { block, holders: 1 });
    Ok(())
  }

  /// The text held under `identity`, if held ([`Content`], A-760 (b) 4b).
  pub fn held(&self, identity: &crate::held::Identity) -> Option<Content<'_>> {
    self
      .held
      .entries
      .get(identity)
      .and_then(|entry| self.content.block_content(entry.block))
  }

  /// The bytes held under `identity`, if held, for a reader that holds no content plane (the engine's own and its
  /// tests'): none for a text the green holds by name alone.
  pub fn held_bytes(&self, identity: &crate::held::Identity) -> Option<&[u8]> {
    self.held(identity).and_then(|content| content.bytes().ok())
  }

  /// How many identities the green holds.
  pub fn held_count(&self) -> usize {
    self.held.entries.len()
  }

  /// One holder of `identity` fewer; its block is let go with its last holder (and freed once no file names it).
  ///
  /// # Errors
  /// [`crate::held::HeldRefused::NotHeld`] when `identity` is not held.
  pub fn release_held(
    &mut self,
    identity: &crate::held::Identity,
  ) -> Result<(), crate::held::HeldRefused> {
    if let Some(block) = self.held.release(identity)? {
      self.content.release_block(block);
    }
    Ok(())
  }

  /// A green whose version 0 is `origin` — the state captured from a complete immutable base
  /// (§4.16 "the origin version from a snapshot"; the A-9 requirement that a chain starts "from
  /// scratch or a complete immutable base"). Every dimension's current values are the origin's, with
  /// no history: by the module's one history rule each has held its value since version 0 (A-534), so
  /// a work based on version 0 composes against the origin, an untouched path takes the fast path
  /// (never changed, so last changed at 0 ≤ base 0), and `base_at(0)` reconstructs it. The head stays
  /// 0: the origin is not a delta. Deterministic: the same origin seeds the same state, which is what
  /// lets a holder recompute version 0 from the placed origin bytes.
  /// Takes the origin by value and moves its entries in, so seeding costs no copy of the origin (it cloned the whole
  /// origin to canonicalize it before 2026-11-07); [`OriginLoad`] is the same seeding in shares.
  pub fn with_origin(origin: crate::origin::Origin) -> Green {
    let mut load = OriginLoad::new(origin);
    loop {
      if let Some(green) = load.step(usize::MAX) {
        return green;
      }
    }
  }

  /// The green's checkpoint at version `at` (§4.16; [`crate::checkpoint`]): every key whose value in effect at `at` was
  /// set after the origin by its own change, with that version and value, and every increment accepted at or before
  /// `at`; every copy made at or before `at`, the keys of its tree holding then what it gave them, and, beside a copy's
  /// record alone, the identity's sum at `at` (A-626 part 3 and its continuation (1), `copy_checkpoint`). `None` when
  /// `at` is past the head or below the folded floor (its
  /// values are no longer reconstructible). With the origin it restores ([`Green::restore`]) a green that answers as
  /// this one does for every version from `at` on.
  pub fn checkpoint(&self, at: u64) -> Option<crate::checkpoint::Checkpoint> {
    let mut build = self.checkpoint_begin(at)?;
    loop {
      if let CheckpointStep::Built(checkpoint) = self.checkpoint_unit(&mut build)? {
        return Some(*checkpoint);
      }
    }
  }

  /// [`Green::checkpoint`] at `at` begun, to be built a unit at a time ([`Green::checkpoint_unit`], A-920 8a): none
  /// where it would be none.
  pub fn checkpoint_begin(&self, at: u64) -> Option<CheckpointBuild> {
    if !self.checkpoint_available(at) {
      return None;
    }
    Some(CheckpointBuild {
      at,
      trees: self.copied_trees_at(at),
      gathered: 0,
      keys: BTreeSet::new(),
      copied: crate::checkpoint::Tables::default(),
      listed: BTreeSet::new(),
    })
  }

  /// One unit of `build` ([`Green::checkpoint_begin`]): a copied tree's keys gathered, one of its keys read
  /// (`copied_key`), or the rest made whole and the checkpoint built: every changed key's value and the increments, the
  /// copies' records and the sum, the copied keys left out of the changed ones, canonical. Between units the green may
  /// take versions past `at`, which change nothing a checkpoint at `at` reads; none where the checkpoint is no longer
  /// available there (a fold past `at`, a push owed).
  pub fn checkpoint_unit(&self, build: &mut CheckpointBuild) -> Option<CheckpointStep> {
    let at = build.at;
    if !self.checkpoint_available(at) {
      return None;
    }
    if let Some(tree) = build.trees.get(build.gathered) {
      build.keys.extend(self.every_key(tree));
      build.gathered = build.gathered.saturating_add(1);
      return Some(CheckpointStep::More);
    }
    if let Some(key) = build.keys.pop_first() {
      self.copied_key(key, at, (&mut build.copied, &mut build.listed));
      return Some(CheckpointStep::More);
    }
    let copied = std::mem::take(&mut build.copied);
    let listed = std::mem::take(&mut build.listed);
    let copies = self.copy_records_at(at);
    // The sum stands for what the copies' entries hold beyond the restored state's own, so it travels beside a copy's
    // record alone: without one, a restore's own entries are the identity (A-626 part 3, continued (1)).
    let sum = (!copies.is_empty()).then(|| self.sum_at(at));
    let (files, named) = self.changed_content_at(at);
    let mut checkpoint = crate::checkpoint::Checkpoint {
      version: at,
      accepted: self
        .accepted
        .iter()
        .filter(|(_, version)| **version <= at)
        .map(|(id, version)| (*id, *version))
        .collect(),
      signatures: self
        .signatures
        .range(..=at)
        .map(|(version, signature)| (*version, *signature))
        .collect(),
      files,
      named,
      dirs: self
        .dir_history
        .iter()
        .filter_map(|(path, history)| {
          let (version, present) = history.iter().rev().find(|(v, _)| *v <= at)?;
          (*version > 0).then(|| crate::checkpoint::Changed {
            key: path.clone(),
            at: *version,
            value: present.then_some(()),
          })
        })
        .collect(),
      modes: changed_at(&self.mode_history, at),
      symlinks: changed_at(&self.symlink_history, at),
      hardlinks: changed_at(&self.hardlink_history, at),
      specials: changed_at(&self.special_history, at),
      xattrs: changed_at(&self.xattr_history, at),
      copies,
      copied,
      sum,
      head_check: None,
    };
    Green::leave_out_copied(&mut checkpoint, &listed);
    checkpoint.canonicalize();
    Some(CheckpointStep::Built(Box::new(checkpoint)))
  }

  /// Whether a checkpoint at `at` is available: none where the green owes a push (P2: it has no content to fold into
  /// one), or `at` is past the head or below the folded floor (its values are no longer reconstructible).
  fn checkpoint_available(&self, at: u64) -> bool {
    self.owed.is_none() && at <= self.head() && at >= self.folded_below && at >= self.deltas_from
  }

  /// Begins cooperatively encoding this green's checkpoint at `at` (with optional `head_check`)
  /// into a single pre-sized buffer without cloning carried file bytes up front
  /// ([`CheckpointEncoder`]). Returns `None` under the exact same preconditions as
  /// [`Green::checkpoint`].
  pub fn begin_checkpoint_encode(
    &self,
    at: u64,
    head_check: Option<(u64, [u8; 32])>,
  ) -> Option<CheckpointEncoder> {
    if self.owed.is_some() || at > self.head() || at < self.folded_below || at < self.deltas_from {
      return None;
    }
    let (copied, listed) = self.collect_copied_at(at);
    let copies = self.copy_records_at(at);
    let sum = (!copies.is_empty()).then(|| self.sum_at(at));
    let (mut planned_files, named) = self.planned_content_at(at, &listed);
    planned_files.sort_by(|a, b| a.key.cmp(&b.key));
    let mut meta = crate::checkpoint::Checkpoint {
      version: at,
      accepted: self
        .accepted
        .iter()
        .filter(|(_, version)| **version <= at)
        .map(|(id, version)| (*id, *version))
        .collect(),
      signatures: self
        .signatures
        .range(..=at)
        .map(|(version, signature)| (*version, *signature))
        .collect(),
      files: Vec::new(),
      named,
      dirs: self
        .dir_history
        .iter()
        .filter_map(|(path, history)| {
          let (version, present) = history.iter().rev().find(|(v, _)| *v <= at)?;
          (*version > 0).then(|| crate::checkpoint::Changed {
            key: path.clone(),
            at: *version,
            value: present.then_some(()),
          })
        })
        .collect(),
      modes: changed_at(&self.mode_history, at),
      symlinks: changed_at(&self.symlink_history, at),
      hardlinks: changed_at(&self.hardlink_history, at),
      specials: changed_at(&self.special_history, at),
      xattrs: changed_at(&self.xattr_history, at),
      copies,
      copied,
      sum,
      head_check,
    };
    Green::leave_out_copied(&mut meta, &listed);
    let out = meta.encode_prefix(&planned_files);
    Some(CheckpointEncoder {
      at,
      meta: Some(meta),
      planned_files,
      next_file: 0,
      file_off: 0,
      header_written: false,
      out,
    })
  }

  /// Collects copied-tree tables and listed keys at `at` via [`Green::copied_trees_at`] and
  /// [`Green::copied_key`], matching [`Green::checkpoint_begin`]/[`Green::checkpoint_unit`].
  fn collect_copied_at(&self, at: u64) -> (crate::checkpoint::Tables, BTreeSet<IdentityKey>) {
    let mut keys = BTreeSet::new();
    for tree in self.copied_trees_at(at) {
      keys.extend(self.every_key(&tree));
    }
    let mut copied = crate::checkpoint::Tables::default();
    let mut listed = BTreeSet::new();
    for key in keys {
      self.copied_key(key, at, (&mut copied, &mut listed));
    }
    (copied, listed)
  }

  /// Metadata-only counterpart to [`Green::changed_content_at`] for [`CheckpointEncoder`]: returns
  /// the planned carried files (paths, versions, lengths — zero byte clones) and named files, with
  /// paths in `listed` excluded.
  fn planned_content_at(
    &self,
    at: u64,
    listed: &BTreeSet<IdentityKey>,
  ) -> (
    Vec<crate::checkpoint::PlannedFile>,
    Vec<crate::checkpoint::NamedFile>,
  ) {
    let mut planned = Vec::new();
    let mut named = Vec::new();
    for (path, entries) in self.content_history.iter() {
      let Some((version, value)) = entries.iter().rev().find(|(v, _)| *v <= at) else {
        continue;
      };
      if *version == 0 || listed.contains(&IdentityKey::File(path.clone())) {
        continue;
      }
      let name = value.as_ref().and_then(|value| {
        let name = self
          .content
          .blocks()
          .name(value.whole_block(&self.chunks)?)?;
        (u64::try_from(value.len()).ok() == Some(name.len)).then_some(name)
      });
      match name {
        Some(identity) => named.push(crate::checkpoint::NamedFile {
          key: path,
          at: *version,
          identity,
        }),
        None => planned.push(crate::checkpoint::PlannedFile {
          key: path,
          at: *version,
          len: value.as_ref().map(|v| v.len()),
        }),
      }
    }
    (planned, named)
  }

  /// Appends `[from, to)` of `path`'s content history value in effect at `at` directly into `out`.
  fn append_history_slice(
    &self,
    path: &str,
    at: u64,
    (from, to): (usize, usize),
    out: &mut Vec<u8>,
  ) -> Option<usize> {
    let entries = self.content_history.get(path)?;
    let (_, value) = entries.iter().rev().find(|(v, _)| *v <= at)?;
    let value = value.as_ref()?;
    value.append_range((&self.chunks, self.content.blocks()), from, to, out)
  }

  /// A green restored from its `origin` and a `checkpoint` of it (§4.16, §4.8 recovery): the origin's state with every
  /// key the checkpoint names set to its value there (its history one entry, its last change the checkpoint's), the
  /// accepted identities restored, and the head at the checkpoint's version with no delta before it, so every later
  /// increment replays onto it as onto the green the checkpoint was taken from, and a base below it is refused
  /// ([`Outcome::BaseUnavailable`]). Deterministic: the same origin and checkpoint restore the same green. A file the
  /// checkpoint names (A-869) is restored by its name alone, its bytes read by nothing (A-760 (b) 4d).
  pub fn restore(
    origin: crate::origin::Origin,
    checkpoint: &crate::checkpoint::Checkpoint,
  ) -> Green {
    Green::with_origin(origin).with_checkpoint(checkpoint)
  }

  /// This green, seeded from its origin and at version 0 with no increment yet, with `checkpoint` applied: what
  /// [`Green::restore`] does after its seeding, so a recovery that seeds the origin a share at a time ([`OriginLoad`])
  /// restores the same green as the one call does. Each named file is a block named for its object holding no bytes,
  /// as the version that made it named it (A-869; A-760 (b) 4d): nothing is read, and the block's hold of its object is
  /// drained by the owner ([`Green::take_name_holds`]) as every named block's is.
  pub fn with_checkpoint(mut self, checkpoint: &crate::checkpoint::Checkpoint) -> Green {
    let green = &mut self;
    for changed in &checkpoint.files {
      green.restore_file(changed);
    }
    for file in &checkpoint.named {
      green.restore_named_file(file);
    }
    for changed in &checkpoint.dirs {
      green.restore_dir(changed);
    }
    for changed in &checkpoint.modes {
      green.restore_mode(changed);
    }
    for changed in &checkpoint.symlinks {
      green.restore_link(IDENTITY_TAG_SYMLINK, changed);
    }
    for changed in &checkpoint.hardlinks {
      green.restore_link(IDENTITY_TAG_HARDLINK, changed);
    }
    for changed in &checkpoint.specials {
      green.restore_special(changed);
    }
    for changed in &checkpoint.xattrs {
      green.restore_xattr(changed);
    }
    green.accepted = checkpoint.accepted.iter().copied().collect();
    green.signatures = checkpoint.signatures.iter().copied().collect();
    green.deltas_from = checkpoint.version;
    green.head_version = checkpoint.version;
    green.folded_below = checkpoint.version;
    green.identity_version = checkpoint.version;
    green.special_history_bytes = green.special_history_recounted();
    green.index_restored_changes();
    // The copied trees' keys and the copies' records after the change index, which counts the restored histories alone,
    // then the identity's sum, which stands for what the restored state's entries do not (A-626 part 3). A checkpoint
    // with no copy's record carries none: the entries placed above are the identity (A-626 part 3, continued (1)).
    green.restore_copied(&checkpoint.copied, &checkpoint.copies);
    if let Some(sum) = &checkpoint.sum {
      green.take_sum(sum);
    }
    self
  }

  /// A named file of a checkpoint (A-869): a block named for its object, holding no bytes (A-760 (b) 4d); then
  /// recorded as [`Green::restore_file`] records a carried one.
  fn restore_named_file(&mut self, file: &crate::checkpoint::NamedFile) {
    self.place_named_file(&file.key, file.identity);
    self.restore_last_changed(&file.key, file.at);
    self.clear_content_history(&file.key);
    let value = self.named_value(&file.key);
    self.push_content(file.key.clone(), file.at, Some(value));
  }

  fn restore_file(&mut self, changed: &crate::checkpoint::Changed<String, Vec<u8>>) {
    self.place_file(&changed.key, changed.value.as_deref());
    self.restore_last_changed(&changed.key, changed.at);
    self.clear_content_history(&changed.key);
    // The file just placed: its block named, not copied (A-728).
    let value = changed
      .value
      .as_ref()
      .map(|_| self.named_value(&changed.key));
    self.push_content(changed.key.clone(), changed.at, value);
  }

  fn restore_dir(&mut self, changed: &crate::checkpoint::Changed<String, ()>) {
    self.place_dir(&changed.key, changed.value.is_some());
    self.dir_history.insert(
      changed.key.clone(),
      vec![(changed.at, changed.value.is_some())],
    );
  }

  fn restore_mode(&mut self, changed: &crate::checkpoint::Changed<String, u32>) {
    self.place_mode(&changed.key, changed.value);
    self.restore_mode_changed(&changed.key, changed.at);
    self
      .mode_history
      .insert(changed.key.clone(), vec![(changed.at, changed.value)]);
  }

  fn restore_link(&mut self, tag: &[u8], changed: &crate::checkpoint::Changed<String, String>) {
    self.place_link(tag, &changed.key, changed.value.as_deref());
    let history = if tag == IDENTITY_TAG_SYMLINK {
      self.restore_symlink_changed(&changed.key, changed.at);
      &mut self.symlink_history
    } else {
      self.restore_hardlink_changed(&changed.key, changed.at);
      &mut self.hardlink_history
    };
    history.insert(
      changed.key.clone(),
      vec![(changed.at, changed.value.clone())],
    );
  }

  fn restore_special(&mut self, changed: &crate::checkpoint::Changed<String, SpecialNode>) {
    self.place_special(&changed.key, changed.value);
    self.restore_special_changed(&changed.key, changed.at);
    self
      .special_history
      .insert(changed.key.clone(), vec![(changed.at, changed.value)]);
  }

  fn restore_xattr(&mut self, changed: &crate::checkpoint::Changed<(String, String), Vec<u8>>) {
    let (path, name) = &changed.key;
    self.place_xattr(path, name, changed.value.as_deref());
    self.xattr_changed.restore(changed.key.clone(), changed.at);
    self.xattr_history.insert(
      changed.key.clone(),
      vec![(changed.at, changed.value.clone())],
    );
  }

  /// The head version: the checkpoint's version, if restored from one, plus the versions committed since.
  pub fn head(&self) -> u64 {
    self.head_version
  }

  /// Non-vacuity counter: content-merge ops placed via the O(log intervals) pure-overwrite index.
  pub fn overwrite_index_hits(&self) -> u64 {
    self.overwrite_index_hits.get()
  }

  /// The content delta committed at exact `version` on `path`, if any.
  pub(super) fn delta_for(&self, version: u64, path: &str) -> Option<&[Op]> {
    self.path_deltas.get(path)?.delta_at(version)
  }

  /// The oldest base the green still judges and maps: the version it was restored at from a checkpoint, else 0.
  pub fn mappable_from(&self) -> u64 {
    self.deltas_from
  }

  /// The identity of the green's state at the head (§4.16 "the manifest identity": what a holder
  /// "recomputes … before serving the version" and "compares … with the record at every version",
  /// D-27 "mismatch fatal-and-loud"): a hash of a canonical encoding of every entry of every
  /// dimension — every field length-prefixed and tagged by kind — so two engines that
  /// applied the same increments to the same origin hash to the same identity, and a single
  /// differing byte anywhere (a file's content, a mode, a link target, an attribute) changes it.
  /// A function of the state alone; it reads no clock. Since A-202 it is the set hash of every
  /// entry (`crate::identity`), brought up to date here by the keys changed since it was last read,
  /// so a read costs what changed since the last one, not what the green holds, and a commit pays
  /// nothing for it; it equals [`Green::head_identity_from_scratch`] in every state (it hashed every
  /// byte the green holds on each call before). Mutable only to keep that running sum.
  pub fn head_identity(&mut self) -> [u8; 32] {
    self.fold_identity();
    self.identity.identity()
  }

  /// Brings the set hash from `identity_version` to the head: for each key a commit changed since, its entry at
  /// `identity_version` (read from the histories, which hold every version at or above the fold floor, kept at or
  /// below `identity_version` by [`Green::fold_history_before`]) is subtracted and its current entry added. O(the keys
  /// changed since the identity was last read), each once however often it changed. A copy made since adds its own
  /// entry, which stands for every entry it brought, and a key it brought that changed since also gives back the entry
  /// the copy gave it (A-586, [`Green::identity_moves`]).
  fn fold_identity(&mut self) {
    while !self.fold_identity_step(usize::MAX) {}
  }

  /// Brings at most `keys` of the keys changed since the identity was last read up to the head (A-579), each moved from
  /// the version its entry was taken at (`identity_folded`, else `identity_version`); whether none is left, the identity
  /// then the set hash at the head. A caller with a large backlog (a checkpoint after thousands of versions) folds it a
  /// slice a step, so no one step hashes every file the green changed since the identity was last read: each key's
  /// move reads its entry at its own version and at the head, so commits between two steps leave every key exact.
  pub fn fold_identity_step(&mut self, keys: usize) -> bool {
    for _ in 0..keys {
      let Some(key) = self.identity_dirty.pop_first() else {
        break;
      };
      let since = self.identity_since(&key);
      let (out, into) = if self.identity_out.remove(&key) {
        // Its own entry left the sum at its change (`mark_dirty`): what a copy since gave it, and its entry now.
        (
          self.copied_entries(&key, since),
          self.identity_entries_at_head(&key),
        )
      } else {
        self.identity_moves(&key, since)
      };
      for entry in &out {
        self.identity.remove(entry);
      }
      for entry in &into {
        self.identity.add(entry);
      }
      self.identity_folded.insert(key, self.head());
    }
    if !self.identity_dirty.is_empty() {
      return false;
    }
    self.identity_folded.clear();
    self.identity_out.clear();
    self.identity_version = self.head();
    true
  }

  /// The version `key`'s entry in the identity's sum was taken at (A-579): the version it was folded at alone, if it was
  /// since the identity was last whole, else the version the identity is whole at.
  fn identity_since(&self, key: &IdentityKey) -> u64 {
    self
      .identity_folded
      .get(key)
      .copied()
      .unwrap_or(self.identity_version)
  }

  /// Marks `key` changed by the commit under way (A-202, A-579 (b)). A file's key changed for the first time since its
  /// entry was taken holds, until this change, the bytes it held then; on a green with no copy record (whose entries
  /// a copy's entry may stand for, A-586) its entry is taken out of the sum now, from its current bytes, so the fold
  /// adds its entry at the head and reads no history for it: one hash a changed file, not two and a reconstruction.
  /// Every other key is only marked, its move made whole by the fold.
  ///
  /// Written aside until the commit's publish (A-752 part 3c U5, [`last_changes::IdentityAside`]). A key a published
  /// commit left dirty, unfolded, is marked too, its entry left as it is: a reader's fold between a staged commit's turns
  /// may fold it at the head from the published maps, which the stage's forks leave as they were (U7), and the stage's
  /// mark makes the fold after the publish move it again, from there; with no fold between, the publish's mark is the
  /// key's own. Only a key first changed since the identity was read has its entry taken out here.
  fn mark_dirty(&mut self, key: IdentityKey) {
    if !self.identity_aside.dirty(key.clone()) || self.identity_dirty.contains(&key) {
      return;
    }
    if let IdentityKey::File(path) = &key
      && self.copies.is_empty()
    {
      if let Some(digest) = self.content.digest_of(path) {
        self
          .identity_aside
          .taken(key.clone(), file_entry(path, digest));
      }
      self
        .identities_taken_at_change
        .set(self.identities_taken_at_change.get().saturating_add(1));
    }
  }

  /// `key`'s own entries at the head (none where it is absent; a copy's are its records', none here).
  fn identity_entries_at_head(&self, key: &IdentityKey) -> Vec<crate::identity::Entry> {
    match key {
      IdentityKey::File(path) => self
        .content
        .digest_of(path)
        .map(|digest| file_entry(path, digest))
        .into_iter()
        .collect(),
      _ => self.entries_of(key, self.head()).1.into_iter().collect(),
    }
  }

  /// The file keys whose entry was taken out of the identity at their first change (A-579 (b)): the non-vacuity count
  /// of [`Green::mark_dirty`]'s taking.
  pub fn identities_taken_at_change(&self) -> u64 {
    self.identities_taken_at_change.get()
  }

  /// The keys changed since the identity was last brought to the head (A-579): what its next read folds.
  pub fn identity_backlog(&self) -> usize {
    self.identity_dirty.len()
  }

  /// What `key` moves the set hash by from `since` to the head (A-202, A-586): the entries out (its own at `since`, and
  /// the one each copy made since gave it, which the copy's entry stands for) and in (its own at the head; for a copy's
  /// destination, the entries of the copies made there since).
  fn identity_moves(
    &self,
    key: &IdentityKey,
    since: u64,
  ) -> (Vec<crate::identity::Entry>, Vec<crate::identity::Entry>) {
    if let IdentityKey::Copy(dst) = key {
      return (Vec::new(), self.copy_entries_after(dst, since));
    }
    let (old, new) = self.entries_of(key, since);
    let mut out: Vec<crate::identity::Entry> = old.into_iter().collect();
    out.extend(self.copied_entries(key, since));
    (out, new.into_iter().collect())
  }

  /// `key`'s identity entry at version `since` and at the head (`None` where it was absent).
  fn entries_of(
    &self,
    key: &IdentityKey,
    since: u64,
  ) -> (
    Option<crate::identity::Entry>,
    Option<crate::identity::Entry>,
  ) {
    match key {
      IdentityKey::File(path) => (
        self
          .digest_at(path, since)
          .map(|digest| file_entry(path, digest)),
        self
          .content
          .digest_of(path)
          .map(|digest| file_entry(path, digest)),
      ),
      IdentityKey::Special(path) => (
        self
          .special_at(path, since)
          .map(|node| special_entry(path, &node)),
        self
          .specials
          .get(path)
          .map(|node| special_entry(path, node)),
      ),
      IdentityKey::Dir(path) => (
        self.dir_at(path, since).then(|| dir_entry(path)),
        self.dirs.contains_key(path).then(|| dir_entry(path)),
      ),
      IdentityKey::Mode(path) => (
        self.mode_at(path, since).map(|mode| mode_entry(path, mode)),
        self.modes.get(path).map(|mode| mode_entry(path, *mode)),
      ),
      IdentityKey::Symlink(path) => (
        self
          .symlink_at(path, since)
          .map(|target| link_entry(IDENTITY_TAG_SYMLINK, path, &target)),
        self
          .symlinks
          .get(path)
          .map(|target| link_entry(IDENTITY_TAG_SYMLINK, path, target)),
      ),
      IdentityKey::Hardlink(path) => (
        self
          .hardlink_at(path, since)
          .map(|target| link_entry(IDENTITY_TAG_HARDLINK, path, &target)),
        self
          .hardlinks
          .get(path)
          .map(|target| link_entry(IDENTITY_TAG_HARDLINK, path, target)),
      ),
      IdentityKey::Xattr(path, name) => (
        self
          .xattr_at(path, name, since)
          .map(|value| xattr_entry(path, name, &value)),
        self
          .xattrs
          .get(path, name)
          .map(|value| xattr_entry(path, name, value)),
      ),
      // A copy's entries are no key's: `Green::identity_moves` takes them from its records.
      IdentityKey::Copy(_) => (None, None),
    }
  }

  /// A key's value at `version` by the module's one history rule and its copies (A-534, A-586): while it holds what the
  /// latest copy above `path` gave it, its current value from that copy's version on and its own history before (absent
  /// where it has none); otherwise its history when it has one, else its current value.
  fn read_at<T: Clone>(
    &self,
    path: &str,
    history: Option<&Vec<(u64, Option<T>)>>,
    current: Option<&T>,
    version: u64,
  ) -> Option<T> {
    let head = self.head();
    match self.covered_since(path, last_entry(history, head), head) {
      Some(since) if version >= since => current.cloned(),
      Some(_) => history.and_then(|history| history_at(history, version)),
      None => value_at(history, current, version),
    }
  }

  /// A path's IPC node at `version` ([`Green::read_at`]).
  fn special_at(&self, path: &str, version: u64) -> Option<SpecialNode> {
    self.read_at(
      path,
      self.special_history.get(path),
      self.specials.get(path),
      version,
    )
  }

  /// Whether a directory stood at `path` at `version`, by the module's one history rule and its copies (A-534, A-586).
  fn dir_at(&self, path: &str, version: u64) -> bool {
    let history = self.dir_history.get(path);
    match self.covered_since(path, last_entry(history, self.head()), self.head()) {
      Some(since) if version >= since => self.dirs.contains_key(path),
      Some(_) => history.is_some_and(|history| present_at(history, version)),
      None => match history {
        Some(history) => present_at(history, version),
        None => self.dirs.contains_key(path),
      },
    }
  }

  /// A path's mode at `version` ([`Green::read_at`]).
  fn mode_at(&self, path: &str, version: u64) -> Option<u32> {
    self.read_at(
      path,
      self.mode_history.get(path),
      self.modes.get(path),
      version,
    )
  }

  /// A symbolic link's target at `version` ([`Green::read_at`]).
  fn symlink_at(&self, path: &str, version: u64) -> Option<String> {
    self.read_at(
      path,
      self.symlink_history.get(path),
      self.symlinks.get(path),
      version,
    )
  }

  /// A hard link's target at `version` ([`Green::read_at`]).
  fn hardlink_at(&self, path: &str, version: u64) -> Option<String> {
    self.read_at(
      path,
      self.hardlink_history.get(path),
      self.hardlinks.get(path),
      version,
    )
  }

  /// An attribute's value at `version`, read from its history as every dimension's is: a Mercurial green's changeset at
  /// the version its reader read, by the head attribute (A-887).
  pub fn xattr_at(&self, path: &str, name: &str, version: u64) -> Option<Vec<u8>> {
    self.read_at(
      path,
      self.xattr_history.get(&(path.to_owned(), name.to_owned())),
      self.xattrs.get(path, name),
      version,
    )
  }

  /// Whether `path` is or ever was an IPC node: a special now, or one whose node has a history (A-534: by the one
  /// history rule a special unchanged since version 0 has none, so the history alone no longer says it).
  fn was_special(&self, path: &str) -> bool {
    self.specials.contains_key(path)
      || self.special_history.contains_key(path)
      || self
        .special_seen
        .as_ref()
        .is_some_and(|seen| seen.contains(path))
  }

  /// Of `judged`'s paths and the links naming them, those that were special here ([`Green::was_special`]): what a preview
  /// forked from this green must know of its history to record the verdict's changes as this green would (A-805).
  pub(super) fn special_seen_for(&self, judged: &Judged) -> BTreeSet<String> {
    let mut paths: BTreeSet<String> = BTreeSet::new();
    for effect in &judged.effects {
      let path = effect.path();
      paths.insert(path.to_owned());
      paths.extend(self.links_to.get(path).into_iter().flatten().cloned());
    }
    paths.retain(|path| self.was_special(path));
    paths
  }

  /// Gives a preview what its source knew was special ([`Green::special_seen_for`]).
  pub(super) fn know_special(&mut self, seen: BTreeSet<String>) {
    self.special_seen = Some(seen);
  }

  /// [`Green::head_identity`] recounted from scratch over every current entry: the oracle the running set hash is
  /// held equal to (`crates/merge/tests/identity.rs`), O(everything the green holds).
  pub fn head_identity_from_scratch(&self) -> [u8; 32] {
    let mut set = crate::identity::SetHash::default();
    self.add_state_entries(&mut set);
    // Each copy's entry in, and the entries of the tree it copied out: the running sum adds the one and never the
    // others (A-586). The recount reads each source at its version, so it holds while the histories reach that far: for
    // a copy made at or before the checkpoint the green was restored from, they do not, and the checkpoint's sum gave
    // what those copies stand for (`copies_before`, A-626 part 3).
    for (dst, records) in &self.copies {
      for record in records
        .iter()
        .filter(|record| record.version > self.deltas_from)
      {
        set.add(&copy_entry(dst, &record.source, record.source_version));
        for entry in self.copied_tree_entries(dst, record) {
          set.remove(&entry);
        }
      }
    }
    if let Some(before) = &self.copies_before {
      set.add_sum(before);
    }
    set.identity()
  }

  /// Every entry of the current state, added to `set` ([`Green::head_identity_from_scratch`]).
  fn add_state_entries(&self, set: &mut crate::identity::SetHash) {
    for (path, node) in self.specials.iter() {
      set.add(&special_entry(&path, node));
    }
    // The oracle hashes every file's bytes itself, never a block's digest, so a digest made wrong is a difference here; a
    // file held by its object's name alone takes the name, the plain BLAKE3 of its bytes (A-873).
    for (path, content) in self.content.iter() {
      set.add(&match content {
        Content::Bytes(bytes) => file_entry_of(&path, bytes),
        Content::Named(identity) => file_entry(&path, (identity.len, identity.hash)),
      });
    }
    for path in self.dirs.keys() {
      set.add(&dir_entry(&path));
    }
    for (path, mode) in self.modes.iter() {
      set.add(&mode_entry(&path, *mode));
    }
    for (path, target) in self.symlinks.iter() {
      set.add(&link_entry(IDENTITY_TAG_SYMLINK, &path, target));
    }
    for (path, target) in self.hardlinks.iter() {
      set.add(&link_entry(IDENTITY_TAG_HARDLINK, &path, target));
    }
    for ((path, name), value) in self.xattrs.iter() {
      set.add(&xattr_entry(&path, &name, value));
    }
  }

  /// The paths any dimension of which changed at a version in `(from, to]` (§4.16 "`advance` …
  /// invalidates exactly the paths the manifest diff between the two versions names"): what an
  /// attachment moving from `from` to `to` must invalidate, read from the change index in the span's own entries, so
  /// it costs the changes in the span and never the green's tree (A-264). Every version a path changed at is an entry
  /// at or above the fold floor, so a path changed inside the span and again after it is named; below the floor each
  /// path keeps its last change before the floor, as the folded histories do. Sorted, each path once.
  pub fn changed_between(&self, from: u64, to: u64) -> Vec<String> {
    if from >= to {
      return Vec::new();
    }
    let changed: BTreeSet<&str> = self
      .changes
      .range(from.saturating_add(1)..=to)
      .flat_map(|(_, entries)| entries.iter().map(|entry| entry.path.as_str()))
      .collect();
    changed.into_iter().map(str::to_owned).collect()
  }

  /// The model of [`Green::changed_between`], for tests only (the `test-model` feature): the paths any dimension of
  /// which changed at a version in `(from, to]`, read off the per-dimension histories, a walk of every path. Product
  /// code reads the change index; this second computation stays out of it, as the oracle the index is checked against.
  #[cfg(feature = "test-model")]
  pub fn changed_between_by_histories(&self, from: u64, to: u64) -> Vec<String> {
    let mut changed: BTreeSet<String> = BTreeSet::new();
    changed.extend(paths_changed_in(self.content_history.iter(), from, to));
    changed.extend(paths_changed_in(self.special_history.iter(), from, to));
    changed.extend(paths_changed_in(self.dir_history.iter(), from, to));
    changed.extend(paths_changed_in(self.mode_history.iter(), from, to));
    changed.extend(paths_changed_in(self.symlink_history.iter(), from, to));
    changed.extend(paths_changed_in(self.hardlink_history.iter(), from, to));
    changed.extend(
      self
        .xattr_history
        .iter()
        .filter(|(_, history)| history_touches(history, from, to))
        .map(|((path, _), _)| path.clone()),
    );
    // A copy names its destination, which stands for its tree (A-586).
    changed.extend(
      self
        .copies
        .iter()
        .filter(|(_, records)| {
          records
            .iter()
            .any(|record| record.version > from && record.version <= to)
        })
        .map(|(dst, _)| dst.clone()),
    );
    // Every link at either end: by the one history rule a link unchanged since version 0 has no history (A-534). A link
    // changes with its target where the target was a special node by the target's change, as the index records it
    // (`record_changes` asks `was_special` as the version commits): a target that becomes special only after the span
    // read through the link as before within it, since a link resolves one level.
    let aliases: Vec<String> =
      union_keys(self.hardlinks.keys(), self.hardlink_history.keys().cloned()).collect();
    for alias in aliases {
      let targets = [self.hardlink_at(&alias, from), self.hardlink_at(&alias, to)];
      if targets.iter().flatten().any(|target| {
        changed.contains(target)
          && self
            .last_change_in(target, from, to)
            .is_some_and(|version| self.special_by(target, version))
      }) {
        changed.insert(alias);
      }
    }
    changed.into_iter().collect()
  }

  /// The model's: the last version in `(from, to]` at which any dimension of `path` changed, read off its histories.
  #[cfg(feature = "test-model")]
  fn last_change_in(&self, path: &str, from: u64, to: u64) -> Option<u64> {
    fn last<T>(history: Option<&Vec<(u64, T)>>, from: u64, to: u64) -> Option<u64> {
      history?
        .iter()
        .map(|(version, _)| *version)
        .filter(|version| *version > from && *version <= to)
        .max()
    }
    let xattrs = self
      .xattr_history
      .iter()
      .filter(|((at, _), _)| at == path)
      .filter_map(|(_, history)| last(Some(history), from, to))
      .max();
    let copies = self.copies.get(path).and_then(|records| {
      records
        .iter()
        .map(|record| record.version)
        .filter(|version| *version > from && *version <= to)
        .max()
    });
    [
      last(self.content_history.get(path), from, to),
      last(self.special_history.get(path), from, to),
      last(self.dir_history.get(path), from, to),
      last(self.mode_history.get(path), from, to),
      last(self.symlink_history.get(path), from, to),
      last(self.hardlink_history.get(path), from, to),
      xattrs,
      copies,
    ]
    .into_iter()
    .flatten()
    .max()
  }

  /// The model's: whether `path` was a special node by `version`, as [`Green::was_special`] answered when `version`
  /// committed: its special history holds an entry at or before it, or, with none, it holds a special node since the
  /// origin.
  #[cfg(feature = "test-model")]
  fn special_by(&self, path: &str, version: u64) -> bool {
    match self.special_history.get(path) {
      Some(history) => history.iter().any(|(at, _)| *at <= version),
      None => self.specials.contains_key(path),
    }
  }

  /// The keys under `dir/` its head's node maps count (files, directories, symbolic links, hard links and IPC nodes, in
  /// that order): what a directory's removal holds against the paths the work removes there ([`Green::held_under`]),
  /// read beside [`Green::head_under`]'s walk where a removal is refused (the git-2000 import's r593, 2026-11-27).
  pub fn counted_under(&self, dir: &str) -> [usize; 5] {
    self.held_under(&format!("{dir}/"))
  }

  /// The version `path` last changed at for the verdict (its own last change, or a copy's above it): what a removal's
  /// "changed after the work's base" reads ([`Green::changed_after`]), logged where a removal is refused.
  pub fn last_changed(&self, path: &str) -> u64 {
    self.changed_last(self.latest_change.get(path), path)
  }

  /// What the green holds at its head under `dir` (A-792): every file, directory, symlink and special node whose
  /// path is `dir` or starts with `dir/` (every path for the root, `""`), each found by one descent of its map, so a
  /// listing of one directory reads that directory's subtree rather than the whole green. [`Green::current_base`]
  /// copies every path of every dimension, which a listing did per page: on the Linux kernel's 97,371 files that was
  /// most of a primary's one busy core at 1,000 and 10,000 clients (goal 86b, 2026-11-20; 144 and 192 verdicts a
  /// second).
  pub fn head_under(&self, dir: &str) -> HeadUnder {
    let prefix = if dir.is_empty() {
      String::new()
    } else {
      format!("{dir}/")
    };
    let at_or_under = |path: &str| dir.is_empty() || path == dir || path.starts_with(&prefix);
    let mut under = HeadUnder::default();
    // `dir` itself is the prefix less its slash: a lookup of its own, then the walk under it.
    let own = |held: bool| held.then(|| dir.to_owned());
    under.files.extend(
      own(!dir.is_empty() && self.content.contains_key(dir))
        .and_then(|path| self.content.get(&path).map(|bytes| (path, bytes.len()))),
    );
    under.files.extend(
      self
        .content
        .prefix(&prefix)
        .filter(|(path, _)| at_or_under(path))
        .map(|(path, bytes)| (path, bytes.len())),
    );
    under
      .dirs
      .extend(own(!dir.is_empty() && self.dirs.contains_key(dir)));
    under.dirs.extend(
      self
        .dirs
        .prefix(&prefix)
        .map(|(path, _)| path)
        .filter(|path| at_or_under(path)),
    );
    under
      .symlinks
      .extend(own(!dir.is_empty() && self.symlinks.contains_key(dir)));
    under.symlinks.extend(
      self
        .symlinks
        .prefix(&prefix)
        .map(|(path, _)| path)
        .filter(|path| at_or_under(path)),
    );
    under
      .specials
      .extend(own(!dir.is_empty() && self.specials.contains_key(dir)));
    under.specials.extend(
      self
        .specials
        .prefix(&prefix)
        .map(|(path, _)| path)
        .filter(|path| at_or_under(path)),
    );
    under
  }

  /// The green's current state as a deriver [`Base`](crate::increment::Base) — every file with its
  /// content length, and the directories, modes, symlinks, hard links and xattrs — so an increment
  /// based on the head can be composed against what the green actually holds. (An *older* version's
  /// base, for a work that lagged behind an intervening submit, is reconstructed by [`Green::base_at`], every
  /// dimension from its own history.)
  pub fn current_base(&self) -> crate::increment::Base {
    crate::increment::Base {
      specials: self
        .specials
        .iter()
        .map(|(path, node)| (path, *node))
        .collect(),
      files: self
        .content
        .iter()
        .map(|(path, bytes)| (path, bytes.len()))
        .collect(),
      dirs: self.dirs.keys().collect(),
      modes: self
        .modes
        .iter()
        .map(|(path, mode)| (path, *mode))
        .collect(),
      symlinks: self
        .symlinks
        .iter()
        .map(|(path, target)| (path, target.clone()))
        .collect(),
      xattrs: self
        .xattrs
        .iter()
        .map(|((path, name), value)| (path, name, value.clone()))
        .collect(),
      hardlinks: self
        .hardlinks
        .iter()
        .map(|(path, target)| (path, target.clone()))
        .collect(),
    }
  }

  /// A FIFO/socket inode's captured metadata, or `None` for any other kind. A hard-link
  /// alias refers to its primary inode; it does not hold an independent metadata copy.
  pub fn special(&self, path: &str) -> Option<SpecialNode> {
    self
      .specials
      .get(path)
      .or_else(|| {
        self
          .hardlinks
          .get(path)
          .and_then(|target| self.specials.get(target))
      })
      .copied()
  }

  /// A file's current content ([`Content`], A-760 (b) 4b), or `None` when it is absent: what every reader outside the
  /// engine takes, so a file held by its content-plane object alone is read through the reader's plane.
  pub fn content(&self, path: &str) -> Option<Content<'_>> {
    self.content.get(path)
  }

  /// A file's current bytes, or `None` when it is absent, for a reader that holds no content plane (the engine's own
  /// reads and its tests): none for a file the green holds by its object's name alone.
  pub fn content_bytes(&self, path: &str) -> Option<&[u8]> {
    self.head_bytes(path)
  }

  /// A file's bytes where its block holds them: an unnamed file's, or a named one's lent it for the verdict that reads
  /// it ([`Green::lend`]). None for an absent file, and for an unlent named one, whose read is noted
  /// (`crate::unlent`): the verdict reading it is refused, never computed over it as if it were empty.
  fn head_bytes(&self, path: &str) -> Option<&[u8]> {
    match self.content.get(path)? {
      Content::Bytes(bytes) => Some(bytes),
      Content::Named(identity) => {
        crate::unlent::note(identity);
        None
      }
    }
  }

  /// [`Green::head_bytes`] at `version`: a file's bytes there, none where it is absent or held unlent by name (noted).
  fn bytes_at(&self, path: &str, version: u64) -> Option<Cow<'_, [u8]>> {
    match self.content_ref_at(path, version)? {
      ContentAt::Bytes(bytes) => Some(bytes),
      ContentAt::Named(identity) => {
        crate::unlent::note(identity);
        None
      }
    }
  }

  /// A file's length and digest at `version` ([`ContentAt::digest`]): its identity entry's, read with no bytes for a
  /// named file.
  fn digest_at(&self, path: &str, version: u64) -> Option<(u64, [u8; 32])> {
    self
      .content_ref_at(path, version)
      .map(|content| content.digest())
  }

  /// The content-plane object a file's current bytes are the whole of (A-760 (b), item 3's first piece): set when a
  /// version made the file of exactly one named run spanning its whole object, kept while the file's block stands
  /// (a version that leaves the file alone, a copy, a hold), gone with any other change. `None` for an absent file or
  /// one made otherwise. A checkpoint names the files it restores so (A-869).
  pub fn name_of(&self, path: &str) -> Option<crate::named::Identity> {
    self.content.name_of(path)
  }

  /// The bytes this green's blocks named for a content-plane object hold (A-760 (b) 4d): zero, since such a block holds
  /// its object by name alone and readers read it through their plane. The non-vacuity counter of the bytes held once.
  pub fn named_bytes_held(&self) -> u64 {
    self.content.blocks().named_bytes_held()
  }

  /// How many live blocks of this green are named for a content-plane object (A-760 (b) 4d): each holds one hold of it
  /// in the owner's content store, taken and given back through [`Green::take_name_holds`].
  pub fn named_blocks(&self) -> usize {
    self.content.blocks().named_blocks()
  }

  /// Lends every block named for `identity` the object's `bytes` for the verdict, replay or reader that reads them
  /// (A-760 (b) 4d): until [`Green::let_named_bytes_go`]. How many blocks took them: none for bytes that are not the
  /// object's (length or digest), or an object no live block is named for. What an owner does with the objects a
  /// refused verdict names ([`ComputeRefused::ContentUnread`], [`Green::unlent_reads`]) before it judges again; a held
  /// verdict's commit reads them too, so they are let go once it is committed.
  pub fn lend(&mut self, identity: crate::named::Identity, bytes: Vec<u8>) -> usize {
    self.content.lend_named(identity, bytes)
  }

  /// Lets go every lent block's bytes ([`Green::lend`]), so named blocks hold none between steps. O(the blocks lent).
  pub fn let_named_bytes_go(&mut self) {
    self.content.let_named_bytes_go();
  }

  /// The holds this green's named blocks took and gave back on their objects since the last call, in order
  /// ([`NameHold`]): one taken for each block made named, one given back as each is freed; none until its owner tracks
  /// them ([`Green::track_name_holds`]). The owner applies them to its content store, so the store holds an object
  /// while a block names it.
  pub fn take_name_holds(&mut self) -> Vec<NameHold> {
    self.content.take_holds()
  }

  /// This green's holds tracked from now on, by the owner whose content store holds its named objects (A-760 (b) 4d): a
  /// hold taken for each live named block, the first time; then as [`Green::take_name_holds`]. An untracked one (a
  /// replica, a scratch engine, a replay not yet installed) records none. The owner gives them back before it drops
  /// the green ([`Green::give_back_name_holds`]); one dropped with a hold live is counted ([`dropped_with_name_holds`]).
  pub fn track_name_holds(&mut self) -> Vec<NameHold> {
    self.content.blocks_mut().track()
  }

  /// Every hold this green's named blocks still take given back, with those owed, its tracking ended (A-760 (b) 4d):
  /// what its owner applies to its content store before it lets the green go. None for an untracked green.
  pub fn give_back_name_holds(&mut self) -> Vec<NameHold> {
    self.content.blocks_mut().give_back()
  }

  /// Every object a verdict on `inc` at this head reads that no block holds the bytes of now (A-760 (b) 4d): what its
  /// owner lends ([`Green::lend`]) once a judge was refused [`ComputeRefused::ContentUnread`], so the next judge reads
  /// them all. Empty where nothing is unlent, or the work is refused before any byte is read. Changes nothing a reader
  /// sees.
  pub fn unlent_reads(&mut self, inc: &Increment) -> BTreeSet<crate::named::Identity> {
    let judged_again = self.judged_again;
    let fast_path = self.fast_path_hits.get();
    let ((), unlent) = crate::unlent::scope(|| {
      if let Ok(computed) = self.compute_read(inc)
        && let Reached::Verdict { units, .. } = computed.reached
        && inc.base >= self.deltas_from
      {
        let units = self.at_head(inc, (computed.at, computed.floor), units);
        if let Ok(effects) = position::verdict(units) {
          self.commit_reads(&effects, inc.post());
        }
      }
    });
    self.judged_again = judged_again;
    self.fast_path_hits.set(fast_path);
    unlent
  }

  /// Every file the green currently holds, with its bytes — so a new work volume can be seeded with
  /// the base content it inherits and edits splice against it. Each path is assembled by the walk (a persistent map's
  /// keys are its edges, [`crate::dims`]), so it is owned.
  pub fn files(&self) -> impl Iterator<Item = (String, Content<'_>)> {
    self.content.iter()
  }

  /// [`Green::files`]' bytes, for a reader that holds no content plane ([`Green::content_bytes`]): the files the green
  /// holds bytes of, none held by name alone.
  pub fn files_bytes(&self) -> impl Iterator<Item = (String, &[u8])> {
    self
      .content
      .iter()
      .filter_map(|(path, content)| Some((path, content.bytes().ok()?)))
  }

  /// Every symbolic link the green currently holds, with its target. With [`Green::files`], [`Green::hardlinks`] and
  /// [`Green::specials`] it is every name the green holds that is not a directory: what a whole reading of the head
  /// takes (A-664 part 3: a git repository's green read as git's files where no earlier map is kept).
  pub fn symlinks(&self) -> impl Iterator<Item = (String, &str)> {
    self
      .symlinks
      .iter()
      .map(|(path, target)| (path, target.as_str()))
  }

  /// Every hard link the green currently holds, with the path of the name it aliases ([`Green::symlinks`]).
  pub fn hardlinks(&self) -> impl Iterator<Item = (String, &str)> {
    self
      .hardlinks
      .iter()
      .map(|(path, target)| (path, target.as_str()))
  }

  /// Every special node the green currently holds under its primary name, with its metadata ([`Green::symlinks`]).
  pub fn specials(&self) -> impl Iterator<Item = (String, SpecialNode)> {
    self.specials.iter().map(|(path, node)| (path, *node))
  }

  /// Whether a directory exists at the path.
  pub fn is_dir(&self, path: &str) -> bool {
    self.dirs.contains_key(path)
  }

  /// The files and directories beneath `path` at the head, each with whether it is a directory, deepest first, `path`
  /// itself not among them (A-655 part 2b): what a Subversion deletion names, since a node-exclusive removal of a
  /// directory needs the same increment to empty it (`merge_rmdir`), and a tree a copy grafted is listed as the head
  /// holds it. It walks the keys beneath `path` alone; the root's tree is every key.
  pub fn beneath(&self, path: &str) -> Vec<(String, bool)> {
    let prefix = if path.is_empty() {
      String::new()
    } else {
      format!("{path}/")
    };
    let mut found: Vec<(String, bool)> = self
      .content
      .prefix(&prefix)
      .map(|(file, _)| (file, false))
      .chain(
        self
          .dirs
          .prefix(&prefix)
          .map(|(directory, _)| (directory, true)),
      )
      .filter(|(found, _)| !found.is_empty())
      .collect();
    found.sort_by(|left, right| right.0.cmp(&left.0));
    found
  }

  /// A walk of the nodes [`Green::beneath`] lists beneath `path`, a node a [`Green::beneath_next`] and in no order of
  /// its own (its files, then its directories), borrowing nothing between them: what a walk taken over steps keeps
  /// (A-920: a deleted directory's 9,000 nodes listed and sorted in one unit of a build, 2.2 ms debug). The green must
  /// not change between its nodes.
  pub fn beneath_cursor(&self, path: &str) -> BeneathCursor {
    let prefix = if path.is_empty() {
      String::new()
    } else {
      format!("{path}/")
    };
    BeneathCursor {
      files: self.content.prefix_cursor(&prefix),
      dirs: self.dirs.prefix_cursor(&prefix),
      in_dirs: false,
    }
  }

  /// `cursor`'s next node beneath its path, with whether it is a directory: none once its walk has ended.
  pub fn beneath_next(&self, cursor: &mut BeneathCursor) -> Option<(String, bool)> {
    loop {
      let found = if cursor.in_dirs {
        self
          .dirs
          .cursor_next(&mut cursor.dirs)
          .map(|(directory, _)| (directory, true))?
      } else {
        match self.content.cursor_next(&mut cursor.files) {
          Some((file, _)) => (file, false),
          None => {
            cursor.in_dirs = true;
            continue;
          }
        }
      };
      if !found.0.is_empty() {
        return Some(found);
      }
    }
  }

  /// IPC aliases share the primary inode's metadata; no independent value is stored at an alias.
  fn metadata_path<'a>(&'a self, path: &'a str) -> &'a str {
    self
      .hardlinks
      .get(path)
      .filter(|target| self.specials.contains_key(*target))
      .map_or(path, String::as_str)
  }

  /// A path's current mode, or `None` when none has been set.
  pub fn mode(&self, path: &str) -> Option<u32> {
    self.modes.get(self.metadata_path(path)).copied()
  }

  /// A symbolic link's target at the path, or `None` when it is not a symlink.
  pub fn symlink(&self, path: &str) -> Option<&str> {
    self.symlinks.get(path).map(String::as_str)
  }

  /// A hard link's target file at the path, or `None` when it is not a hard link.
  pub fn hardlink(&self, path: &str) -> Option<&str> {
    self.hardlinks.get(path).map(String::as_str)
  }

  /// The hard links naming the file at `path`, each a name read through it: what a change to the file changes with it.
  /// The change index names such a change at the file alone (a special node's links are named with it,
  /// `record_changes`), so a reader that keeps what each name reads, a version's map of paths to git's files (A-664
  /// part 3), takes the links from here. One lookup.
  pub fn links_naming<'a>(&'a self, path: &str) -> impl Iterator<Item = &'a str> + use<'a> {
    self
      .links_to
      .get(path)
      .into_iter()
      .flatten()
      .map(String::as_str)
  }

  /// Whether a copy whose tree holds `path` (its destination is `path` or an ancestor) was made after `version`
  /// (A-586): the change index names a copy at its destination alone, which stands for the tree it brought, so a reader
  /// of the index (a version's map of paths, A-664 part 3) takes that tree from the head. One lookup a level of the
  /// path's depth, none on a green that never copied.
  pub fn copied_after(&self, path: &str, version: u64) -> bool {
    self.replaced_after(path, version)
  }

  /// An xattr value at `(path, name)`, or `None` when unset.
  pub fn xattr(&self, path: &str, name: &str) -> Option<&[u8]> {
    self
      .xattrs
      .get(self.metadata_path(path), name)
      .map(Vec::as_slice)
  }

  /// The paths any dimension of which changed strictly after `version`, sorted, each once (§4.16 `changed_since`): the
  /// same paths as [`Green::changed_between`]`(version, head)`, read from the change index in the changes since
  /// `version`.
  pub fn changed_since(&self, version: u64) -> Vec<String> {
    let mut changed: Vec<String> = self
      .changes_after(version, None)
      .filter(|change| change.last)
      .map(|change| change.path.to_owned())
      .collect();
    changed.sort();
    changed
  }

  /// The change index from just past `version`, or from `cursor` (a version and how many of its paths a walk has
  /// passed), in version order and each version's paths in path order (§4.16 `changed_since`, paged; A-264). Every
  /// path changed after `version` is an entry with `last` set exactly once, at the last version it changed at: a walk
  /// answers those, and they are [`Green::changed_between`]`(version, head)`. A version's paths never change once it
  /// commits and an entry keeps its place when a fold drops others, so a cursor stays valid while the green moves on and
  /// folds; a path changed again after the walk passed it is answered again, at its new version. Reading costs the
  /// entries passed, never the green's tree.
  pub fn changes_after(
    &self,
    version: u64,
    cursor: Option<(u64, usize)>,
  ) -> impl Iterator<Item = ChangeAt<'_>> + '_ {
    let (start, skip) = match cursor {
      Some((at, passed)) if at > version => (at, passed),
      _ => (version.saturating_add(1), 0),
    };
    // At or below the head (A-752 part 3c U0): a version a commit records before it publishes is above it.
    let head = self.head();
    let below = move |(at, _): &(&u64, &Vec<ChangeEntry>)| **at <= head;
    self
      .changes
      .range(start..)
      .take_while(below)
      .flat_map(move |(at, entries)| {
        let from = if *at == start {
          entries.partition_point(|entry| usize::try_from(entry.index).unwrap_or(usize::MAX) < skip)
        } else {
          0
        };
        entries
          .get(from..)
          .unwrap_or_default()
          .iter()
          .map(move |entry| ChangeAt {
            version: *at,
            index: usize::try_from(entry.index).unwrap_or(usize::MAX),
            path: &entry.path,
            last: entry.last,
          })
      })
  }

  /// The changed paths commits put in a tree set of their own ([`Green::commit_tree_paths`]'s field, A-920 3m).
  pub fn commit_tree_paths(&self) -> u64 {
    self.commit_tree_paths
  }

  /// The byte buffers commits let go for files named for their run's object ([`Green::named_buffers_freed`]'s field,
  /// A-920 3n).
  pub fn named_buffers_freed(&self) -> u64 {
    self.named_buffers_freed
  }

  /// The changed paths' Strings commits made ([`Green::commit_paths_made`]'s field, A-920 3m).
  pub fn commit_paths_made(&self) -> u64 {
    self.commit_paths_made
  }

  /// The children directory removals counted, and the units that counted them ([`Green::rmdir_children`]'s field,
  /// A-920).
  pub fn rmdir_children(&self) -> (u64, u64) {
    self.rmdir_children.get()
  }

  /// One unit of a directory removal's children counted, `counted` of them ([`Green::rmdir_children`]).
  fn rmdir_children_noted(&self, counted: u64) {
    if counted > 0 {
      let (children, units) = self.rmdir_children.get();
      self
        .rmdir_children
        .set((children.saturating_add(counted), units.saturating_add(1)));
    }
  }

  /// The entries resolutions' ends took and the units that took them ([`Green::resolution_ends`]'s field, A-920).
  pub fn resolution_ends(&self) -> (u64, u64) {
    self.resolution_ends.get()
  }

  /// One unit of a resolution's end that took `taken` entries ([`Green::resolution_ends`]).
  fn resolution_end_noted(&self, taken: u64) {
    let (entries, units) = self.resolution_ends.get();
    self
      .resolution_ends
      .set((entries.saturating_add(taken), units.saturating_add(1)));
  }

  /// The effects commits walked for their node moves ([`Green::node_moves_walked`]'s field, A-920).
  pub fn node_moves_walked(&self) -> u64 {
    self.node_moves_walked
  }

  /// The units of commits' node moves that walked an effect ([`Green::node_moves_units`]'s field, A-920).
  pub fn node_moves_units(&self) -> u64 {
    self.node_moves_units
  }

  /// The plans of a replay's reads applies began ([`Green::replay_plans`]'s field, A-920).
  pub fn replay_plans(&self) -> u64 {
    self.replay_plans
  }

  /// The effect lists a verdict's units allocated of their own ([`Green::unit_effect_lists`]'s field, A-920 3l).
  pub fn unit_effect_lists(&self) -> u64 {
    self.unit_effect_lists.get()
  }

  /// Counts what `units` allocated of their own as they were judged.
  fn note_unit_lists(&self, units: &position::Units) {
    self.unit_effect_lists.set(
      self
        .unit_effect_lists
        .get()
        .saturating_add(units.effect_lists()),
    );
  }

  /// The number of paths merged through the content fast path (the non-vacuity counter).
  pub fn fast_path_hits(&self) -> u64 {
    self.fast_path_hits.get()
  }

  /// The mapped files this green made once their verdict accepted, at a commit or a rebase's restatement: what a
  /// verdict defers, counted, so a test shows a conflict made none and an accept made each of its files once.
  pub fn mapped_files_made(&self) -> u64 {
    self.mapped_files_made.get()
  }

  /// The files held verdicts made a slice a step before their commits ([`Green::make_step`], A-760).
  pub fn files_made_in_steps(&self) -> u64 {
    self.files_made_in_steps.get()
  }

  /// The deltas the verdict's position mapping has consulted ([`Green::fast_path_hits`]'s companion): one per delta
  /// that changed a path an increment touches since its base.
  pub fn deltas_visited(&self) -> u64 {
    self.deltas_visited.get()
  }

  /// The nodes walks of the green's maps visited: what a copy leaves unmoved (A-586's non-vacuity count, as a branch
  /// leaves [`Lineage::walked`]). The maps' arenas are the green's own unless a lineage lends them, which counts its own.
  pub fn walked(&self) -> u64 {
    [
      self.content.visited(),
      self.specials.visited(),
      self.dirs.visited(),
      self.modes.visited(),
      self.symlinks.visited(),
      self.hardlinks.visited(),
      self.xattrs.visited(),
      self.links_to.visited(),
    ]
    .into_iter()
    .fold(0u64, u64::saturating_add)
  }

  /// Copies that brought a tree (A-586): the count a copy's tests assert moved, so a copy that grafted nothing cannot pass
  /// as one that did.
  pub fn copies_grafted(&self) -> u64 {
    self.copies_grafted
  }

  /// Copies a map refused at commit after their verdict judged them possible (A-586): zero in every correct use.
  pub fn copies_refused(&self) -> u64 {
    self.copies_refused
  }

  /// The green's state at an older `version` as a deriver [`Base`](crate::increment::Base), for a
  /// work whose base lagged behind an intervening submit, or a listing of the green at that version. Every
  /// dimension comes from its own `(version, value)` history, the last entry at or before `version`: files from the
  /// content history (renames and deletes included), directories from their presence history, modes, symlinks, hard
  /// links, xattrs and special nodes from their value histories. (Until 2026-11-09 this said symlinks, hard links and
  /// xattrs were reconstructed empty; they have been read from their histories since those were kept.)
  pub fn base_at(&self, version: u64) -> crate::increment::Base {
    if version >= self.head() {
      return self.current_base();
    }
    // Each dimension is reconstructed from its own `(version, value)` history: the last entry at or
    // before `version` is that dimension's state then. Files come from the content history (a path
    // absent or removed by then yields no entry); directories from a presence history; modes,
    // symlinks, hard links and xattrs from a value history (a removal is a `None` entry). A key with
    // no history has held its current value since version 0, so each dimension's keys are its current
    // keys and its history's together (the one history rule, A-534).
    let files = union_keys(self.content.keys(), self.content_history.keys())
      .filter_map(|path| {
        let len = self.content_len_at(&path, version)?;
        Some((path, len as u64))
      })
      .collect();
    let dirs = union_keys(self.dirs.keys(), self.dir_history.keys().cloned())
      .filter(|path| self.dir_at(path, version))
      .collect();
    let modes = union_keys(self.modes.keys(), self.mode_history.keys().cloned())
      .filter_map(|path| self.mode_at(&path, version).map(|mode| (path, mode)))
      .collect();
    let symlinks = union_keys(self.symlinks.keys(), self.symlink_history.keys().cloned())
      .filter_map(|path| self.symlink_at(&path, version).map(|target| (path, target)))
      .collect();
    let hardlinks = union_keys(self.hardlinks.keys(), self.hardlink_history.keys().cloned())
      .filter_map(|path| {
        self
          .hardlink_at(&path, version)
          .map(|target| (path, target))
      })
      .collect();
    let xattrs = union_keys(
      self.xattrs.iter().map(|(key, _)| key),
      self.xattr_history.keys().cloned(),
    )
    .filter_map(|(path, name)| {
      self
        .xattr_at(&path, &name, version)
        .map(|value| (path, name, value))
    })
    .collect();
    crate::increment::Base {
      specials: union_keys(self.specials.keys(), self.special_history.keys().cloned())
        .filter_map(|path| self.special_at(&path, version).map(|node| (path, node)))
        .collect(),
      files,
      dirs,
      modes,
      symlinks,
      xattrs,
      hardlinks,
    }
  }

  /// The base of `version` that composing `journal` reads (§4.16 "Composition at seal"): every
  /// dimension's entry at each path the journal names
  /// ([`VolumeOp::names`](crate::increment::VolumeOp::names)), and the hard links aimed at those
  /// paths, as [`Green::base_at`] would give them. The deriver reads a base only at the paths its
  /// journal names, so [`compose_volume`](crate::increment::compose_volume) over this base equals it
  /// over the whole one (the oracle in `crates/merge/tests/base_for.rs`), and a submit's cost follows
  /// what it changed rather than what the green holds: the whole base, every path's name cloned, was
  /// built on every submit before (2026-11-04).
  pub fn base_for(
    &self,
    version: u64,
    journal: &[crate::increment::VolumeOp],
  ) -> crate::increment::Base {
    let named: BTreeSet<&str> = journal.iter().flat_map(|op| op.names()).flatten().collect();
    let mut base = crate::increment::Base::of_files(Vec::new());
    for path in &named {
      self.base_entries(version, path, &mut base);
    }
    base.hardlinks = self.base_links(version, |path| named.contains(path));
    // Each copy the journal declares, in its order, brings its source's tree at the copy's version to its destination,
    // in place of what the destination's tree held there (A-626 part 4, `copy_restate`).
    for op in journal {
      if let crate::increment::VolumeOp::Copy {
        from, to, version, ..
      } = op
      {
        self.base_copied((from, to, *version), &mut base);
      }
    }
    base
  }

  /// One named path's entries of [`Green::base_for`]'s base at `version`, added to `base`: a unit of a build made over
  /// turns (A-752, `crate::push::Building`). The head's entries where `version` is the head, else the history's; the
  /// same entries either way, so a head that moves between two units changes none.
  pub fn base_entries(&self, version: u64, path: &str, base: &mut crate::increment::Base) {
    if version >= self.head() {
      self.head_entries(path, base);
    } else {
      self.entries_at(path, version, base);
    }
  }

  /// [`Green::base_for`]'s hard links at `version`: each link `named` names, or one aimed at a path it names (an unlink
  /// of a primary path is refused while aliases survive). One unit, O(the green's hard links): hard links are few (a
  /// git or Mercurial green holds none), and no index by target exists yet.
  pub fn base_links(&self, version: u64, named: impl Fn(&str) -> bool) -> Vec<(String, String)> {
    self
      .links_at(version)
      .into_iter()
      .filter(|(link, target)| named(link) || named(target))
      .collect()
  }

  /// [`Green::base_for`]'s copy `(from, to, version)`: its source's tree at the copy's version brought to its
  /// destination in `base` (A-626 part 4). One unit, O(the copied tree): a push's walk makes no copy.
  pub fn base_copied(&self, copy: (&str, &str, u64), base: &mut crate::increment::Base) {
    self.copied_base(copy, base);
  }

  /// Every hard link at `version` and its target: the head's, or each link's value then by the module's one history
  /// rule (A-534). Hard links are few, and no index by target exists yet.
  fn links_at(&self, version: u64) -> Vec<(String, String)> {
    if version >= self.head() {
      return self
        .hardlinks
        .iter()
        .map(|(link, target)| (link, target.clone()))
        .collect();
    }
    union_keys(self.hardlinks.keys(), self.hardlink_history.keys().cloned())
      .filter_map(|link| {
        self
          .hardlink_at(&link, version)
          .map(|target| (link, target))
      })
      .collect()
  }

  /// The entries one path contributes to a restricted base at `version` ([`Green::base_for`]): every dimension's entry
  /// at `path`, and the hard links whose link or target it is. What a work's shard fetches with a path it touches, so
  /// that [`Base::for_names`](crate::increment::Base::for_names) assembles its increment's base without the green
  /// (A-247).
  pub fn path_base(&self, version: u64, path: &str) -> crate::increment::Base {
    let mut base = crate::increment::Base::of_files(Vec::new());
    if version >= self.head() {
      self.head_entries(path, &mut base);
    } else {
      self.entries_at(path, version, &mut base);
    }
    base.hardlinks = self
      .links_at(version)
      .into_iter()
      .filter(|(link, target)| link == path || target == path)
      .collect();
    base
  }

  /// Every dimension's entry at `path` at the head but hard links, added to `base` ([`Green::base_for`]).
  fn head_entries(&self, path: &str, base: &mut crate::increment::Base) {
    if let Some(bytes) = self.content.get(path) {
      base.files.push((path.to_owned(), bytes.len()));
    }
    if let Some(node) = self.specials.get(path) {
      base.specials.push((path.to_owned(), *node));
    }
    if self.dirs.contains_key(path) {
      base.dirs.push(path.to_owned());
    }
    if let Some(mode) = self.modes.get(path) {
      base.modes.push((path.to_owned(), *mode));
    }
    if let Some(target) = self.symlinks.get(path) {
      base.symlinks.push((path.to_owned(), target.clone()));
    }
    for (name, value) in self.xattrs.of(path) {
      base.xattrs.push((path.to_owned(), name, value.clone()));
    }
  }

  /// Every dimension's entry at `path` at the earlier `version` but hard links, from the histories by the module's one
  /// history rule (A-534), added to `base` ([`Green::base_for`]).
  fn entries_at(&self, path: &str, version: u64, base: &mut crate::increment::Base) {
    if let Some(len) = self.content_len_at(path, version) {
      base.files.push((path.to_owned(), len as u64));
    }
    if let Some(node) = self.special_at(path, version) {
      base.specials.push((path.to_owned(), node));
    }
    if self.dir_at(path, version) {
      base.dirs.push(path.to_owned());
    }
    if let Some(mode) = self.mode_at(path, version) {
      base.modes.push((path.to_owned(), mode));
    }
    if let Some(target) = self.symlink_at(path, version) {
      base.symlinks.push((path.to_owned(), target));
    }
    let from = (path.to_owned(), String::new());
    let recorded = self
      .xattr_history
      .range(from..)
      .take_while(|((attr_path, _), _)| attr_path == path)
      .map(|((_, name), _)| name.clone());
    let names: Vec<String> =
      union_keys(self.xattrs.of(path).map(|(name, _)| name), recorded).collect();
    for name in names {
      if let Some(value) = self.xattr_at(path, &name, version) {
        base.xattrs.push((path.to_owned(), name, value));
      }
    }
  }

  /// A file's bytes at `version`, reconstructed from its history — the value in effect at `version`, or `None` when
  /// the file was absent then. What a version-pinned attachment reads (§4.16 "Attachments and versions": a reader's
  /// view moves only by `advance`).
  pub fn content_at(&self, path: &str, version: u64) -> Option<ContentAt<'static>> {
    self
      .content_at_bytes(path, version)
      .map(|bytes| ContentAt::Bytes(Cow::Owned(bytes)))
  }

  /// [`Green::content_at`]'s bytes, for a reader that holds no content plane ([`Green::content_bytes`]).
  pub fn content_at_bytes(&self, path: &str, version: u64) -> Option<Vec<u8>> {
    self
      .content_ref_at_bytes(path, version)
      .map(Cow::into_owned)
  }

  /// Every file at `version` with its bytes in path order: the head's files, or each path's value at an earlier
  /// version. What a work based at `version` lists (its untouched files are the green's there). Borrowed where a
  /// file is unchanged since `version`, copied out of the history where it changed after ([`Green::content_ref_at`]).
  /// The paths are owned, as [`Green::files`]'s are.
  pub fn files_at(&self, version: u64) -> Vec<(String, ContentAt<'_>)> {
    self
      .files_at_bytes(version)
      .into_iter()
      .map(|(path, bytes)| (path, ContentAt::Bytes(bytes)))
      .collect()
  }

  /// [`Green::files_at`]'s bytes, for a reader that holds no content plane ([`Green::content_bytes`]).
  pub fn files_at_bytes(&self, version: u64) -> Vec<(String, Cow<'_, [u8]>)> {
    if version >= self.head() {
      return self
        .files_bytes()
        .map(|(path, bytes)| (path, Cow::Borrowed(bytes)))
        .collect();
    }
    union_keys(self.content.keys(), self.content_history.keys())
      .filter_map(|path| {
        let bytes = self.content_ref_at_bytes(&path, version)?;
        Some((path, bytes))
      })
      .collect()
  }

  /// A file's bytes at `version` ([`Green::content_at`] without the copy where it can): borrowed from the head when
  /// the file is unchanged since `version` (its value then is the current one), copied out of the history's chunks
  /// when it changed after (W2: the history holds what each version changed, not a whole copy of the file to lend).
  /// A file with no history has held its current bytes since version 0 (the one history rule, A-534).
  pub fn content_ref_at(&self, path: &str, version: u64) -> Option<ContentAt<'_>> {
    match self.content_read(path, version) {
      ContentRead::Head => self.content.get(path).map(ContentAt::from),
      ContentRead::Value(value) => match value.materialize(&self.chunks, self.content.blocks()) {
        Some(bytes) => Some(ContentAt::Bytes(Cow::Owned(bytes))),
        None => self.value_name(value).map(ContentAt::Named),
      },
      ContentRead::Absent => None,
    }
  }

  /// The object a history value is the whole of when it reads a block held by that object's name alone (A-760 (b)
  /// 4d): a superseded named file's.
  fn value_name(&self, value: &crate::history::Value) -> Option<crate::named::Identity> {
    self.content.blocks().name(value.whole_block(&self.chunks)?)
  }

  /// [`Green::content_ref_at`]'s bytes, for a reader that holds no content plane ([`Green::content_bytes`]): none for a
  /// file held by its object's name alone.
  pub fn content_ref_at_bytes(&self, path: &str, version: u64) -> Option<Cow<'_, [u8]>> {
    self.content_ref_at(path, version)?.into_bytes().ok()
  }

  /// Where `path`'s bytes at `version` are read from, by the module's one history rule and its copies (A-534, A-586):
  /// the head's while the file holds its current value (no history; its history's last entry; or the copy's value from
  /// the copy's version on), else the history's value in effect, else nowhere.
  fn content_read(&self, path: &str, version: u64) -> ContentRead<'_> {
    let history = self.content_history.get(path);
    let head = self.head();
    let covered = self.covered_since(path, last_entry(history, head), head);
    if covered.is_some_and(|since| version >= since) {
      return ContentRead::Head;
    }
    let Some(history) = history else {
      return if covered.is_some() {
        ContentRead::Absent
      } else {
        ContentRead::Head
      };
    };
    let Some(index) = history
      .iter()
      .rposition(|(recorded, _)| *recorded <= version)
    else {
      return ContentRead::Absent;
    };
    // The head's value is the latest at or below the head, never an entry above it (A-752 part 3c U0).
    let latest = covered.is_none() && index.saturating_add(1) == entries_to(history, head).len();
    match history.get(index) {
      Some((_, Some(_))) if latest => ContentRead::Head,
      Some((_, Some(value))) => ContentRead::Value(value),
      _ => ContentRead::Absent,
    }
  }

  /// A page of a file at `version`: its bytes in `[offset, offset + want)` (clamped to its length) and its length, or
  /// `None` when it was absent then. Sliced from the head when the file is unchanged since `version`, and copied out of
  /// only the history's pieces that hold the page when it changed after: a paged read never copies the whole file.
  ///
  /// A page of a file held by its object's name alone answers that name, the reader reading the
  /// same range of the object through its plane ([`ContentAt::Named`]).
  pub fn content_page_at(
    &self,
    path: &str,
    version: u64,
    (offset, want): (u64, u64),
  ) -> Option<(ContentAt<'static>, u64)> {
    let range_of = |total: usize| {
      let start = usize::try_from(offset).unwrap_or(usize::MAX).min(total);
      let end = usize::try_from(offset.saturating_add(want))
        .unwrap_or(usize::MAX)
        .min(total);
      (start, end)
    };
    let value = match self.content_read(path, version) {
      ContentRead::Head => {
        let content = self.content.get(path)?;
        let total = content.len();
        return Some(match content {
          Content::Bytes(bytes) => {
            let (start, end) = range_of(bytes.len());
            (
              ContentAt::Bytes(Cow::Owned(
                bytes.get(start..end).unwrap_or_default().to_vec(),
              )),
              total,
            )
          }
          Content::Named(identity) => (ContentAt::Named(identity), total),
        });
      }
      ContentRead::Value(value) => value,
      ContentRead::Absent => return None,
    };
    let total = value.len();
    let (start, end) = range_of(total);
    let total = u64::try_from(total).unwrap_or(u64::MAX);
    match value.read((&self.chunks, self.content.blocks()), start, end) {
      Some(page) => Some((ContentAt::Bytes(Cow::Owned(page)), total)),
      None => Some((ContentAt::Named(self.value_name(value)?), total)),
    }
  }

  /// [`Green::content_page_at`]'s bytes, for a reader that holds no content plane ([`Green::content_bytes`]): none for
  /// a file held by its object's name alone.
  pub fn content_page_at_bytes(
    &self,
    path: &str,
    version: u64,
    range: (u64, u64),
  ) -> Option<(Vec<u8>, u64)> {
    let (page, total) = self.content_page_at(path, version, range)?;
    Some((page.into_bytes().ok()?.into_owned(), total))
  }

  /// Every file at `version` with its length, in path order: [`Green::files_at`] without the bytes.
  pub fn file_lens_at(&self, version: u64) -> Vec<(String, usize)> {
    if version >= self.head() {
      return self
        .content
        .iter()
        .map(|(path, content)| (path, usize::try_from(content.len()).unwrap_or(usize::MAX)))
        .collect();
    }
    union_keys(self.content.keys(), self.content_history.keys())
      .filter_map(|path| {
        let len = self.content_len_at(&path, version)?;
        Some((path, len))
      })
      .collect()
  }

  /// A file's length at `version`, or `None` when it was absent then: read off the history, never copied, or the
  /// head's when the file has no history (the one history rule, A-534).
  pub fn content_len_at(&self, path: &str, version: u64) -> Option<usize> {
    match self.content_read(path, version) {
      ContentRead::Head => self
        .content
        .len_of(path)
        .map(|len| usize::try_from(len).unwrap_or(usize::MAX)),
      ContentRead::Value(value) => Some(value.len()),
      ContentRead::Absent => None,
    }
  }

  /// Every file whose value in effect at `at` was set after the origin, with that version and its bytes: the
  /// checkpoint's files ([`Green::checkpoint`]).
  fn changed_content_at(
    &self,
    at: u64,
  ) -> (
    Vec<crate::checkpoint::Changed<String, Vec<u8>>>,
    Vec<crate::checkpoint::NamedFile>,
  ) {
    let mut carried = Vec::new();
    let mut named = Vec::new();
    for (path, entries) in self.content_history.iter() {
      let Some((version, value)) = entries.iter().rev().find(|(v, _)| *v <= at) else {
        continue;
      };
      if *version == 0 {
        continue;
      }
      // A value that is a block named for its object whole is named, not carried (A-869): the checkpoint costs the
      // name, and a restore reads the bytes from the plane.
      let name = value.as_ref().and_then(|value| {
        let name = self
          .content
          .blocks()
          .name(value.whole_block(&self.chunks)?)?;
        (u64::try_from(value.len()).ok() == Some(name.len)).then_some(name)
      });
      match name {
        Some(identity) => named.push(crate::checkpoint::NamedFile {
          key: path.clone(),
          at: *version,
          identity,
        }),
        // A value no block named for an object stands for holds its bytes: only a block held by a name alone holds none,
        // and that value was named above.
        None => carried.push(crate::checkpoint::Changed {
          key: path.clone(),
          at: *version,
          value: value.as_ref().map(|value| {
            value
              .materialize(&self.chunks, self.content.blocks())
              .unwrap_or_default()
          }),
        }),
      }
    }
    (carried, named)
  }

  /// Records `value` as `path`'s content at `version`, the running totals with it: the new latest value replaces the
  /// previous one among the current values, and its list joins the history's.
  fn push_content(&mut self, path: String, version: u64, value: Option<crate::history::Value>) {
    let previous = self
      .content_history
      .get(&path)
      .and_then(|history| history.last())
      .and_then(|(_, value)| value.as_ref())
      .map_or(0, current_bytes);
    self.history_current = self.history_current.saturating_sub(previous);
    if let Some(value) = &value {
      self.history_lists = self.history_lists.saturating_add(value.list_bytes());
      self.history_current = self.history_current.saturating_add(current_bytes(value));
    }
    // Its map's copied nodes hold their values' chunks (A-752 part 3c U8, a stage's fork).
    let mut holders = crate::history::HistoryHolders {
      chunks: &mut self.chunks,
      blocks: self.content.blocks_mut(),
    };
    match self.content_history.get_mut_held(&path, &mut holders) {
      Some(history) => history.push((version, value)),
      None => {
        self
          .content_history
          .insert_held(path, vec![(version, value)], &mut holders);
      }
    }
  }

  /// Before `path`'s first recorded content change since it held bytes it did not record (a change at `version`),
  /// records them whole where they date from (`seed`): version 0 by the module's one history rule (A-534), or the
  /// version of the copy that gave them (A-586), so the change's value shares its runs as every later one does. A path
  /// whose history holds them, or with no bytes, records nothing, and neither does a change in its copy's own version.
  fn seed_content(&mut self, path: &str, version: u64) {
    let own_last = last_entry(self.content_history.get(path), version);
    let Some(since) = self
      .seed_since(path, own_last, version)
      .filter(|since| *since != version)
    else {
      return;
    };
    if !self.content.contains_key(path) {
      return;
    }
    // The file's block, named (A-728): the bytes it held are its block, which the coming change lets the map go of and
    // this value keeps.
    let value = self.named_value(path);
    self.push_content(path.to_owned(), since, Some(value));
  }

  /// `path`'s current file as a history value: its block named, one more holder of it, no byte copied (A-728,
  /// `crate::history::Value::named`), counted. None for no file: an empty value.
  fn named_value(&mut self, path: &str) -> crate::history::Value {
    let Some(block) = self.content.hold_block_of(path) else {
      return crate::history::Value::default();
    };
    let len = self
      .content
      .blocks()
      .len(block)
      .map_or(0, |len| usize::try_from(len).unwrap_or(usize::MAX));
    let value =
      crate::history::Value::named(&mut self.chunks, self.content.blocks_mut(), block, len);
    if value.len() > 0 {
      let (values, bytes) = self.history_named;
      self.history_named = (
        values.saturating_add(1),
        bytes.saturating_add(u64::try_from(len).unwrap_or(u64::MAX)),
      );
    }
    value
  }

  /// The content history values that named a file's block instead of copying it, and their bytes (A-728's
  /// non-vacuity counters).
  pub fn history_blocks_named(&self) -> (u64, u64) {
    self.history_named
  }

  /// The bytes the content history owns, copied out of files (A-728: what a value stored whole no longer copies).
  pub fn history_owned_bytes(&self) -> usize {
    self.chunks.owned_bytes()
  }

  /// The value that `ops` made of `path`'s latest content, the file now holding its new bytes: the new block named
  /// whole, with the path's history re-anchored on it (`crate::history::reanchor`, A-793), so the earlier block is let
  /// go and the history keeps only what the change overwrote or removed. The file's block named whole (A-728) with
  /// nothing re-anchored for a path with no latest value, or one the ops keep nothing of.
  fn content_value(&mut self, path: &str, ops: &[Op]) -> crate::history::Value {
    // A staged commit holds a layered re-anchor's repoint of the path's shared anchor chunk to its publish, so the
    // published values naming it read as before until then (A-752 part 3c Unit A, ruling L2).
    let Green {
      content_history,
      chunks,
      content,
      stage_marks,
      ..
    } = self;
    // Every commit is a stage (A-752 part 3c Unit A): outside one, the file's value is named whole, nothing re-anchored.
    let Some(marks) = stage_marks.as_mut() else {
      return self.named_value(path);
    };
    let repoints = &mut marks.repoints;
    let block = content.block_of(path);
    let mut holders = crate::history::HistoryHolders {
      chunks,
      blocks: content.blocks_mut(),
    };
    let history = content_history.get_mut_held(path, &mut holders);
    let anchored = block
      .zip(history)
      .filter(|(_, history)| history.last().is_some_and(|(_, latest)| latest.is_some()))
      .and_then(|(block, history)| {
        if let Some((_, Some(latest))) = history.last_mut()
          && let Some(overlaid) = crate::history::overlay_latest(
            latest,
            holders.chunks,
            holders.blocks,
            (block, ops),
            repoints,
          )
        {
          return Some(overlaid);
        }
        let values = history
          .iter_mut()
          .filter_map(|(_, value)| value.as_mut())
          .collect();
        crate::history::reanchor(
          values,
          holders.chunks,
          holders.blocks,
          (block, ops),
          repoints,
        )
      });
    let Some(anchored) = anchored else {
      return self.named_value(path);
    };
    self.record_reanchored(anchored)
  }

  /// Accounts for a re-anchor's counters and returns its new latest value.
  fn record_reanchored(&mut self, anchored: crate::history::Reanchored) -> crate::history::Value {
    let crate::history::Reanchored {
      value,
      lists: (lists_before, lists_after),
      latest_list: (latest_before, latest_after),
      blocks_cut,
      bytes_cut,
      values,
      layered,
    } = anchored;
    // A layered re-anchor under a stage, counted (A-752 part 3c Unit A's non-vacuity).
    if layered && self.stage_marks.is_some() {
      self.staged_layered = self.staged_layered.saturating_add(1);
    }
    self.history_reanchored_values = self
      .history_reanchored_values
      .saturating_add(u64::try_from(values).unwrap_or(u64::MAX));
    self.history_lists = self
      .history_lists
      .saturating_sub(lists_before)
      .saturating_add(lists_after);
    // The superseded value is still counted current until `push_content` replaces it, by its list as it is now.
    self.history_current = self
      .history_current
      .saturating_sub(latest_before)
      .saturating_add(latest_after);
    let (changes, cut, copied) = self.history_reanchored;
    self.history_reanchored = (
      changes.saturating_add(1),
      cut.saturating_add(blocks_cut),
      copied.saturating_add(u64::try_from(bytes_cut).unwrap_or(u64::MAX)),
    );
    value
  }

  /// The changes whose history was re-anchored on the file's new block, the earlier blocks that let go, and the bytes
  /// copied out of them (A-793's non-vacuity counters, `crate::history::reanchor`).
  pub fn history_reanchored(&self) -> (u64, u64, u64) {
    self.history_reanchored
  }

  /// The anchor layers reads of earlier values have examined, in all (A-809): what a read through layers costs.
  pub fn history_layers_examined(&self) -> u64 {
    self.chunks.layers_examined()
  }

  /// The history values re-anchors walked in all (A-803): divided by the re-anchored changes, the values a change walks.
  pub fn history_reanchored_values(&self) -> u64 {
    self.history_reanchored_values
  }

  /// Marks `path`'s latest content value superseded as a change lands, the file map having let its block go
  /// (`crate::history::Value::supersede`): its own block is history from here, whole or, once the change re-anchors the
  /// path's history, cut to what the change removed (A-728 part 4, A-793).
  fn supersede_latest(&mut self, path: &str) {
    let mut holders = crate::history::HistoryHolders {
      chunks: &mut self.chunks,
      blocks: self.content.blocks_mut(),
    };
    let Some(latest) = self
      .content_history
      .get_mut_held(path, &mut holders)
      .and_then(|history| history.last_mut())
      .and_then(|(_, value)| value.as_mut())
    else {
      return;
    };
    self.history_current = self.history_current.saturating_sub(latest.own_len());
    latest.supersede();
  }

  /// Whether `ops`, applied to `path` as it was at `base`, make exactly the head's file: the whole-file identity check
  /// Returns `true` if `head` contains `span` starting at output offset `out`.
  fn head_matches_span(head: &[u8], out: u64, span: &[u8]) -> bool {
    let Ok(start) = usize::try_from(out) else {
      return false;
    };
    start
      .checked_add(span.len())
      .is_some_and(|end| head.get(start..end) == Some(span))
  }

  /// Fast O(ops + edit_size) pre-check for [`Green::lands_on_head`]: when `head` is resident, verifies that the
  /// applied length equals `head.len()` and that every byte emitted by `Overwrite`/`Insert`/`Extend` matches `head`
  /// at its exact output offset, rejecting genuine conflicts in ~15 ns without reading `content_history` or resolving
  /// history layers (Wave 8.2A). Returns `true` if all emitted spans and final length match (or if `head` is named
  /// and must go through the existing unlent/digest path).
  fn emitted_matches_head(
    &self,
    path: &str,
    base_len: u64,
    (ops, post_state): (&[Op], crate::named::Post<'_>),
  ) -> bool {
    let Some(Content::Bytes(head)) = self.content.get(path) else {
      return true;
    };
    let mut pos = 0u64;
    let mut out = 0u64;
    for op in ops {
      if op.at > pos {
        out = out.saturating_add(op.at.min(base_len).saturating_sub(pos.min(base_len)));
        pos = op.at;
      }
      match op.kind {
        OpKind::Delete => pos = pos.saturating_add(op.len),
        OpKind::Truncate => pos = base_len,
        OpKind::Overwrite | OpKind::Insert | OpKind::Extend => {
          let span = post_state.span(op.src, op.len);
          if !Green::head_matches_span(head, out, &span) {
            return false;
          }
          out = out.saturating_add(u64::try_from(span.len()).unwrap_or(u64::MAX));
          if op.kind == OpKind::Overwrite {
            pos = pos.saturating_add(op.len);
          }
        }
        _ => {}
      }
    }
    if pos < base_len {
      out = out.saturating_add(base_len.saturating_sub(pos));
    }
    out == u64::try_from(head.len()).unwrap_or(u64::MAX)
  }

  /// Whether applying `ops` (against `base`) to `path`'s value at `base` yields the head's exact bytes: the verdict
  /// of a length-changing op that overlaps an intervening change. Compared through the content history's values
  /// ([`crate::history::Value::applied_equals`]): the base's value and the head's share every run no version between
  /// them changed, and those are equal unread, so the check reads what the ops added and what changed since the base,
  /// not the file. Until 2026-11-09 it materialized the base, applied the ops to a copy and compared the copy with the
  /// head, three passes over the file per verdict: the largest self time under the owner's `decide` (`memcmp`,
  /// `memmove`) at 3,000 clients over `kernel/`. A path absent at `base` is empty there, as before. The head's value is
  /// the history's last, which every writer of the content pushes with it (`commit`, `restore_file`). A path with no
  /// history has held the head's bytes since version 0 (the one history rule, A-534), so its value at `base` is the
  /// head's.
  fn lands_on_head(
    &self,
    path: &str,
    base: u64,
    ops_and_post: (&[Op], crate::named::Post<'_>),
  ) -> bool {
    // Ops that keep no byte of the base make a file of what they add alone: told from the head by its digest, the
    // identity entry's, so neither the base nor a head held by name (A-760 (b) 4d) is read.
    let base_len = self
      .content_len_at(path, base)
      .map_or(0, |len| u64::try_from(len).unwrap_or(u64::MAX));
    if !self.emitted_matches_head(path, base_len, ops_and_post) {
      return false;
    }
    if !keeps_base(base_len, ops_and_post.0) {
      let made = apply_over((&[], base_len), ops_and_post.0, ops_and_post.1);
      let digest = (
        u64::try_from(made.len()).unwrap_or(u64::MAX),
        *blake3::hash(&made).as_bytes(),
      );
      let head = self
        .content
        .digest_of(path)
        .unwrap_or((0, *blake3::hash(&[]).as_bytes()));
      return digest == head;
    }
    let history = self.content_history.get(path);
    let at = self.head();
    let Some(history) = history
      .filter(|_| {
        self
          .covered_since(path, last_entry(history, at), at)
          .is_none()
      })
      .map(|history| entries_to(history, at))
    else {
      // No history, or a copy's value (A-586), whose history's last value is no head's: the bytes at the base against
      // the head's (at the base they are the head's, unless a copy since replaced them).
      // An unlent named text reads as none, noted: the verdict is refused, never judged over it (`crate::unlent`).
      let head = self.head_bytes(path).unwrap_or_default();
      let at_base = self.bytes_at(path, base).unwrap_or_default();
      let (ops, post_state) = ops_and_post;
      return apply(&at_base, ops, post_state) == head;
    };
    let empty = crate::history::Value::default();
    let at_base = history
      .iter()
      .rposition(|(recorded, _)| *recorded <= base)
      .and_then(|index| history.get(index))
      .and_then(|(_, value)| value.as_ref())
      .unwrap_or(&empty);
    let head = history
      .last()
      .and_then(|(_, value)| value.as_ref())
      .unwrap_or(&empty);
    at_base.applied_equals((&self.chunks, self.content.blocks()), ops_and_post, head)
  }

  /// Drops `path`'s content history, its chunks released and the running totals with it.
  fn clear_content_history(&mut self, path: &str) {
    let mut holders = crate::history::HistoryHolders {
      chunks: &mut self.chunks,
      blocks: self.content.blocks_mut(),
    };
    let Some(history) = self.content_history.remove_held(path, &mut holders) else {
      return;
    };
    if let Some((_, Some(latest))) = history.last() {
      self.history_current = self.history_current.saturating_sub(current_bytes(latest));
    }
    for (_, value) in history {
      self.release_content(value);
    }
  }

  /// Releases one content history value: its list leaves the running total and its chunks their references.
  fn release_content(&mut self, value: Option<crate::history::Value>) {
    if let Some(value) = value {
      self.history_lists = self.history_lists.saturating_sub(value.list_bytes());
      value.release(&mut self.chunks, self.content.blocks_mut());
    }
  }

  /// The bytes the content and IPC histories retain beyond the current values — every earlier value still held for
  /// reconstruction (`content_at`, `base_at`) — read off running totals so the service charges retention without
  /// walking the histories: the content history's chunks and piece lists, less the current values they also hold,
  /// and the IPC history's earlier nodes.
  fn history_bytes(&self) -> usize {
    self
      .chunks
      .bytes()
      .saturating_add(self.history_lists)
      .saturating_sub(self.history_current)
      .saturating_add(self.special_history_bytes)
  }

  /// Updates the `PathVersions` entry for `path` without allocating a `String` key when already present.
  #[inline]
  fn update_path_versions(&mut self, path: &str, update: impl FnOnce(&mut PathVersions)) {
    if let Some(entry) = self.path_versions.get_mut(path) {
      update(entry);
    } else {
      let mut entry = PathVersions::default();
      update(&mut entry);
      self.path_versions.insert(path.to_owned(), entry);
    }
  }

  /// Sets `path`'s content last-change watermark directly from a checkpoint restore (no commit write).
  #[inline]
  fn restore_last_changed(&mut self, path: &str, version: u64) {
    self.update_path_versions(path, |pv| pv.set_last_changed(version));
  }

  /// Records `path`'s content last change aside for the commit under way (A-752 part 3c U4).
  #[inline]
  pub(super) fn set_last_changed(&mut self, path: &str, version: u64) {
    self.aside.content(path.to_owned(), version);
  }

  #[inline]
  pub(super) fn bump_last_changed(&mut self, path: &str, version: u64) {
    self.update_path_versions(path, |pv| {
      if pv.present & PV_CONTENT == 0 || version > pv.last_changed {
        pv.set_last_changed(version);
      }
    });
  }

  /// Sets `path`'s mode last-change watermark directly from a checkpoint restore.
  #[inline]
  fn restore_mode_changed(&mut self, path: &str, version: u64) {
    self.update_path_versions(path, |pv| pv.set_mode_changed(version));
  }

  /// Sets `path`'s symlink last-change watermark directly from a checkpoint restore.
  #[inline]
  fn restore_symlink_changed(&mut self, path: &str, version: u64) {
    self.update_path_versions(path, |pv| pv.set_symlink_changed(version));
  }

  /// Sets `path`'s hardlink last-change watermark directly from a checkpoint restore.
  #[inline]
  fn restore_hardlink_changed(&mut self, path: &str, version: u64) {
    self.update_path_versions(path, |pv| pv.set_hardlink_changed(version));
  }

  /// Sets `path`'s special-node last-change watermark directly from a checkpoint restore.
  #[inline]
  fn restore_special_changed(&mut self, path: &str, version: u64) {
    self.update_path_versions(path, |pv| pv.set_special_changed(version));
  }

  #[inline]
  pub(super) fn last_changed_of(&self, path: &str) -> Option<&u64> {
    self
      .path_versions
      .get(path)
      .and_then(PathVersions::last_changed)
  }

  #[inline]
  pub(super) fn file_removed_of(&self, path: &str) -> Option<&u64> {
    self
      .path_versions
      .get(path)
      .and_then(PathVersions::file_removed)
  }

  #[inline]
  pub(super) fn mode_changed_of(&self, path: &str) -> Option<&u64> {
    self
      .path_versions
      .get(path)
      .and_then(PathVersions::mode_changed)
  }

  #[inline]
  pub(super) fn symlink_changed_of(&self, path: &str) -> Option<&u64> {
    self
      .path_versions
      .get(path)
      .and_then(PathVersions::symlink_changed)
  }

  #[inline]
  pub(super) fn hardlink_changed_of(&self, path: &str) -> Option<&u64> {
    self
      .path_versions
      .get(path)
      .and_then(PathVersions::hardlink_changed)
  }

  #[inline]
  pub(super) fn special_changed_of(&self, path: &str) -> Option<&u64> {
    self
      .path_versions
      .get(path)
      .and_then(PathVersions::special_changed)
  }

  /// Whether the node at `path` was removed after version `base` (`file_removed`): a file of any
  /// type, removed, renamed away or renamed onto after the base, whatever stands at the path now
  /// (A-612, A-631).
  fn file_removed_since(&self, path: &str, base: u64) -> bool {
    self
      .file_removed_of(path)
      .is_some_and(|version| *version > base)
  }

  /// The ops each intervening delta in `(base, head]` applied to `path`, oldest first: read directly from `path`'s
  /// per-path delta list (`path_deltas`), so the walk costs only `path`'s own changes since `base`, even below the
  /// history fold floor (Wave 8.2A).
  fn intervening(&self, path: &str, base: u64) -> Vec<&[Op]> {
    let Some(pd) = self.path_deltas.get(path) else {
      return Vec::new();
    };
    let ops: Vec<&[Op]> = pd.after(base).collect();
    self.count_visited(ops.len());
    ops
  }

  /// Adds `deltas` to the verdict's visited count.
  fn count_visited(&self, deltas: usize) {
    let deltas = u64::try_from(deltas).unwrap_or(u64::MAX);
    self
      .deltas_visited
      .set(self.deltas_visited.get().saturating_add(deltas));
  }

  /// A whole-path namespace conflict window.
  fn window(path: &str, class: MergeConflictClass) -> ConflictWindow {
    ConflictWindow {
      path: path.to_owned(),
      range: Range::new(0, 0),
      class,
    }
  }

  /// Resolves an increment's ops document into per-dimension groups by path.
  fn resolve(inc: &Increment) -> Resolved {
    let mut r = Resolved::default();
    let mut at = 0;
    while !Green::resolve_some(inc, (&mut r, &mut at), &mut || false) {}
    r.finish_resolving();
    r
  }

  /// [`Green::resolve`]'s walk of the ops from `at`, an op at least, until `spent`: whether every op is resolved into
  /// `r`, which [`Resolved::finish_resolving`] then finishes (A-920 piece 3c).
  fn resolve_some(
    inc: &Increment,
    (r, at): (&mut Resolved, &mut usize),
    spent: &mut dyn FnMut() -> bool,
  ) -> bool {
    while let Some(op) = inc.doc.ops.get(*at) {
      Green::resolve_op(inc, r, op);
      *at = at.saturating_add(1);
      if *at < inc.doc.ops.len() && spent() {
        return false;
      }
    }
    true
  }

  /// One op of [`Green::resolve`]'s walk, resolved into `r` by its dimension and path.
  fn resolve_op(inc: &Increment, r: &mut Resolved, op: &Op) {
    // Resolve a path-table reference (a 64-bit index, A-621) to its name; an index the table does not hold names nothing.
    let name = |index: u64| inc.doc.paths.path(index).unwrap_or_default().to_owned();
    let raw_path = inc.doc.paths.path(op.path).unwrap_or_default();
    let path = raw_path.to_owned();
    match op.kind {
      _ if is_content(op.kind) => {
        r.content.entry(path).or_default().push(*op);
        r.check_kind_conflict(raw_path);
      }
      OpKind::Mknod => match special_payload(&inc.doc, inc.post(), op) {
        Ok(node) => {
          r.specials.insert(path, node);
          r.check_kind_conflict(raw_path);
        }
        Err(_) => {
          r.invalid.insert(path);
        }
      },
      OpKind::Create => {
        r.creates.insert(path);
        r.check_kind_conflict(raw_path);
      }
      OpKind::Unlink => {
        r.unlinks.insert(path);
      }
      OpKind::Mkdir => {
        r.mkdirs.insert(path);
        r.check_kind_conflict(raw_path);
      }
      OpKind::Rmdir => {
        r.rmdirs.insert(path);
      }
      OpKind::SetMode => {
        r.modes
          .insert(path, u32::try_from(op.len).unwrap_or(u32::MAX));
      }
      OpKind::Symlink => {
        r.symlinks.insert(path, name(op.src));
        r.check_kind_conflict(raw_path);
      }
      OpKind::Link => match link_target(&inc.doc, op.src) {
        Some(target) => {
          r.hardlinks.insert(path, target);
          r.check_kind_conflict(raw_path);
        }
        None => {
          r.invalid.insert(path);
        }
      },
      OpKind::Rename => {
        r.renames.insert(path, name(op.src));
        r.check_kind_conflict(raw_path);
      }
      OpKind::SetXattr => {
        let value = post_slice(inc.post(), op.src, op.len);
        r.xattr_sets.push((path, name(op.at), value));
      }
      OpKind::RemoveXattr => r.xattr_removes.push((path, name(op.at))),
      OpKind::Copy => r.declare_copy(
        path,
        copy::CopySpec {
          source: name(op.src),
          version: op.at,
          replace: op.replaces(),
        },
      ),
      OpKind::Overwrite | OpKind::Extend | OpKind::Truncate | OpKind::Insert | OpKind::Delete => {}
    }
  }

  /// Whether an intervening change occupied `path` with any non-file kind.
  fn occupied_by_nonfile(&self, path: &str) -> bool {
    self.dirs.contains_key(path)
      || self.symlinks.contains_key(path)
      || self.hardlinks.contains_key(path)
      || self.specials.contains_key(path)
  }

  /// The file `path` names: the one a hard link there names, else the path itself.
  fn file_named<'a>(&'a self, path: &'a str) -> &'a str {
    self.hardlinks.get(path).map_or(path, String::as_str)
  }

  /// Whether `a` and `b` are two names of one file: one a hard link to the other, or both hard
  /// links to one file (A-646).
  fn same_file(&self, a: &str, b: &str) -> bool {
    self.file_named(a) == self.file_named(b)
  }

  /// Whether `from` and `dst` are a POSIX no-op rename as seen from `base`: either identical
  /// paths, or two names of one file at HEAD whose file identity and hardlink bindings were not
  /// replaced or retargeted after `base` (`A-947` Round 21 `R20-P1`, Round 27 `R26-M-S3`).
  pub(super) fn noop_same_file(&self, from: &str, dst: &str, base: u64) -> bool {
    from == dst
      || (self.same_file(from, dst)
        && !self.file_removed_since(from, base)
        && !self.file_removed_since(dst, base)
        && self.changed_last(self.hardlink_changed_of(from), from) <= base
        && self.changed_last(self.hardlink_changed_of(dst), dst) <= base)
  }

  /// Whether renaming `from` onto `dst` from `base` is a POSIX no-op: either identical paths, or
  /// two unchanged names of one file whose destination `dst` is NOT cleared in this increment
  /// (`A-947` Round 22 `R21-P5`).
  pub(super) fn is_noop_rename(&self, from: &str, dst: &str, dst_cleared: bool, base: u64) -> bool {
    from == dst || (!dst_cleared && self.noop_same_file(from, dst, base))
  }

  /// What a rename replaces at its destination `dst`, as POSIX `rename` replaces any destination
  /// but a directory: the effect removing the node standing there; none for a free destination, a
  /// file a file's set overwrites (A-612 records it), or a node the increment already removes
  /// itself (`dst_cleared`, excluding POSIX no-op renames). Refused when the node is not the one
  /// the work's base held: a directory, or a symbolic link, hard link or IPC node changed after
  /// the base, is a type change, and a file whose bytes changed after the base is rename against
  /// rename (A-643; A-646: an unchanged link or IPC node was refused too; per A-618, path-keyed
  /// metadata survives a same-kind file-over-file rename unless explicitly changed). A node hard
  /// links name survives the replacement at them (`Green::node_moves`).
  fn replaced_by_rename(
    &self,
    dst: &str,
    (base, dst_cleared): (u64, bool),
    source_is_file: bool,
  ) -> Result<Option<Effect>, ConflictWindow> {
    let (symlink, hardlink, special) = (
      self.symlinks.contains_key(dst),
      self.hardlinks.contains_key(dst),
      self.specials.contains_key(dst),
    );
    if self.dirs.contains_key(dst)
      || ((symlink || hardlink || special) && self.changed_after(dst, base))
    {
      return Err(Green::window(dst, MergeConflictClass::TypeChanged));
    }
    if self.changed_last(self.last_changed_of(dst), dst) > base {
      return Err(Green::window(dst, MergeConflictClass::RenameRename));
    }
    if dst_cleared {
      return Ok(None);
    }
    let path = dst.to_owned();
    Ok(if self.content.contains_key(dst) {
      (!source_is_file).then_some(Effect::RemoveContent(path))
    } else if symlink {
      Some(Effect::RemoveSymlink(path))
    } else if hardlink {
      Some(Effect::RemoveHardlink(path))
    } else {
      special.then_some(Effect::RemoveSpecial(path))
    })
  }

  /// Merges a file rename to `dst` from `from` (source content captured at merge time), collecting
  /// the destination set and the source removal. `ops` are the work's edits to `dst` after the rename, in the
  /// coordinates of the source's bytes at the work's base, adding from `post_state`: they are mapped through what changed
  /// the source since the base and spliced into the bytes it moves (A-547), so an edit after a rename is kept; one that
  /// meets an intervening change to the source is an overlap conflict, never dropped. Until A-547 the destination took
  /// the source's bytes alone, and the submit was accepted with the edit lost.
  fn merge_rename(
    &self,
    (dst, ops): (&str, &[Op]),
    (base, post_state): (u64, crate::named::Post<'_>),
    (from, dst_cleared): (&str, bool),
    effects: &mut Vec<Effect>,
  ) -> Result<(), ConflictWindow> {
    // Two names of one file renamed one over the other: POSIX `rename` does nothing, and neither
    // does the verdict, which would otherwise remove the file and leave a link naming itself
    // (A-643: a hard link over the file it names; A-646: the file over its own link, or two links
    // to one file). Never treat two distinct paths as a no-op if `dst` was cleared in this
    // increment (`A-947` Round 22 `R21-P5`) or if either endpoint's hardlink or file identity
    // changed after `base` (`A-947` Round 21 `R20-P1`).
    if self.is_noop_rename(from, dst, dst_cleared, base) {
      return Ok(());
    }
    // The source must still name something — a file, a symlink or a hard link. A source an
    // intervening change renamed away or removed is a rename/rename conflict (checked first, so a
    // vanished source is named even when the destination is also occupied).
    let source_is_file = self.content.contains_key(from);
    let source_exists =
      source_is_file || self.symlinks.contains_key(from) || self.hardlinks.contains_key(from);
    if !source_exists {
      return Err(Green::window(dst, MergeConflictClass::RenameRename));
    }
    // A source whose file was removed after the work's base is gone too, whatever stands at its path now (made again,
    // renamed onto): the rename names a file that no longer exists, never the one that took its place (A-612).
    if self.file_removed_since(from, base) {
      return Err(Green::window(dst, MergeConflictClass::RenameRename));
    }
    // What stands at the destination is replaced, as POSIX `rename` replaces any destination but a
    // directory, when it is the node the work's base held (`replaced_by_rename`).
    let replaced = self.replaced_by_rename(dst, (base, dst_cleared), source_is_file)?;
    // Move whatever the source names, capturing its current value so an intervening change to the
    // source follows the move, and removing the source name.
    if let Some(source) = self.head_bytes(from) {
      let edits = self.edits_after_rename((dst, ops), base, from)?;
      effects.extend(replaced);
      let bytes = apply(source, &edits, post_state);
      let whole = vec![insert_whole(bytes.len() as u64)];
      effects.push(Effect::SetContent(
        dst.to_owned(),
        Some(bytes),
        whole,
        ContentSource::Copied(from.to_owned(), edits),
      ));
      effects.push(Effect::RemoveContent(from.to_owned()));
    } else if !ops.is_empty() {
      // Symlinks hold no regular-file bytes, and writes through non-home hardlinks are refused as
      // `TypeChanged` consistently with `content_refused` (`occupied_by_nonfile`, `A-947` Round 23
      // `R22-P2`).
      return Err(Green::window(dst, MergeConflictClass::TypeChanged));
    } else if let Some(target) = self.symlinks.get(from) {
      effects.extend(replaced);
      effects.push(Effect::Symlink(dst.to_owned(), target.clone()));
      effects.push(Effect::RemoveSymlink(from.to_owned()));
    } else if let Some(target) = self.hardlinks.get(from) {
      effects.extend(replaced);
      effects.push(Effect::Hardlink(dst.to_owned(), target.clone(), false));
      effects.push(Effect::RemoveHardlink(from.to_owned()));
    }
    Ok(())
  }

  /// The work's edits to a rename's destination `dst` (`ops`, in the coordinates of the source `from`'s bytes at `base`),
  /// moved to where they stand in the source's bytes now, past every change made to it since `base` (A-547); an edit that
  /// meets one of those changes is an overlap conflict on `dst`.
  fn edits_after_rename(
    &self,
    (dst, ops): (&str, &[Op]),
    base: u64,
    from: &str,
  ) -> Result<Vec<Op>, ConflictWindow> {
    // Bytes a copy brought whole after the base are not what the edits were declared against (A-586).
    if self.replaced_after(from, base) && !ops.is_empty() {
      return Err(Green::window(dst, MergeConflictClass::DeleteModify));
    }
    let unchanged = self.changed_last(self.last_changed_of(from), from) <= base;
    let intervening = if unchanged {
      Vec::new()
    } else {
      self.intervening(from, base)
    };
    let source_len = self.content.len_of(from).unwrap_or(0);
    ops
      .iter()
      .map(
        |op| match crate::map::map_range(&intervening, touched_range(op)) {
          crate::map::Mapped::Shifted(shifted) => {
            let mut moved = *op;
            moved.at = shifted.start;
            Ok(at_head(moved, source_len))
          }
          crate::map::Mapped::Overlaps => Err(ConflictWindow {
            path: dst.to_owned(),
            range: touched_range(op),
            class: MergeConflictClass::Overlap,
          }),
        },
      )
      .collect()
  }

  /// Merges a create at `path` with `bytes`, treating files/symlinks/hardlinks moved away by a
  /// non-no-op rename (`renamed_sources`) as cleared in the same increment (`A-947` Round 19
  /// `R18-P2`).
  fn merge_create(
    &self,
    path: &str,
    (declared, post): (&[Op], crate::named::Post<'_>),
    (r, renamed_sources): (&Resolved, &BTreeSet<String>),
  ) -> Result<Option<Effect>, ConflictWindow> {
    let cleared_movable = r.unlinks.contains(path) || renamed_sources.contains(path);
    let dir_clashes = self.dirs.contains_key(path) && !r.rmdirs.contains(path);
    let non_dir_clashes = ((self.symlinks.contains_key(path) || self.hardlinks.contains_key(path))
      && !cleared_movable)
      || (self.specials.contains_key(path) && !r.unlinks.contains(path));
    if dir_clashes || non_dir_clashes {
      return Err(Green::window(path, MergeConflictClass::TypeChanged));
    }
    match self.content.get(path) {
      // A file stands there and this increment neither unlinks nor renames it away: the create is
      // either an identical concurrent creation or a CreateCreate conflict, which only its bytes
      // tell (`A-947` Round 15 `R14-B2`, Round 19 `R18-P2`).
      Some(current) if !cleared_movable => {
        // A file held by its object's name alone is told by its digest, the plain BLAKE3 of its bytes (A-873).
        let made = apply(&[], declared, post);
        let same = match current {
          Content::Bytes(bytes) => bytes == made.as_slice(),
          Content::Named(identity) => {
            identity.len == u64::try_from(made.len()).unwrap_or(u64::MAX)
              && identity.hash == *blake3::hash(&made).as_bytes()
          }
        };
        if same {
          Ok(None)
        } else {
          Err(Green::window(path, MergeConflictClass::CreateCreate))
        }
      }
      // None does, or the same increment unlinks/renames the old file first (`CommitPhase::Removed`
      // runs before `CommitPhase::Set`): the file's bytes are made at the commit (A-760: a 500 MB
      // text is never made in a verdict).
      _ => {
        let ops = vec![insert_whole(applied_len(0, declared))];
        Ok(Some(Effect::SetContent(
          path.to_owned(),
          None,
          ops,
          ContentSource::Created(declared.to_vec()),
        )))
      }
    }
  }

  /// Merges an unlink at `path`.
  /// Merges an unlink of whatever the path names — a regular file, a symlink, or a hard link
  /// (§4.16). Each is a delete/modify conflict if that dimension changed since the increment's base;
  /// a regular file, if it changed in any dimension, its mode and attributes too (A-643); a path
  /// that names nothing is a no-op (idempotent removal). A directory is not unlinked (rmdir
  /// removes directories); a path that is a directory falls through to the no-op.
  fn merge_unlink(&self, path: &str, base: u64) -> Result<Option<Effect>, ConflictWindow> {
    if self.specials.contains_key(path) {
      // One lookup, whatever the green holds: the node's last change in any dimension, its kind,
      // mode or an attribute (`changed_after`). It had scanned every attribute change and every
      // hard link of the green; the links naming it no longer refuse its removal, since they keep
      // the node (A-646).
      if self.changed_after(path, base) {
        return Err(Green::window(path, MergeConflictClass::DeleteModify));
      }
      return Ok(Some(Effect::RemoveSpecial(path.to_owned())));
    }
    if self.content.contains_key(path) {
      // A file changed after the base in any dimension, its bytes, its mode or an attribute, is
      // not the one the work removes: delete against modify in either direction (A-643; the
      // bytes alone were judged before, and the head's mode or attribute went with the file).
      if self.changed_after(path, base) {
        return Err(Green::window(path, MergeConflictClass::DeleteModify));
      }
      return Ok(Some(Effect::RemoveContent(path.to_owned())));
    }
    if self.symlinks.contains_key(path) {
      if self.changed_last(self.symlink_changed_of(path), path) > base {
        return Err(Green::window(path, MergeConflictClass::DeleteModify));
      }
      return Ok(Some(Effect::RemoveSymlink(path.to_owned())));
    }
    if self.hardlinks.contains_key(path) {
      if self.changed_last(self.hardlink_changed_of(path), path) > base {
        return Err(Green::window(path, MergeConflictClass::DeleteModify));
      }
      return Ok(Some(Effect::RemoveHardlink(path.to_owned())));
    }
    Ok(None) // already gone (or never present)
  }

  /// Merges an edit to an existing file (the content path), by the two pure passes of §4.16 / D-27.
  /// Pass one maps each net op forward: an op no intervening change touched accepts at its shifted
  /// position; an op that meets an intervening change is a same-range candidate. Pass two is a
  /// memcmp **of that span alone** — the agent's declared bytes for the span against the green's
  /// current bytes there — so an identical (convergent) edit accepts as a no-op while a genuine
  /// divergence is a byte-exact conflict. The span-only check is the fix for the whole-file
  /// identity check's bug: a disjoint edit elsewhere in the file no longer poisons an identical
  /// overlap (T-6.x). A length-changing op (insert/delete/truncate) that overlaps is not yet decided
  /// per range — its coordinate mapping under a conflicting neighbour is owed — so the whole-file
  /// identity check still stands for the path in that case, exactly as before (never a regression).
  ///
  /// The unit keeps where each op stood at this head (A-658, `position::Placed`). Judged again at a later head from
  /// those placements (`placed`), each op is mapped on through the deltas since that head alone: the same as mapping
  /// it from the base, since mapping composes, at the cost of the changes since.
  fn merge_content(
    &self,
    inc: &Increment,
    path: &str,
    cleared: bool,
    (ops, placed): (&[Op], Option<(u64, &[position::Placed])>),
    sink: &mut position::UnitSink<'_>,
  ) {
    if let Some(class) = self.content_refused(inc, path, cleared) {
      sink.of(Err(Green::window(path, class)));
      return;
    }
    let base_changed = self.changed_last(self.last_changed_of(path), path);
    let unchanged = base_changed <= inc.base;
    if unchanged {
      self
        .fast_path_hits
        .set(self.fast_path_hits.get().saturating_add(1));
    }
    // Written into the verdict's placements, never a list of the unit's own (A-920 3l).
    let start = sink.placed.len();
    match placed {
      Some((at, placed)) if placed.len() == ops.len() => {
        if unchanged {
          sink.placed.extend_from_slice(placed);
        } else {
          self.advance_placed_ops_into(path, at, placed, sink.placed);
        }
      }
      _ => {
        if unchanged {
          sink.placed.extend(ops.iter().map(|op| {
            position::Placed::from_parts(
              crate::map::Mapped::Shifted(touched_range(op)),
              crate::map::Mapped::Shifted(Range::new(op.at, 0)),
            )
          }));
        } else {
          self.place_ops_from_base_into(path, inc.base, ops, sink.placed);
        }
      }
    }
    let placed = sink.placed.get(start..).unwrap_or(&[]);
    let answer = self.content_at_head(inc, path, (ops, placed));
    sink.content(answer);
  }

  /// Maps `ops` on `path` from `base` to head into `out`: uses the O(log intervals) pure-overwrite index when no
  /// length-changing delta occurred after `base`, else walks `path`'s intervening deltas.
  fn place_ops_from_base_into(
    &self,
    path: &str,
    base: u64,
    ops: &[Op],
    out: &mut Vec<position::Placed>,
  ) {
    if let Some(pd) = self.path_deltas.get(path)
      && base >= pd.last_shift
    {
      let count = pd.count_after(base);
      self.count_visited(count);
      if count > 0 {
        self
          .overwrite_index_hits
          .set(self.overwrite_index_hits.get().saturating_add(1));
      }
      let map = |range: Range| {
        if count > 0 && pd.overlaps_since(base, range) {
          crate::map::Mapped::Overlaps
        } else {
          crate::map::Mapped::Shifted(range)
        }
      };
      out.extend(
        ops.iter().map(|op| {
          position::Placed::from_parts(map(touched_range(op)), map(Range::new(op.at, 0)))
        }),
      );
      return;
    }
    let intervening = self.intervening(path, base);
    out.extend(ops.iter().map(|op| position::Placed::of(op, &intervening)));
  }

  /// Advances previously placed ops on `path` from `at` to head into `out`, taking the O(log intervals) pure-overwrite
  /// index when no length-changing delta occurred after `at`.
  fn advance_placed_ops_into(
    &self,
    path: &str,
    at: u64,
    placed: &[position::Placed],
    out: &mut Vec<position::Placed>,
  ) {
    if let Some(pd) = self.path_deltas.get(path)
      && at >= pd.last_shift
    {
      let count = pd.count_after(at);
      self.count_visited(count);
      if count > 0 {
        self
          .overwrite_index_hits
          .set(self.overwrite_index_hits.get().saturating_add(1));
      }
      let advance = |mapped: crate::map::Mapped| match mapped {
        crate::map::Mapped::Shifted(range) if count > 0 && pd.overlaps_since(at, range) => {
          crate::map::Mapped::Overlaps
        }
        other => other,
      };
      out.extend(placed.iter().map(|place| {
        let (range, point) = place.parts();
        position::Placed::from_parts(advance(range), advance(point))
      }));
      return;
    }
    let since = self.intervening(path, at);
    out.extend(placed.iter().map(|place| place.advanced(&since)));
  }

  /// Why an edit of `path` is refused before its ops are placed, if it is: the same increment
  /// unlinks or renames away `path` without creating/renaming onto it (`cleared`, `A-947` Round-18
  /// `R17-P2`); no file at the path (a type change, or delete against modify); a copy after the
  /// base replaced the file whole, which no delta records, so the edit was declared against other
  /// bytes (A-586); or the file the work edited was removed after its base, whatever stands at the
  /// path now (§4.16 "The verdict"), never an edit mapped into the file that took its place, whose
  /// delta (one insert of its whole length) every op of the work would shift past (A-612).
  fn content_refused(
    &self,
    inc: &Increment,
    path: &str,
    cleared: bool,
  ) -> Option<MergeConflictClass> {
    if cleared {
      return Some(MergeConflictClass::DeleteModify);
    }
    if !self.content.contains_key(path) {
      return Some(if self.occupied_by_nonfile(path) {
        MergeConflictClass::TypeChanged
      } else {
        MergeConflictClass::DeleteModify
      });
    }
    (self.replaced_after(path, inc.base) || self.file_removed_since(path, inc.base))
      .then_some(MergeConflictClass::DeleteModify)
  }

  /// The two passes over an edit's ops as they stand at the head (`placed`, one an op).
  fn content_at_head(
    &self,
    inc: &Increment,
    path: &str,
    (ops, placed): (&[Op], &[position::Placed]),
  ) -> Result<Option<Effect>, Vec<ConflictWindow>> {
    // Pass one: classify each op. Disjoint ops go to `mapped` (accept at the shifted position);
    // overlapping overwrites become same-range candidates; a length-changing op that overlaps falls
    // the path back to the whole-file identity check (owed).
    let mut mapped = Vec::with_capacity(ops.len());
    let mut candidates: Vec<(&Op, u64)> = Vec::new();
    let mut shifting_overlap: Option<Range> = None;
    let head_len = self.content.len_of(path).unwrap_or(0);
    for (op, place) in ops.iter().zip(placed) {
      match place.range() {
        crate::map::Mapped::Shifted(shifted) => {
          let mut moved = *op;
          moved.at = shifted.start;
          mapped.push(at_head(moved, head_len));
        }
        crate::map::Mapped::Overlaps if op.kind == OpKind::Overwrite => {
          candidates.push((op, place.head_start(op)));
        }
        crate::map::Mapped::Overlaps => {
          shifting_overlap.get_or_insert(touched_range(op));
        }
      }
    }
    // A length-changing op overlapped: the whole-file identity check decides the path (owed: full
    // per-range identity for shifting ops), so a currently-accepted convergent case never regresses.
    if let Some(range) = shifting_overlap {
      if self.lands_on_head(path, inc.base, (ops, inc.post())) {
        return Ok(None);
      }
      return Err(vec![ConflictWindow {
        path: path.to_owned(),
        range,
        class: MergeConflictClass::Overlap,
      }]);
    }
    let differing = self.differing_spans(inc, path, &candidates);
    if !differing.is_empty() {
      return Err(differing);
    }
    // Every op accepted. When only identical overlaps remained (nothing disjoint to apply), the
    // green already holds the result: accept with no new effect, as an identical edit always has.
    if mapped.is_empty() {
      return Ok(None);
    }
    // The file is not made here: the increment may still conflict on another path, and a conflict throws it away.
    // `Green::make_mapped` makes it once the whole verdict accepts, from the head this one was judged at.
    Ok(Some(Effect::SetContent(
      path.to_owned(),
      None,
      mapped,
      ContentSource::Mapped,
    )))
  }

  /// Pass two: each overlapping overwrite must reproduce, byte for byte, what the intervening
  /// change already placed at that span, its first byte standing at the head where `candidates` says; a differing span
  /// is a byte-exact conflict. An identical span is a no-op (the green already holds those bytes). Every differing span
  /// of the file is named (the reply is the windows the agent rebases against, §4.16), in the ops' order, which is the
  /// file's: until 2026-11-04 the first one ended the verdict, so an agent learned of a file's conflicts one rebase at
  /// a time.
  fn differing_spans(
    &self,
    inc: &Increment,
    path: &str,
    candidates: &[(&Op, u64)],
  ) -> Vec<ConflictWindow> {
    // A head held by its object's name alone that an overwrite covers whole is told apart by its digest, unread (a
    // Subversion text is whole); an unlent named head any other span reads is none, noted: the verdict is refused
    // (`crate::unlent`).
    let named = match self.content.get(path) {
      Some(Content::Named(identity)) => Some(identity),
      _ => None,
    };
    let whole =
      |op: &Op, head_start: u64| named.filter(|identity| head_start == 0 && op.len == identity.len);
    let all_whole = candidates
      .iter()
      .all(|(op, head_start)| whole(op, *head_start).is_some());
    let current = if named.is_some() && all_whole {
      &[][..]
    } else {
      self.head_bytes(path).unwrap_or_default()
    };
    candidates
      .iter()
      .filter(|(op, head_start)| {
        let agent_bytes = inc.post().span(op.src, op.len);
        if let Some(identity) = whole(op, *head_start) {
          return *blake3::hash(&agent_bytes).as_bytes() != identity.hash;
        }
        let start = usize::try_from(*head_start).unwrap_or(usize::MAX);
        let end = start.saturating_add(agent_bytes.len());
        current.get(start..end) != Some(agent_bytes.as_ref())
      })
      .map(|(op, _)| ConflictWindow {
        path: path.to_owned(),
        range: touched_range(op),
        class: MergeConflictClass::Overlap,
      })
      .collect()
  }

  /// Merges a directory creation, treating files/symlinks/hardlinks moved away by a non-no-op
  /// rename (`renamed_sources`) as cleared in the same increment (`A-947` Round 19 `R18-P2`).
  fn merge_mkdir(
    &self,
    path: &str,
    (r, renamed_sources): (&Resolved, &BTreeSet<String>),
  ) -> Result<Option<Effect>, ConflictWindow> {
    let cleared_movable = r.unlinks.contains(path) || renamed_sources.contains(path);
    let occupied = ((self.content.contains_key(path)
      || self.symlinks.contains_key(path)
      || self.hardlinks.contains_key(path))
      && !cleared_movable)
      || (self.specials.contains_key(path) && !r.unlinks.contains(path));
    if occupied {
      return Err(Green::window(path, MergeConflictClass::TypeChanged));
    }
    if self.dirs.contains_key(path) && !r.rmdirs.contains(path) {
      return Ok(None);
    }
    Ok(Some(Effect::MakeDir(path.to_owned())))
  }

  /// A directory's removal at `path`, decided before its children (A-920): a node of another kind there refuses it
  /// (type changed), none there makes it nothing to do, and a directory changed after `base` in any dimension is not the
  /// one the work removes (delete against modify; A-643: the removal had no base, and removed a directory made again
  /// since). None where its children decide it ([`Green::held_under`], [`Green::held_at`]: a child the work does not
  /// remove itself is delete against modify, else the directory goes).
  fn rmdir_before_children(
    &self,
    path: &str,
    base: u64,
  ) -> Option<Result<Option<Effect>, ConflictWindow>> {
    if self.content.contains_key(path)
      || self.symlinks.contains_key(path)
      || self.hardlinks.contains_key(path)
      || self.specials.contains_key(path)
    {
      return Some(Err(Green::window(path, MergeConflictClass::TypeChanged)));
    }
    if !self.dirs.contains_key(path) {
      return Some(Ok(None));
    }
    if self.changed_after(path, base) {
      return Some(Err(Green::window(path, MergeConflictClass::DeleteModify)));
    }
    None
  }

  /// The head's keys under `prefix` in each of its node maps (files, directories, symbolic links, hard links and IPC
  /// nodes, in that order), counted with no walk: a descent each.
  fn held_under(&self, prefix: &str) -> [usize; 5] {
    [
      self.content.prefix_len(prefix),
      self.dirs.prefix_len(prefix),
      self.symlinks.prefix_len(prefix),
      self.hardlinks.prefix_len(prefix),
      self.specials.prefix_len(prefix),
    ]
  }

  /// Which of the head's node maps hold `path`, in [`Green::held_under`]'s order.
  fn held_at(&self, path: &str) -> [bool; 5] {
    [
      self.content.contains_key(path),
      self.dirs.contains_key(path),
      self.symlinks.contains_key(path),
      self.hardlinks.contains_key(path),
      self.specials.contains_key(path),
    ]
  }

  /// Which of the head's node maps at `child` are actually removed by `r` (`renamed_sources` =
  /// non-no-op rename sources where `dst != src && !same_file(src, dst)`), matching each removal
  /// op to the node kinds it removes: `rmdirs` removes directories alone, `unlinks` removes
  /// non-directories, and `renames` moves files, symbolic links, and hard links (`A-947` Round 13
  /// `R12-B1`, Round 14 `R13-B1`).
  fn cleared_kinds_at(
    &self,
    r: &Resolved,
    renamed_sources: &BTreeSet<String>,
    child: &str,
  ) -> [bool; 5] {
    let [content, dir, symlink, hardlink, special] = self.held_at(child);
    let unlinked = r.unlinks.contains(child);
    let rmdired = r.rmdirs.contains(child);
    let renamed = renamed_sources.contains(child);
    [
      content && (unlinked || renamed),
      dir && rmdired,
      symlink && (unlinked || renamed),
      hardlink && (unlinked || renamed),
      special && unlinked,
    ]
  }

  /// Metadata on a former IPC inode cannot silently apply to another kind that now owns its
  /// name, even when the replacement already has the requested value. An absent name is handled
  /// by each verb's existing delete/idempotence rule.
  fn special_kind_changed(&self, path: &str, base: u64) -> bool {
    let current = self.specials.get(path).map(|node| node.kind);
    if current.is_none()
      && !self.content.contains_key(path)
      && !self.dirs.contains_key(path)
      && !self.symlinks.contains_key(path)
      && !self.hardlinks.contains_key(path)
    {
      return false;
    }
    let previous = self.special_at(path, base).map(|node| node.kind);
    previous != current
  }

  /// The source of a non-no-op rename targeting `path` (`src != path` and either `path` is
  /// cleared in `r` or `!noop_same_file(src, path, base)`), or `None` when `r` declares no rename
  /// onto `path` or the rename is a base-valid POSIX no-op (`A-947` Round 22 `R21-P5`, Round 27
  /// `R26-M-S3`).
  fn non_noop_rename_source<'a>(
    &self,
    path: &str,
    base: u64,
    (r, renamed_sources): (&'a Resolved, &BTreeSet<String>),
  ) -> Option<&'a str> {
    let src = r.renames.get(path)?.as_str();
    let dst_cleared =
      r.unlinks.contains(path) || r.rmdirs.contains(path) || renamed_sources.contains(path);
    (src != path && (dst_cleared || !self.noop_same_file(src, path, base))).then_some(src)
  }

  /// Whether `r` establishes a metadata-bearing node (regular file, directory, or IPC node) at
  /// `path` at HEAD: direct creation (`creates`, `mkdirs`, `specials`, `resolution_establishes`),
  /// or a non-no-op rename whose source is a standing regular file not removed after `base`
  /// (`A-947` Round-18 `R17-P1`, Round 22 `R21-P5`, Round 27 `R26-M-S3`).
  fn metadata_established(
    &self,
    path: &str,
    base: u64,
    (r, renamed_sources): (&Resolved, &BTreeSet<String>),
  ) -> bool {
    if r.creates.contains(path)
      || r.mkdirs.contains(path)
      || r.specials.contains_key(path)
      || r.resolution_establishes.contains(path)
    {
      return true;
    }
    self
      .non_noop_rename_source(path, base, (r, renamed_sources))
      .is_some_and(|src| self.content.contains_key(src) && !self.file_removed_since(src, base))
  }

  /// Whether `r` removes or replaces the metadata-bearing node currently standing at `path`
  /// (`rmdirs` for a directory; `unlinks`, non-no-op rename away, or non-no-op rename overwrite
  /// for a regular file; `unlinks` or non-no-op rename overwrite for an IPC node).
  fn metadata_target_cleared(
    &self,
    path: &str,
    base: u64,
    r: &Resolved,
    renamed_sources: &BTreeSet<String>,
  ) -> bool {
    if self.dirs.contains_key(path) {
      return r.rmdirs.contains(path);
    }
    let overwritten = self
      .non_noop_rename_source(path, base, (r, renamed_sources))
      .is_some();
    if self.content.contains_key(path) {
      r.unlinks.contains(path) || renamed_sources.contains(path) || overwritten
    } else if self.specials.contains_key(path) {
      r.unlinks.contains(path) || overwritten
    } else {
      false
    }
  }

  /// Whether a metadata-bearing node (root, regular file, directory, or IPC node) survives at
  /// `path` after `r`'s removals and non-no-op rename replacements, without counting nodes `r`
  /// itself establishes.
  fn metadata_target_stands(
    &self,
    path: &str,
    base: u64,
    r: &Resolved,
    renamed_sources: &BTreeSet<String>,
  ) -> bool {
    if path.is_empty() {
      return true;
    }
    let present = self.dirs.contains_key(path)
      || self.content.contains_key(path)
      || self.specials.contains_key(path);
    present && !self.metadata_target_cleared(path, base, r, renamed_sources)
  }

  /// Whether writing metadata (mode or xattr) at `path` is refused before value comparison:
  /// absent, removed, or overwritten by a non-metadata rename without establishing a
  /// metadata-bearing node (`DeleteModify`, `A-947` Round-17 `R16-S5` sibling & Round-18
  /// `R17-P1`), removed after `base` (`DeleteModify`, A-631), or replaced across IPC kinds
  /// (`TypeChanged`).
  fn metadata_write_refused(
    &self,
    path: &str,
    base: u64,
    (r, renamed_sources): (&Resolved, &BTreeSet<String>),
  ) -> Option<MergeConflictClass> {
    if self.metadata_established(path, base, (r, renamed_sources)) {
      return None;
    }
    // The root, the empty path, is always present (A-618, the deriver's `present_directories`).
    if !self.metadata_target_stands(path, base, r, renamed_sources)
      || self.file_removed_since(path, base)
    {
      return Some(MergeConflictClass::DeleteModify);
    }
    self
      .special_kind_changed(path, base)
      .then_some(MergeConflictClass::TypeChanged)
  }

  /// Whether `r` replaces a standing metadata-bearing node at `path` in a way that drops or
  /// supersedes its old metadata (`Rmdir`, `Unlink`, cross-kind `Rename` over an IPC node, or
  /// `Mkdir`/`Create` over a renamed-away regular file), excluding same-kind file-over-file
  /// `Rename(src -> path)` which preserves path-keyed metadata (`A-618`, `SLATES_DESIGN.md` §4.16)
  /// and must therefore keep `MetaMeta` enforcement against concurrent metadata edits (`A-947`
  /// Round 19 `R18-P1`, Round 29 `R28-M1`).
  fn metadata_replaces_standing(
    &self,
    path: &str,
    base: u64,
    (r, renamed_sources): (&Resolved, &BTreeSet<String>),
  ) -> bool {
    if !self.metadata_established(path, base, (r, renamed_sources)) {
      return false;
    }
    if self.dirs.contains_key(path) {
      r.rmdirs.contains(path)
    } else if self.specials.contains_key(path) {
      r.unlinks.contains(path)
        || self
          .non_noop_rename_source(path, base, (r, renamed_sources))
          .is_some()
    } else if self.content.contains_key(path) {
      r.unlinks.contains(path)
        || (renamed_sources.contains(path) && (r.mkdirs.contains(path) || r.creates.contains(path)))
    } else {
      false
    }
  }

  /// Merges a mode change, refusing `DeleteModify` when `r` removes or replaces the standing node
  /// at `path` without establishing a metadata-bearing replacement (`A-947` Round-17 `R16-S5`
  /// sibling, Round-18 `R17-P1`), enforcing `MetaMeta` on same-kind file-over-file renames
  /// (`A-947` Round-19 `R18-P1`), and never returning `Ok(None)` when a replacement drops the old
  /// node's metadata via `CommitPhase::Replaced`.
  fn merge_setmode(
    &self,
    path: &str,
    base: u64,
    mode: u32,
    (r, renamed_sources): (&Resolved, &BTreeSet<String>),
  ) -> Result<Option<Effect>, ConflictWindow> {
    if let Some(class) = self.metadata_write_refused(path, base, (r, renamed_sources)) {
      return Err(Green::window(path, class));
    }
    let replacing = self.metadata_replaces_standing(path, base, (r, renamed_sources));
    if !replacing && self.changed_last(self.mode_changed_of(path), path) > base {
      if self.modes.get(path).copied() == Some(mode) {
        return Ok(None);
      }
      return Err(Green::window(path, MergeConflictClass::MetaMeta));
    }
    Ok(Some(Effect::Mode(path.to_owned(), mode)))
  }

  /// Merges a symbolic link, permitting same-increment replacement of an unlinked/renamed-away
  /// non-directory or removed directory and never returning `Ok(None)` when the same increment
  /// emits `RemoveSymlink` (`A-947` Round 15 `R14-S3`, Round 19 `R18-P2`).
  fn merge_symlink(
    &self,
    path: &str,
    base: u64,
    target: &str,
    (r, renamed_sources): (&Resolved, &BTreeSet<String>),
  ) -> Result<Option<Effect>, ConflictWindow> {
    let cleared_movable = r.unlinks.contains(path) || renamed_sources.contains(path);
    let dir_clashes = self.dirs.contains_key(path) && !r.rmdirs.contains(path);
    let non_dir_clashes = ((self.content.contains_key(path) || self.hardlinks.contains_key(path))
      && !cleared_movable)
      || (self.specials.contains_key(path) && !r.unlinks.contains(path));
    if dir_clashes || non_dir_clashes {
      return Err(Green::window(path, MergeConflictClass::TypeChanged));
    }
    let replacing_symlink = cleared_movable && self.symlinks.contains_key(path);
    if !replacing_symlink && self.changed_last(self.symlink_changed_of(path), path) > base {
      if self.symlinks.get(path).map(String::as_str) == Some(target) {
        return Ok(None);
      }
      return Err(Green::window(path, MergeConflictClass::CreateCreate));
    }
    Ok(Some(Effect::Symlink(path.to_owned(), target.to_owned())))
  }

  /// Whether a `Base` hard link resolving to `home == path` is valid: either `path` is a standing
  /// regular file renamed away (`NodeMoves::pair_one` repoints the link, `A-947` Round-26
  /// `R25-P2`), or `path` is unlinked while a distinct surviving base alias `target != path` keeps
  /// its inode alive (`NodeMoves::hand_one` keeps the inode across `path` and `target`, `A-947`
  /// Round-27 `R26-M3`).
  fn permits_self_home_hardlink(
    &self,
    path: &str,
    target: &str,
    made: Option<&str>,
    (r, renamed_sources): (&Resolved, &BTreeSet<String>),
  ) -> bool {
    if made.is_some() {
      return false;
    }
    let renamed_file_away = renamed_sources.contains(path) && self.content.contains_key(path);
    let unlinked_via_surviving_alias = r.unlinks.contains(path)
      && (self.content.contains_key(path) || self.specials.contains_key(path))
      && target != path
      && !r.unlinks.contains(target)
      && !renamed_sources.contains(target)
      && !r.hardlinks.contains_key(target);
    renamed_file_away || unlinked_via_surviving_alias
  }

  /// Merges a hard link (a differing intervening link is a conflict). The link names a node, never
  /// a path (A-646): its target is the home of the node the work named, the one it makes (`made`),
  /// or the one at the target at the work's base, while that has not changed since
  /// (`Green::node_home`; A-643 refused a target removed after the base). Permits same-increment
  /// replacement of an unlinked/renamed-away non-directory or removed directory (permitting
  /// `home == path` only via [`Self::permits_self_home_hardlink`], `A-947` Round-26 `R25-P2`,
  /// Round-27 `R26-M3`), and never returns `Ok(None)` when the same increment emits
  /// `RemoveHardlink` (`A-947` Round 15 `R14-S3`, Round 19 `R18-P2`).
  fn merge_hardlink(
    &self,
    path: &str,
    base: u64,
    (target, made): (&str, Option<&str>),
    (r, renamed_sources): (&Resolved, &BTreeSet<String>),
  ) -> Result<Option<Effect>, ConflictWindow> {
    let cleared_movable = r.unlinks.contains(path) || renamed_sources.contains(path);
    let dir_clashes = self.dirs.contains_key(path) && !r.rmdirs.contains(path);
    let non_dir_clashes = ((self.content.contains_key(path) || self.symlinks.contains_key(path))
      && !cleared_movable)
      || (self.specials.contains_key(path) && !r.unlinks.contains(path));
    if dir_clashes || non_dir_clashes {
      return Err(Green::window(path, MergeConflictClass::TypeChanged));
    }
    let home = match made {
      Some(home) => home.to_owned(),
      None => self
        .node_home(target, base)
        .map_err(|class| Green::window(path, class))?,
    };
    if home == path && !self.permits_self_home_hardlink(path, target, made, (r, renamed_sources)) {
      return Err(Green::window(path, MergeConflictClass::TypeChanged));
    }
    let replacing_link = cleared_movable && self.hardlinks.contains_key(path);
    if !replacing_link && self.changed_last(self.hardlink_changed_of(path), path) > base {
      if self.hardlinks.get(path) == Some(&home) {
        return Ok(None);
      }
      return Err(Green::window(path, MergeConflictClass::CreateCreate));
    }
    Ok(Some(Effect::Hardlink(
      path.to_owned(),
      home,
      made.is_some(),
    )))
  }

  /// The home now of the node at `path` at version `base`: the file or IPC node a hard link there
  /// names, or the one there, while it has not changed since the base (A-646). A node changed or
  /// removed since, or moved away (its link changed, its file removed), is gone for a work based
  /// before: delete against modify. So is a file or IPC node made at `path` after the base where
  /// none stood (A-676): it is no node the work saw, and only a forged link names it. A path
  /// holding a directory or a symlink is a type change, and a path holding nothing is delete
  /// against modify, whether its node was removed since or none stood there at the base (a link no
  /// work can make: `link(2)` answers `ENOENT`).
  fn node_home(&self, path: &str, base: u64) -> Result<String, MergeConflictClass> {
    if let Some(home) = self.hardlinks.get(path) {
      if self.changed_after(path, base) {
        return Err(MergeConflictClass::DeleteModify);
      }
      return Ok(home.clone());
    }
    if self.content.contains_key(path) || self.specials.contains_key(path) {
      if self.file_removed_since(path, base) || !self.node_stood_at(path, base) {
        return Err(MergeConflictClass::DeleteModify);
      }
      return Ok(path.to_owned());
    }
    if self.dirs.contains_key(path) || self.symlinks.contains_key(path) {
      return Err(MergeConflictClass::TypeChanged);
    }
    Err(MergeConflictClass::DeleteModify)
  }

  /// Whether a file or an IPC node stood at `path` at version `base` ([`Green::node_home`],
  /// A-676), read off the histories by the one history rule and the copies, and never by copying
  /// the file: a file a copy brought after the base stood nowhere then. Exact at and above the fold
  /// floor, as [`Green::special_kind_changed`]'s read of the base is; the service folds only below
  /// the oldest base a live reader names.
  fn node_stood_at(&self, path: &str, base: u64) -> bool {
    self.content_len_at(path, base).is_some() || self.special_at(path, base).is_some()
  }

  /// Merges an xattr set; a differing intervening value for the same `(path, name)` conflicts.
  /// Refuses `DeleteModify` when `r` removes or replaces the standing node at `path` without
  /// establishing a metadata-bearing replacement (`A-947` Round-17 `R16-S5` sibling, Round-18
  /// `R17-P1`), enforces `MetaMeta` on same-kind file-over-file renames (`A-947` Round-19
  /// `R18-P1`), and never returns `Ok(None)` when a replacement drops old metadata via
  /// `CommitPhase::Replaced`.
  fn merge_set_xattr(
    &self,
    path: &str,
    name: &str,
    base: u64,
    value: &[u8],
    (r, renamed_sources): (&Resolved, &BTreeSet<String>),
  ) -> Result<Option<Effect>, ConflictWindow> {
    if let Some(class) = self.metadata_write_refused(path, base, (r, renamed_sources)) {
      return Err(Green::window(path, class));
    }
    let replacing = self.metadata_replaces_standing(path, base, (r, renamed_sources));
    let key = (path.to_owned(), name.to_owned());
    if !replacing && self.changed_last(self.xattr_changed.get(&key), path) > base {
      if self.xattrs.get(path, name).map(Vec::as_slice) == Some(value) {
        return Ok(None);
      }
      return Err(Green::window(path, MergeConflictClass::MetaMeta));
    }
    Ok(Some(Effect::SetXattr(
      path.to_owned(),
      name.to_owned(),
      value.to_vec(),
    )))
  }

  /// Merges an xattr removal.
  fn merge_remove_xattr(
    &self,
    path: &str,
    name: &str,
    base: u64,
    established: bool,
  ) -> Result<Option<Effect>, ConflictWindow> {
    // An attribute removed from a file removed after the work's base was removed from a file that
    // no longer exists (A-631), whatever the file at the path now holds.
    if !established && self.file_removed_since(path, base) {
      return Err(Green::window(path, MergeConflictClass::DeleteModify));
    }
    if self.special_kind_changed(path, base) {
      return Err(Green::window(path, MergeConflictClass::TypeChanged));
    }
    let key = (path.to_owned(), name.to_owned());
    if !self.xattrs.contains_key(path, name) {
      return Ok(None);
    }
    if self.changed_last(self.xattr_changed.get(&key), path) > base {
      return Err(Green::window(path, MergeConflictClass::MetaMeta));
    }
    Ok(Some(Effect::RemoveXattr(path.to_owned(), name.to_owned())))
  }

  /// An IPC creation compares the complete captured metadata, without ever comparing stream
  /// bytes. A different kind is a type conflict; a differing concurrent creation conflicts. A submodule's link moved to
  /// another commit is the same kind with another commit ([`SpecialKind::same_type`](crate::special::SpecialKind::same_type), A-637): accepted, or a
  /// `CreateCreate` conflict when another work moved it since the base. When `unlinked` is set
  /// (`OpKind::Unlink` + `OpKind::Mknod` on the same path, `A-947` Round-35 `R34-M1`), an equal
  /// replacement still emits `Effect::Special` so [`CommitPhase::Set`] recreates the node after
  /// [`CommitPhase::Removed`] unlinks the prior inode.
  fn merge_special(
    &self,
    path: &str,
    base: u64,
    node: SpecialNode,
    unlinked: bool,
  ) -> Result<Option<Effect>, ConflictWindow> {
    if self.content.contains_key(path)
      || self.dirs.contains_key(path)
      || self.symlinks.contains_key(path)
      || self.hardlinks.contains_key(path)
    {
      return Err(Green::window(path, MergeConflictClass::TypeChanged));
    }
    if let Some(current) = self.specials.get(path) {
      if !current.kind.same_type(node.kind) {
        return Err(Green::window(path, MergeConflictClass::TypeChanged));
      }
      if !unlinked && current == &node {
        return Ok(None);
      }
    }
    if self.changed_last(self.special_changed_of(path), path) > base {
      return Err(Green::window(path, MergeConflictClass::CreateCreate));
    }
    Ok(Some(Effect::Special(path.to_owned(), node)))
  }

  /// Whether another hard link naming `home` besides `path` also declares a handed write in `r`
  /// (`A-947` Round 25 `R24-P3`): one removed/replaced node can hand writes to at most one heir,
  /// otherwise `merge_handed` would fork a single inode into multiple unlinked files. Checked in
  /// [`Green::content_fits`] under `decide_first`'s existing `Footprint::links_naming(&leaving(r))`
  /// so `judge_computed` stays bit-exact with serial `submit`.
  fn handed_heir_collides(
    &self,
    r: &Resolved,
    base: u64,
    (cleared, renamed_sources): (&BTreeSet<String>, &BTreeSet<String>),
    (path, home): (&str, &str),
  ) -> bool {
    self.links_to.get(home).is_some_and(|links| {
      links.iter().any(|other| {
        other != path
          && r.content.contains_key(other)
          && self.handed_home(r, other, base, (cleared, renamed_sources)) == Some(home)
      })
    })
  }

  /// Whether `path`'s content ops fit the content they edit at the increment's base ([`fits_base`]): a created path
  /// edits nothing, a renamed-into path edits its source (or the file's canonical home on a POSIX no-op same-file
  /// rename, `A-947` Round 20 `R19-P3`), and a link a node passes to with the work's writes edits the node's home
  /// ([`Green::handed_home`], A-669). `cleared` is the paths the work removes itself ([`Resolved::cleared`]).
  fn content_fits(
    &self,
    inc: &Increment,
    r: &Resolved,
    (cleared, renamed_sources): (&BTreeSet<String>, &BTreeSet<String>),
    (path, ops): (&str, &[Op]),
  ) -> bool {
    let dst_cleared =
      r.unlinks.contains(path) || r.rmdirs.contains(path) || renamed_sources.contains(path);
    let edited = match r.renames.get(path) {
      Some(src) if self.is_noop_rename(src, path, dst_cleared, inc.base) => {
        if self.hardlinks.contains_key(path)
          && self.changed_last(self.hardlink_changed_of(path), path) > inc.base
        {
          return false;
        }
        self.file_named(path)
      }
      Some(src) => src.as_str(),
      None => match self.handed_home(r, path, inc.base, (cleared, renamed_sources)) {
        Some(home)
          if self.handed_heir_collides(r, inc.base, (cleared, renamed_sources), (path, home)) =>
        {
          return false;
        }
        Some(home) => home,
        None => path,
      },
    };
    let base_len = if r.creates.contains(path) {
      0
    } else {
      self
        .content_len_at(edited, inc.base)
        .map_or(0, |len| u64::try_from(len).unwrap_or(u64::MAX))
    };
    fits_base(ops, base_len, inc.post().len())
  }

  /// Decides every dimension of an increment, collecting the accepted effects or the conflicts.
  fn decide(&self, inc: &Increment, r: &Resolved) -> Result<Vec<Effect>, Vec<ConflictWindow>> {
    let mut units = position::Units::first();
    self.decide_units(inc, r, &mut units);
    self.note_unit_lists(&units);
    position::verdict(units.into_units().0)
  }

  /// A work's copies and what it does in their trees, one unit (A-586, A-626; `position`): the copied ops that do not
  /// fit what a copy brings, then each copy's verdict, then the copied ops'.
  fn decide_copy_unit(&self, inc: &Increment, r: &Resolved, sink: &mut position::UnitSink<'_>) {
    // Each copy's fix once (A-626 part 2): its copied tree is judged against it, and its effect carries it.
    let fixes = self.copy_fixes(r);
    sink.windows(
      self
        .unfit_copied(inc, (r, &fixes))
        .iter()
        .map(|path| Green::window(path, MergeConflictClass::TypeChanged)),
    );
    self.decide_copies(inc, (r, &fixes), sink.effects, sink.windows);
    self.decide_copied(inc, (r, &fixes), sink.effects, sink.windows);
  }

  /// Whether `path` changed in any dimension after version `base`: its last change in the change index, or the latest
  /// copy above it (A-586), is past it.
  fn changed_after(&self, path: &str, base: u64) -> bool {
    #[cfg(test)]
    scan_tests::count_examined();
    self.changed_last(self.latest_change.get(path), path) > base
  }

  /// Whether removing or replacing the file at `path` would leave its node to a link the work never saw, without writes
  /// the work could not declare there (A-670): a link naming the file now was made or turned to it after `base`, the
  /// increment hands no writes on from it (`homes`), and no link its base had to the file outlives it
  /// ([`Green::links_unseen`]). The work's deriver declares a removed file's writes only at a base link that outlives
  /// the work (A-669); otherwise they go with the node in the work's own volume, while the later link keeps the node
  /// at the head, which the commit hands the head's bytes. The increment cannot say whether the work wrote, so every
  /// such removal is refused, and the work rebased over the link hands its writes on itself.
  fn leaves_to_an_unseen_link(
    &self,
    path: &str,
    base: u64,
    (r, homes): (&Resolved, &BTreeSet<String>),
  ) -> bool {
    self.content.contains_key(path) && !homes.contains(path) && self.links_unseen(path, base, r)
  }

  /// Whether a link naming the file at `path` was made, or turned to it, after version `base`, while no link the base had
  /// to it outlives the increment `r` (one `r` neither removes nor turns elsewhere): a work whose base link outlives it
  /// declares its writes there, or is refused (A-669). Reads the links at `base` ([`Green::links_at`]) only when a link
  /// was gained, since hard links are few and no index by target is kept.
  fn links_unseen(&self, path: &str, base: u64, r: &Resolved) -> bool {
    let gained = self
      .links_to
      .get(path)
      .into_iter()
      .flatten()
      .any(|link| self.changed_last(self.hardlink_changed_of(link), link) > base);
    let outlived = |link: &String| !r.unlinks.contains(link) && !r.hardlinks.contains_key(link);
    gained
      && !self
        .links_at(base)
        .iter()
        .any(|(link, target)| target == path && outlived(link))
  }

  /// The home whose node passes with the work's writes to the head's link `path` (A-669): `path`
  /// is a hard link at the head, the increment declares writes at it and nothing else of it
  /// ([`Resolved::declares_more_than_writes`]), the link's home is NOT moved away by a non-no-op
  /// rename (`!renamed_sources.contains(home)`), and the increment removes the home or overwrites
  /// it with a non-no-op rename (`!self.noop_same_file(src, home, base)`, `A-947` Round 15
  /// `R14-B1`, Round 28 `R27-M5`). Only the deriver's hand-over declares writes at a link
  /// (`crate::increment`'s `heirs_of_writes`); any other write at a link stays unfit, as a write
  /// through a hard link is owed.
  fn handed_home(
    &self,
    r: &Resolved,
    path: &str,
    base: u64,
    (cleared, renamed_sources): (&BTreeSet<String>, &BTreeSet<String>),
  ) -> Option<&str> {
    let home = self.hardlinks.get(path)?.as_str();
    if renamed_sources.contains(home) {
      return None;
    }
    let leaves = r.unlinks.contains(home)
      || r
        .renames
        .get(home)
        .is_some_and(|src| src != home && !self.noop_same_file(src, home, base));
    (!r.declares_more_than_writes(path, cleared) && leaves).then_some(home)
  }

  /// A node handed on with the work's writes (A-669; A-646's decision): the work wrote to the file `home`, then removed
  /// it or renamed another file onto it, while the head's link `heir` named its node, and the deriver declared the writes
  /// at `heir`, where the node stands at the seal. The link becomes the node's home as a removed home hands its node on
  /// ([`Green::hand_over`]), holding its bytes, mode and attributes, but the bytes are the node's as the work left them:
  /// the home's with the writes, never the home's alone. The other links follow it ([`Green::node_moves`]: the home is a
  /// copy's source, removed). A home a rename replaces is removed here; an unlink removes its own. A link or a home
  /// changed after the work's base is delete against modify, as the removal of either is. Until A-669 the deriver dropped
  /// the writes with the file, and the commit handed the link the head's bytes: the work was accepted without them.
  fn merge_handed(
    &self,
    (heir, ops): (&str, &[Op]),
    (home, unlinked): (&str, bool),
    (base, post_state): (u64, crate::named::Post<'_>),
  ) -> Result<Vec<Effect>, ConflictWindow> {
    let link_changed = self.changed_last(self.hardlink_changed_of(heir), heir) > base;
    if link_changed || self.changed_after(home, base) {
      return Err(Green::window(heir, MergeConflictClass::DeleteModify));
    }
    let edits = self.edits_after_rename((heir, ops), base, home)?;
    let bytes = apply(
      self.head_bytes(home).unwrap_or_default(),
      &edits,
      post_state,
    );
    let whole = vec![insert_whole(u64::try_from(bytes.len()).unwrap_or(u64::MAX))];
    let mut handed = vec![
      Effect::SetContent(
        heir.to_owned(),
        Some(bytes),
        whole,
        ContentSource::Copied(home.to_owned(), edits),
      ),
      Effect::RemoveHardlink(heir.to_owned()),
    ];
    if let Some(mode) = self.modes.get(home) {
      handed.push(Effect::Mode(heir.to_owned(), *mode));
    }
    for (name, value) in self.xattrs.of(home) {
      handed.push(Effect::SetXattr(heir.to_owned(), name, value.clone()));
    }
    if !unlinked {
      handed.push(Effect::RemoveContent(home.to_owned()));
    }
    Ok(handed)
  }

  /// Keep the superseded IPC value for pinned readers before setting the new value.
  fn commit_special(&mut self, path: String, node: SpecialNode, version: u64) {
    self.mark_special(&path);
    let at = self.seed_of(&self.special_history, &path, &path, version);
    seed(
      &mut self.special_history,
      &path,
      held(self.specials.get(&path)),
      at,
    );
    if self.specials.insert(&path, node).is_some() {
      self.special_history_bytes = self
        .special_history_bytes
        .saturating_add(SPECIAL_NODE_BYTES);
    }
    self.aside.special(path.clone(), version);
    push_versioned(
      self.special_history.entry(path).or_default(),
      version,
      Some(node),
    );
  }

  /// Removes the live IPC inode while retaining its historical value, leaving metadata drop to
  /// [`CommitPhase::Replaced`] / [`CommitPhase::Emptied`] (or [`Self::remove_special`]).
  fn remove_special_now(&mut self, path: String, version: u64) {
    self.aside.removed(path.clone(), version);
    self.mark_special(&path);
    let at = self.seed_of(&self.special_history, &path, &path, version);
    seed(
      &mut self.special_history,
      &path,
      held(self.specials.get(&path)),
      at,
    );
    if self.specials.remove(&path).is_some() {
      self.special_history_bytes = self
        .special_history_bytes
        .saturating_add(SPECIAL_NODE_BYTES);
    }
    self.aside.special(path.clone(), version);
    push_versioned(self.special_history.entry(path).or_default(), version, None);
  }

  /// Remove the live inode and its metadata while retaining their historical values.
  fn remove_special(&mut self, path: String, version: u64) {
    self.drop_metadata(&path, version);
    self.remove_special_now(path, version);
  }

  /// Removes `path`'s mode and attributes, keeping their values in the history and marking what the identity and the
  /// verdict read: what a removed special node's metadata does (`remove_special`), since A-618 a removed file's,
  /// directory's and link's once nothing stands at the path, and a replaced tree's (A-626).
  fn drop_metadata(&mut self, path: &str, version: u64) {
    let owned = path.to_owned();
    self.mark_mode(path);
    let at = self.seed_of(&self.mode_history, &owned, path, version);
    seed(
      &mut self.mode_history,
      &owned,
      held(self.modes.get(path)),
      at,
    );
    if self.modes.remove(path).is_some() {
      self
        .identity_aside
        .dirty(IdentityKey::Mode(path.to_owned()));
      self.aside.mode(path.to_owned(), version);
      push_versioned(
        self.mode_history.entry(path.to_owned()).or_default(),
        version,
        None,
      );
    }
    let attributes: Vec<(String, Vec<u8>)> = self
      .xattrs
      .of(path)
      .map(|(name, value)| (name, value.clone()))
      .collect();
    for (name, value) in attributes {
      self.xattrs.remove(path, &name);
      let key = (path.to_owned(), name);
      self.mark_xattr(&key);
      let at = self.seed_of(&self.xattr_history, &key, path, version);
      seed(&mut self.xattr_history, &key, Some(Some(value)), at);
      self
        .identity_aside
        .dirty(IdentityKey::Xattr(key.0.clone(), key.1.clone()));
      self.aside.xattr(key.clone(), version);
      push_versioned(self.xattr_history.entry(key).or_default(), version, None);
    }
  }

  /// The [`Seed`] of a change at `version` to `key` of `history`, on `path`: the version the key's held value dates
  /// from, where its history does not hold it already (A-534's one history rule, A-586's copies).
  fn seed_of<K: Ord, T: Recorded>(
    &self,
    history: &BTreeMap<K, Vec<(u64, T)>>,
    key: &K,
    path: &str,
    version: u64,
  ) -> Seed {
    Seed {
      since: self.seed_since(path, last_entry(history.get(key), version), version),
      version,
    }
  }

  /// Applies the accepted effects, committing version `version`: the copies first (`commit_copies`, A-586 and A-626),
  /// so what the version does to a copied tree lands on what the copy brought, then every other effect, the content's
  /// removals and sets last.
  /// Notes every unlent named file a commit of `effects` reads (`crate::unlent`, A-760 (b) 4d), with no byte read: each
  /// file [`Green::make_mapped`] makes over the head's bytes, all but those a named run makes whole. What a verdict's
  /// judge checks before it is held, so a commit never makes a file over a text the green did not hold.
  fn commit_reads(&self, effects: &[Effect], post: crate::named::Post<'_>) {
    let wholes = alone(self.sole_runs(effects, post));
    for (place, effect) in effects.iter().enumerate() {
      self.note_unlent_read((place, effect), &wholes);
    }
  }

  /// [`Green::commit_reads`]'s each effect: notes the unlent named file its making reads, unless a run makes it whole.
  fn note_unlent_read(&self, (place, effect): (usize, &Effect), wholes: &[(usize, usize)]) {
    if let Effect::SetContent(path, None, ops, ContentSource::Mapped | ContentSource::Copied(..)) =
      effect
      && !holds_place(wholes, place)
      && let Some(Content::Named(identity)) = self.content.get(path)
      && keeps_base(identity.len, ops)
    {
      crate::unlent::note(identity);
    }
  }

  /// Makes each file a verdict left unmade ([`Effect::SetContent`] with no bytes, `ContentSource::Mapped`): the head's
  /// file with the mapped ops applied, its added bytes from `post_state`. Called first by a commit and a rebase's
  /// restatement, at the head the verdict judged (a held verdict commits only there, [`Green::commit_judged`]), so the
  /// file is the one the verdict would have made. Making it in the verdict built every clean path's new file before the
  /// verdict was known: 91 of 283 engine samples of W1's owner at 3,000 clients were that `apply` (perf, 2026-11-11), and
  /// 82% of those verdicts conflicted.
  fn make_mapped(
    &self,
    effects: &mut [Effect],
    post_state: crate::named::Post<'_>,
    wholes: &[(usize, usize)],
  ) {
    for (place, effect) in effects.iter_mut().enumerate() {
      self.make_mapped_one((place, effect), post_state, wholes);
    }
  }

  /// [`Green::make_mapped`]'s each effect: its file made, unless a run makes it whole or it is made already.
  fn make_mapped_one(
    &self,
    (place, effect): (usize, &mut Effect),
    post_state: crate::named::Post<'_>,
    wholes: &[(usize, usize)],
  ) {
    if holds_place(wholes, place) {
      return;
    }
    if let Effect::SetContent(path, bytes @ None, ops, source) = effect {
      let made = match source {
        // A created file is its declared ops over nothing (made lazily, `Green::merge_create`).
        ContentSource::Created(declared) => apply(&[], declared, post_state),
        // A named base the ops replace whole is made over with its length alone; any other unlent one reads as none,
        // noted: the verdict is refused (`crate::unlent`).
        ContentSource::Mapped | ContentSource::Copied(..) => {
          match self.content.get(path.as_str()) {
            Some(Content::Named(identity)) if !keeps_base(identity.len, ops) => {
              apply_over((&[], identity.len), ops, post_state)
            }
            _ => apply(self.head_bytes(path).unwrap_or_default(), ops, post_state),
          }
        }
      };
      *bytes = Some(made);
      self
        .mapped_files_made
        .set(self.mapped_files_made.get().saturating_add(1));
    }
  }

  /// Publishes an ended commit run of increment `id` (A-752 part 3c U1): its identity marks, last changes and staged
  /// content deltas moved in, then its head moved to its version and the increment accepted as it, both last, so no
  /// reader at the head saw any of it before. Its version.
  fn publish_run(&mut self, run: &mut CommitRun, id: [u8; 32]) -> u64 {
    // Each earlier entry its paths' change made no longer their last: a seek in that version's sorted list (A-752 part
    // 3c U3).
    for (earlier, path) in core::mem::take(&mut run.unmarked) {
      if let Some(entries) = self.changes.get_mut(&earlier)
        && let Ok(at) = entries.binary_search_by(|entry| entry.path.as_str().cmp(&path))
        && let Some(entry) = entries.get_mut(at)
      {
        entry.last = false;
      }
    }
    core::mem::take(&mut self.identity_aside).publish_into((
      &mut self.identity_dirty,
      &mut self.identity_out,
      &mut self.identity,
    ));
    core::mem::take(&mut self.aside).publish_into(&mut self.path_versions, &mut self.xattr_changed);
    for (path, ops) in core::mem::take(&mut run.staged_deltas) {
      self
        .path_deltas
        .entry(path)
        .or_default()
        .record(run.version, ops);
    }
    self.head_version = run.version;
    self.accepted.insert(id, run.version);
    run.version
  }

  /// Notes, while a verdict is staged, where `path`'s mode history stood before the stage first touched it (A-752 part
  /// 3c U1): what a refusal truncates it back to.
  fn mark_mode(&mut self, path: &str) {
    if let Some(marks) = self.stage_marks.as_mut() {
      staging::note(&mut marks.modes, &self.mode_history, path.to_owned());
    }
  }

  /// Takes `run` on an effect, a staged removal or a staged file at a time, at least one, until `spent` says its caller's
  /// slice is spent: whether it has ended (its head version waiting for [`Green::publish_run`]).
  fn commit_step(&mut self, run: &mut CommitRun, spent: &mut dyn FnMut() -> bool) -> bool {
    loop {
      match run.phase {
        // Same-increment cross-kind replacements drop old metadata before new metadata applies.
        CommitPhase::Replaced => self.replaced_one(run),
        // The effects' places are where the verdict put them: the node moves and links are added after every one.
        CommitPhase::Effects => match run.effects.next() {
          Some(effect) => {
            let place = run.place;
            run.place = place.saturating_add(1);
            let name = run
              .names
              .binary_search_by_key(&place, |(named, _)| *named)
              .ok()
              .and_then(|at| run.names.get(at))
              .map(|(_, identity)| *identity);
            if let Some(slot) = run.changed.slot_of.get(place).copied()
              && let Some(path) = run
                .changed
                .paths
                .get_mut(usize::try_from(slot).unwrap_or(usize::MAX))
            {
              *path = effect.path().to_owned();
              self.commit_paths_made = self.commit_paths_made.saturating_add(1);
            }
            let post_effect = place >= run.post_effects_at;
            self.stage_effect(effect, (run.version, post_effect), &mut run.staged, name);
          }
          None => {
            // The files and links removed in the order they were staged.
            run.staged.removed.reverse();
            run.phase = CommitPhase::Removed;
          }
        },
        CommitPhase::Removed => match run.staged.removed.pop() {
          Some(removal) => self.apply_staged_removal(removal, run.version),
          None => {
            // The files and links are set in the order they were staged.
            run.staged.set.reverse();
            run.phase = CommitPhase::Set;
          }
        },
        CommitPhase::Set => match run.staged.set.pop() {
          Some(write) => self.apply_staged_write(write, run.version, &mut run.staged_deltas),
          None => {
            // The paths emptied in the order they were staged.
            run.staged.emptied.reverse();
            run.phase = CommitPhase::Emptied;
          }
        },
        CommitPhase::Emptied => self.emptied_one(run),
        CommitPhase::Links => self.links_one(run),
        CommitPhase::Changes => {
          if self.change_one(run) {
            return true;
          }
        }
        CommitPhase::Ended => return true,
      }
      if spent() {
        return false;
      }
    }
  }

  /// Drops old mode and attributes on the next same-increment cross-kind replacement path, one
  /// path per cooperative unit, before [`CommitPhase::Effects`] applies the replacement node's
  /// metadata effects so old metadata never leaks onto the new kind.
  fn replaced_one(&mut self, run: &mut CommitRun) {
    if let Some(path) = run.replaced.pop() {
      self.drop_metadata(&path, run.version);
    }
    if run.replaced.is_empty() {
      run.phase = CommitPhase::Effects;
    }
  }

  /// A commit's end, a unit a step (A-920 piece 1b: 6.6 ms whole at 9,000 files, debug): a path emptied takes its mode
  /// and attributes with it once nothing stands there. A file, a directory or a link this version removed takes them
  /// once nothing stands at its path (a rename onto the path in the same version keeps them; a fresh Create drops them
  /// in CommitPhase::Replaced), as a special's do:
  /// they are the inode's, so a path made again later starts without them (A-618; a file a client deleted and pushed
  /// again kept the deleted one's mode 0755). Once every one is, the head version advances and its changes are recorded.
  fn emptied_one(&mut self, run: &mut CommitRun) {
    match run.staged.emptied.pop() {
      Some(path) => {
        if !self.holds(&path) {
          self.drop_metadata(&path, run.version);
        }
      }
      // The version's deltas and head wait for the commit's publish, which moves the head last ([`Green::publish_run`]).
      None => run.phase = CommitPhase::Links,
    }
  }

  /// The hard links naming the next changed path where it was a special, a path a unit: changed with it. Once every
  /// changed path is looked at, they join the changed paths, and their recording begins.
  fn links_one(&mut self, run: &mut CommitRun) {
    let changed = &mut run.changed;
    let [paths, copied, _] = &mut changed.at;
    let path = match changed.paths.get(*paths) {
      Some(path) => {
        *paths = paths.saturating_add(1);
        path
      }
      None => match changed.copied.get(*copied) {
        Some(path) => {
          *copied = copied.saturating_add(1);
          path
        }
        None => {
          // Every changed path looked at: the links found join them, in path order, each once.
          changed.links.sort_unstable();
          changed.links.dedup();
          changed.at = [0; 3];
          run.phase = CommitPhase::Changes;
          return;
        }
      },
    };
    if self.was_special(path) {
      changed
        .links
        .extend(self.links_to.get(path).into_iter().flatten().cloned());
    }
  }

  /// The next changed path recorded as changed at the commit's version, a path a unit: the path's last change, its
  /// earlier version's entry no longer the last, its bytes charged. Once every one is, the version's list kept (none
  /// for a version that changed nothing): whether the commit ended.
  fn change_one(&mut self, run: &mut CommitRun) -> bool {
    let version = run.version;
    // The next changed path not the last one recorded: a path both an effect and a copy, or a link, change is one entry.
    let next = loop {
      match run.changed.take_next() {
        Some(path) if run.entries.last().is_some_and(|entry| entry.path == path) => {}
        next => break next,
      }
    };
    let Some(path) = next else {
      if !run.entries.is_empty() {
        self
          .changes
          .insert(version, core::mem::take(&mut run.entries));
      }
      run.phase = CommitPhase::Ended;
      return true;
    };
    let bytes = change_bytes(&path);
    match self.latest_change.insert(path.clone(), version) {
      None => self.changes_bytes = self.changes_bytes.saturating_add(bytes),
      // The earlier version's entry is no longer the path's last, marked so at the publish ([`Green::publish_run`]).
      Some(earlier) => run.unmarked.push((earlier, path.clone())),
    }
    self.changes_bytes = self.changes_bytes.saturating_add(bytes);
    let index = u32::try_from(run.entries.len()).unwrap_or(u32::MAX);
    run.entries.push(ChangeEntry {
      index,
      path,
      last: true,
    });
    false
  }

  /// The effects a version's node moves add to it (A-646: a hard link names its node, never a
  /// path). A node is its home, the one path holding its content or IPC node, and the hard links
  /// naming it there. When the version removes or replaces a home while links still name its node,
  /// the least surviving link becomes the home: it takes the node's content or IPC node, mode and
  /// attributes, and every other surviving link names it there. When the version renames a home,
  /// its links name the new home. Derived from the head and the version's own effects, so a replay
  /// derives the same; never recorded, since they are the node model's consequence, not a work's
  /// operation, and a rebase's journal restates only the work's (`Green::rebased_from`), while its
  /// changes show the files the moves leave ([`Green::heirs_of`], A-677).
  fn node_moves(&self, effects: &[Effect]) -> Vec<Effect> {
    // One walk, the commit's: run to its end here ([`node_moves::NodeMoves`], a unit a step in a commit's beginning).
    let mut finding = node_moves::NodeMoves::default();
    while !finding.step(self, effects) {}
    finding.into_moves()
  }

  /// The files a version's node moves leave at the links its removed or replaced homes hand their
  /// nodes to ([`Green::node_moves`], [`Green::hand_over`]): each heir with the node's bytes, as the
  /// commit makes them (A-669's rule: the link takes the node as the version leaves it). A rebase's
  /// changes hold them so the work reads the link the submit would keep, while its journal holds
  /// none, since a volume's link names the node already (A-677).
  fn heirs_of(&self, effects: &[Effect]) -> Vec<(String, Option<Vec<u8>>)> {
    self
      .node_moves(effects)
      .into_iter()
      .filter_map(|moved| match moved {
        Effect::SetContent(heir, bytes, ..) => Some((heir, Some(bytes.unwrap_or_default()))),
        _ => None,
      })
      .collect()
  }

  /// Hands the node at `home`, which the version removes or replaces, to the least of the links
  /// that survive it: that link becomes the node's home, holding its content or IPC node, its mode
  /// and its attributes, and the other links name it there (A-646). Nothing when no link survives:
  /// the node goes with its home.
  fn hand_over(&self, home: &str, survivors: BTreeSet<&str>, moves: &mut Vec<Effect>) {
    let mut survivors = survivors.into_iter();
    let Some(heir) = survivors.next() else {
      return;
    };
    let heir_path = heir.to_owned();
    // A file held by its object's name alone is never a node's home here: only a Subversion green holds one, and
    // Subversion has no hard links; such a home's heir reads it where its bytes are held.
    if let Some(bytes) = self.head_bytes(home) {
      let whole = insert_whole(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
      moves.push(Effect::SetContent(
        heir_path.clone(),
        Some(bytes.to_vec()),
        vec![whole],
        ContentSource::Copied(home.to_owned(), Vec::new()),
      ));
    } else if let Some(node) = self.specials.get(home) {
      moves.push(Effect::Special(heir_path.clone(), *node));
    }
    moves.push(Effect::RemoveHardlink(heir_path.clone()));
    if let Some(mode) = self.modes.get(home) {
      moves.push(Effect::Mode(heir_path.clone(), *mode));
    }
    for (name, value) in self.xattrs.of(home) {
      moves.push(Effect::SetXattr(heir_path.clone(), name, value.clone()));
    }
    for link in survivors {
      moves.push(Effect::Hardlink(link.to_owned(), heir_path.clone(), false));
    }
  }

  /// Stages file, symlink, and hardlink removals/writes into [`Staged`] so all removals run in
  /// [`CommitPhase::Removed`] strictly before writes in [`CommitPhase::Set`] (`A-947` Round 19
  /// `R18-P3`), delegating every other effect to [`Self::apply_effect`].
  fn stage_effect(
    &mut self,
    effect: Effect,
    (version, post_effect): (u64, bool),
    staged: &mut Staged,
    name: Option<crate::named::Identity>,
  ) {
    match effect {
      Effect::SetContent(path, bytes, ops, source) => {
        self.mark_dirty(IdentityKey::File(path.clone()));
        staged.set.push(StagedWrite::File(StagedFile {
          path,
          bytes: bytes.unwrap_or_default(),
          ops,
          renamed: matches!(source, ContentSource::Copied(..)),
          name,
        }));
      }
      Effect::RemoveContent(path) => {
        self.mark_dirty(IdentityKey::File(path.clone()));
        staged.emptied.push(path.clone());
        staged.removed.push(StagedRemoval::Content(path));
      }
      Effect::Symlink(path, target) => {
        self.mark_dirty(IdentityKey::Symlink(path.clone()));
        staged.set.push(StagedWrite::Symlink(path, target));
      }
      Effect::RemoveSymlink(path) => {
        self.mark_dirty(IdentityKey::Symlink(path.clone()));
        staged.emptied.push(path.clone());
        staged.removed.push(StagedRemoval::Symlink(path));
      }
      Effect::Hardlink(path, target, made) => {
        self.mark_dirty(IdentityKey::Hardlink(path.clone()));
        staged.set.push(StagedWrite::Hardlink {
          path,
          target,
          made,
          post_effect,
        });
      }
      Effect::RemoveHardlink(path) => {
        self.mark_dirty(IdentityKey::Hardlink(path.clone()));
        staged.emptied.push(path.clone());
        if post_effect {
          staged.set.push(StagedWrite::RemoveHardlink(path));
        } else {
          staged.removed.push(StagedRemoval::Hardlink(path));
        }
      }
      Effect::Special(path, node) => {
        self.mark_dirty(IdentityKey::Special(path.clone()));
        staged.set.push(StagedWrite::Special(path, node));
      }
      Effect::RemoveSpecial(path) => {
        self.mark_dirty(IdentityKey::Special(path.clone()));
        staged.emptied.push(path.clone());
        staged.removed.push(StagedRemoval::Special(path));
      }
      other => self.apply_effect(other, version, staged, name),
    }
  }

  /// Applies one staged removal in [`CommitPhase::Removed`] (`A-947` Round 19 `R18-P3`, Round 35
  /// `R34-M1`).
  fn apply_staged_removal(&mut self, removal: StagedRemoval, version: u64) {
    match removal {
      StagedRemoval::Content(path) => self.remove_file_now(&path, version),
      StagedRemoval::Symlink(path) => self.remove_symlink_now(path, version),
      StagedRemoval::Hardlink(path) => self.remove_hardlink_now(path, version),
      StagedRemoval::Special(path) => self.remove_special_now(path, version),
    }
  }

  /// Applies one staged file, symlink, hardlink, or special write in [`CommitPhase::Set`]
  /// (`A-947` Round 19 `R18-P3`, Round 35 `R34-M1`).
  fn apply_staged_write(
    &mut self,
    write: StagedWrite,
    version: u64,
    staged_deltas: &mut Vec<(String, Vec<Op>)>,
  ) {
    match write {
      StagedWrite::File(file) => self.set_file(file, version, staged_deltas),
      StagedWrite::Symlink(path, target) => self.set_symlink(path, Some(target), version),
      StagedWrite::Hardlink {
        path,
        target,
        made,
        post_effect,
      } => {
        // Direct work retargeting over an existing hardlink (to another target or a `Made` node)
        // replaces the prior link binding just like `Unlink + Link`, recording `file_removed` so
        // stale-base renames from `path` conflict `RenameRename` (`A-947` Round 22 `R21-P4`),
        // whereas derived `post_effect` repoints preserve the existing inode binding (`A-646`).
        if !post_effect
          && self
            .hardlinks
            .get(&path)
            .is_some_and(|old| made || old != &target)
        {
          self.aside.removed(path.clone(), version);
        }
        self.set_hardlink(path, Some(target), version);
      }
      StagedWrite::RemoveHardlink(path) => self.remove_hardlink_now(path, version),
      StagedWrite::Special(path, node) => self.commit_special(path, node, version),
    }
  }

  /// Removes a symlink at `path` in `version`, recording the removal aside and in symlink history.
  fn remove_symlink_now(&mut self, path: String, version: u64) {
    self.aside.removed(path.clone(), version);
    self.set_symlink(path, None, version);
  }

  /// Removes a hard link at `path` in `version`, recording the removal aside and in hardlink history.
  fn remove_hardlink_now(&mut self, path: String, version: u64) {
    self.aside.removed(path.clone(), version);
    self.set_hardlink(path, None, version);
  }

  /// Applies one accepted effect immediately at `version`, except a file's removal or new bytes
  /// (which stage into `staged`) and a copy (which `commit_copies` applied first). Used by
  /// [`Self::stage_effect`] for non-staged effects and by `copy::clear_tree` for immediate tree
  /// removals (`RemoveDir`/`RemoveSymlink`).
  ///
  /// A file's new bytes are named `name` when they are the whole of that object ([`named_files`]).
  fn apply_effect(
    &mut self,
    effect: Effect,
    version: u64,
    staged: &mut Staged,
    name: Option<crate::named::Identity>,
  ) {
    // Every key an effect touches is marked once; the identity is brought up to date only when it is read (A-202).
    self.mark_dirty(effect.identity_key());
    match effect {
      Effect::Special(path, node) => self.commit_special(path, node, version),
      Effect::RemoveSpecial(path) => self.remove_special(path, version),
      // Every file's bytes are made by now (`Green::make_mapped`, the commit's first step).
      Effect::SetContent(path, bytes, ops, source) => {
        staged.set.push(StagedWrite::File(StagedFile {
          path,
          bytes: bytes.unwrap_or_default(),
          ops,
          renamed: matches!(source, ContentSource::Copied(..)),
          name,
        }));
      }
      Effect::RemoveContent(path) => {
        staged.emptied.push(path.clone());
        staged.removed.push(StagedRemoval::Content(path));
      }
      // Each key's history first records the value it held when its history does not hold it (`seed`: since version
      // 0 by the one history rule, A-534; since a copy, A-586), then its change.
      Effect::MakeDir(path) => {
        let stood = self.dirs.contains_key(&path).then_some(true);
        self.mark_dir(&path);
        let at = self.seed_of(&self.dir_history, &path, &path, version);
        seed(&mut self.dir_history, &path, stood, at);
        self.dirs.insert(&path, ());
        push_versioned(self.dir_history.entry(path).or_default(), version, true);
      }
      Effect::RemoveDir(path) => {
        self.aside.removed(path.clone(), version);
        staged.emptied.push(path.clone());
        let stood = self.dirs.contains_key(&path).then_some(true);
        self.mark_dir(&path);
        let at = self.seed_of(&self.dir_history, &path, &path, version);
        seed(&mut self.dir_history, &path, stood, at);
        self.dirs.remove(&path);
        push_versioned(self.dir_history.entry(path).or_default(), version, false);
      }
      Effect::Mode(path, mode) => {
        self.mark_mode(&path);
        let at = self.seed_of(&self.mode_history, &path, &path, version);
        seed(
          &mut self.mode_history,
          &path,
          held(self.modes.get(&path)),
          at,
        );
        self.modes.insert(&path, mode);
        self.aside.mode(path.clone(), version);
        push_versioned(
          self.mode_history.entry(path).or_default(),
          version,
          Some(mode),
        );
      }
      Effect::Symlink(path, target) => self.set_symlink(path, Some(target), version),
      Effect::RemoveSymlink(path) => {
        staged.emptied.push(path.clone());
        self.remove_symlink_now(path, version);
      }
      Effect::Hardlink(path, target, _) => self.set_hardlink(path, Some(target), version),
      Effect::RemoveHardlink(path) => {
        staged.emptied.push(path.clone());
        self.remove_hardlink_now(path, version);
      }
      Effect::SetXattr(path, name, value) => self.set_xattr((path, name), Some(value), version),
      Effect::RemoveXattr(path, name) => self.set_xattr((path, name), None, version),
      // Applied before every other effect (`commit_copies`), so the effects on its tree land on what it brought.
      Effect::CopyTree { .. } => {}
    }
  }

  /// Sets or removes (`None`) a symbolic link at `version`, its history recording the change.
  fn set_symlink(&mut self, path: String, target: Option<String>, version: u64) {
    self.mark_symlink(&path);
    let at = self.seed_of(&self.symlink_history, &path, &path, version);
    seed(
      &mut self.symlink_history,
      &path,
      held(self.symlinks.get(&path)),
      at,
    );
    match &target {
      Some(target) => {
        self.symlinks.insert(&path, target.clone());
      }
      None => {
        self.symlinks.remove(&path);
      }
    }
    self.aside.symlink(path.clone(), version);
    push_versioned(
      self.symlink_history.entry(path).or_default(),
      version,
      target,
    );
  }

  /// Sets or removes (`None`) a hard link at `version`, the reverse map of links with it and its history recording the
  /// change.
  fn set_hardlink(&mut self, path: String, target: Option<String>, version: u64) {
    self.mark_hardlink(&path);
    let at = self.seed_of(&self.hardlink_history, &path, &path, version);
    seed(
      &mut self.hardlink_history,
      &path,
      held(self.hardlinks.get(&path)),
      at,
    );
    let old = match &target {
      Some(target) => self.hardlinks.insert(&path, target.clone()),
      None => self.hardlinks.remove(&path),
    };
    relink(&mut self.links_to, &path, old.as_deref(), target.as_deref());
    self.aside.hardlink(path.clone(), version);
    push_versioned(
      self.hardlink_history.entry(path).or_default(),
      version,
      target,
    );
  }

  /// Sets or removes (`None`) an attribute at `version`, its history recording the change.
  fn set_xattr(&mut self, key: (String, String), value: Option<Vec<u8>>, version: u64) {
    let before = match &value {
      Some(value) => self.xattrs.insert(&key.0, &key.1, value.clone()),
      None => self.xattrs.remove(&key.0, &key.1),
    }
    .map(Some);
    self.mark_xattr(&key);
    let at = self.seed_of(&self.xattr_history, &key, &key.0, version);
    seed(&mut self.xattr_history, &key, before, at);
    self.aside.xattr(key.clone(), version);
    push_versioned(self.xattr_history.entry(key).or_default(), version, value);
  }

  /// Removes the file at `path` at `version` (a staged removal, or a replaced tree's, A-626): its last value stays in
  /// the history for reconstruction, no longer a current value, so retained and charged (`history_bytes`).
  fn remove_file_now(&mut self, path: &str, version: u64) {
    self.mark_dirty(IdentityKey::File(path.to_owned()));
    self.seed_content(path, version);
    self.content.remove(path);
    self.supersede_latest(path);
    self.set_last_changed(path, version);
    self.aside.removed(path.to_owned(), version);
    self.push_content(path.to_owned(), version, None);
  }

  /// Sets a staged file to its new bytes at `version`, staging its delta into `staged_deltas` for [`Green::publish_run`].
  fn set_file(
    &mut self,
    file: StagedFile,
    version: u64,
    staged_deltas: &mut Vec<(String, Vec<Op>)>,
  ) {
    let StagedFile {
      path,
      bytes,
      ops,
      renamed,
      name,
    } = file;
    // A rename onto a file removes it (A-612); onto a path this commit emptied, the removal is recorded already. A file
    // this version's own copy brought and its increment edited (A-586) was no other file: nothing was removed.
    if renamed && self.content.contains_key(&path) && !self.copied_in(&path, version) {
      self.aside.removed(path.clone(), version);
    }
    // The value this one supersedes stays in the history, sharing every run the new one kept (W2): what the history
    // gains is the bytes the new value added, its piece list, and whatever the old one held that the new one does not,
    // the retention charged to the running totals.
    self.seed_content(&path, version);
    // The file first, so the value names its block (A-728); the value it supersedes marked so before the path's history
    // is re-anchored on that block (A-793).
    // A file made whole of one named object holds it by its name alone (A-760 (b) 4d): its bytes, the run's, let go.
    match name {
      Some(name) => {
        if bytes.capacity() > 0 {
          self.named_buffers_freed = self.named_buffers_freed.saturating_add(1);
        }
        self.content.insert_named(&path, name);
      }
      None => self.content.insert(&path, bytes),
    }
    self.supersede_latest(&path);
    let value = self.content_value(&path, &ops);
    self.set_last_changed(&path, version);
    self.push_content(path.clone(), version, Some(value));
    staged_deltas.push((path, ops));
  }

  /// Whether anything stands at `path`: a file, a directory, a special node, a symbolic link or a hard link.
  fn holds(&self, path: &str) -> bool {
    self.content.contains_key(path)
      || self.dirs.contains_key(path)
      || self.specials.contains_key(path)
      || self.symlinks.contains_key(path)
      || self.hardlinks.contains_key(path)
  }

  /// Each path's last change after the origin in any dimension, read off the histories' last entries.
  fn last_changes_after_origin(&self) -> BTreeMap<String, u64> {
    let mut last: BTreeMap<String, u64> = BTreeMap::new();
    for (path, history) in self.content_history.iter() {
      note_last(&mut last, &path, history.last().map(|(v, _)| *v));
    }
    for (path, history) in &self.special_history {
      note_last(&mut last, path, history.last().map(|(v, _)| *v));
    }
    for (path, history) in &self.dir_history {
      note_last(&mut last, path, history.last().map(|(v, _)| *v));
    }
    for (path, history) in &self.mode_history {
      note_last(&mut last, path, history.last().map(|(v, _)| *v));
    }
    for (path, history) in &self.symlink_history {
      note_last(&mut last, path, history.last().map(|(v, _)| *v));
    }
    for (path, history) in &self.hardlink_history {
      note_last(&mut last, path, history.last().map(|(v, _)| *v));
    }
    for ((path, _), history) in &self.xattr_history {
      note_last(&mut last, path, history.last().map(|(v, _)| *v));
    }
    last
  }

  /// Rebuilds the change index from the histories, each path at its last change after the origin: a green restored
  /// from a checkpoint ([`Green::restore`]) holds one entry a key, at the version its value in effect was set, and a hard
  /// link naming a special is changed when the special last changed, if later. The cost of the restore's own keys.
  fn index_restored_changes(&mut self) {
    let mut last = self.last_changes_after_origin();
    for (alias, target) in self.hardlinks.iter() {
      if self.was_special(target)
        && let Some(special) = last.get(target).copied()
      {
        note_last(&mut last, &alias, Some(special));
      }
    }
    let mut by_version: BTreeMap<u64, BTreeSet<String>> = BTreeMap::new();
    for (path, version) in &last {
      by_version.entry(*version).or_default().insert(path.clone());
    }
    // Every key restored is at or below the checkpoint, the restored green's floor: its last change is the one below it.
    self.changes_bytes = last
      .keys()
      .map(|path| change_bytes(path).saturating_mul(RESTORED_INDEX_ENTRIES))
      .sum();
    self.below_floor_last = last.clone();
    self.changes = by_version
      .into_iter()
      .map(|(version, paths)| (version, numbered(paths)))
      .collect();
    self.latest_change = last;
  }

  /// Folds the change index below `floor` (from `previous`, the floor before), as the histories fold, each key keeping
  /// its value in effect at the floor: of a path's entries below the floor only its last stays, the others go, so a span
  /// that starts below the floor and ends at or above it is answered as the folded histories answer it. A version
  /// emptied goes too; an entry keeps its place in its version, so a walk's cursor holds. The cost of the entries the
  /// floor passes.
  #[cfg(test)]
  fn fold_changes_before(&mut self, previous: u64, floor: u64) {
    let passed: Vec<u64> = self
      .changes
      .range(previous..floor)
      .map(|(version, _)| *version)
      .collect();
    for version in passed {
      let paths: Vec<String> = self
        .changes
        .get(&version)
        .map(|entries| entries.iter().map(|entry| entry.path.clone()).collect())
        .unwrap_or_default();
      for path in paths {
        match self.below_floor_last.insert(path.clone(), version) {
          None => self.changes_bytes = self.changes_bytes.saturating_add(change_bytes(&path)),
          Some(earlier) => self.drop_change_entry(earlier, &path),
        }
      }
    }
  }

  /// Drops `path`'s entry at `version` from the change index, and the version when it is left empty.
  fn drop_change_entry(&mut self, version: u64, path: &str) {
    let Some(entries) = self.changes.get_mut(&version) else {
      return;
    };
    if let Ok(at) = entries.binary_search_by(|entry| entry.path.as_str().cmp(path)) {
      entries.remove(at);
      self.changes_bytes = self.changes_bytes.saturating_sub(change_bytes(path));
    }
    if entries.is_empty() {
      self.changes.remove(&version);
    }
  }

  /// The bytes the change index holds (`changes`, `latest_change`), a running total: charged with the histories'
  /// ([`Green::retention_charge`]) and folded under the same budget.
  pub fn changes_bytes(&self) -> usize {
    self.changes_bytes
  }

  /// The change index's bytes, recounted from it: the oracle [`Green::changes_bytes`] is checked against.
  pub fn changes_recounted(&self) -> usize {
    let indexed: usize = self
      .changes
      .values()
      .flatten()
      .map(|entry| &entry.path)
      .chain(self.latest_change.keys())
      .chain(self.below_floor_last.keys())
      .map(|path| change_bytes(path))
      .sum();
    let copies: usize = self
      .copies
      .iter()
      .flat_map(|(dst, records)| {
        records
          .iter()
          .map(move |record| copy::record_bytes(dst, record))
      })
      .sum();
    indexed.saturating_add(copies)
  }

  /// Makes this green owe `push` as its next version, its work not built (P2; [`crate::push::DeferredPush`]): what a
  /// created ref's green starts as. Its content stays its base's, and it answers [`Green::is_materialized`] false until
  /// [`Green::materialize`] commits the build. The version it owes, the one after its head; none, nothing changed, for a
  /// push not based at the head or a green that owes one already.
  pub fn defer(&mut self, push: crate::push::DeferredPush) -> Option<u64> {
    if self.owed.is_some() || push.push().base_version != self.head() {
      return None;
    }
    // It claims the version after the head: a stage standing for it is given up (A-752 part 3c Unit B, B3).
    self.give_up_standing(StageWriter::Defer);
    let version = push.version();
    self.owed = Some(push);
    Some(version)
  }

  /// The version this green has reached: its head, or while it owes a push the owed version and every version recorded
  /// after it ([`Green::defer`], the owed tail). What a holder's replica and a takeover count it at (P2): the version a
  /// green that owes stands for, not its base.
  pub fn reached(&self) -> u64 {
    match &self.owed {
      Some(owed) => owed
        .version()
        .saturating_add(u64::try_from(self.owed_tail.len()).unwrap_or(u64::MAX)),
      None => self.head(),
    }
  }

  /// Whether this green holds its content: false while it owes a push ([`Green::defer`]).
  pub fn is_materialized(&self) -> bool {
    self.owed.is_none()
  }

  /// The push this green owes, if any.
  pub fn deferred(&self) -> Option<&crate::push::DeferredPush> {
    self.owed.as_ref()
  }

  /// The build of the push this green owes within `room` bytes (A-857: the room its repository has as it is built), each
  /// turn under `pace`: drive it with [`crate::push::Building::advance`]
  /// over this green and the push's objects, then give its work to [`Green::materialize`]. None when nothing is owed.
  pub fn materializing(&self, pace: crate::pace::Pace, room: u64) -> Option<crate::push::Building> {
    self.owed.as_ref().map(|owed| owed.building(pace, room))
  }

  /// Commits `built`, the owed push's work, as the owed version, and clears the debt: the green is then the green the
  /// eager create made, its version, files, histories, change index and identity alike, since the work is the same
  /// builder's over the same objects. The versions recorded after it while it was owed are then applied in order
  /// ([`Green::apply_recorded`]). The head it reaches. Refused, nothing applied, when nothing is owed, when `built` is
  /// based elsewhere than the owed push, or when it does not commit as the owed version (a build of another push).
  pub fn materialize(&mut self, built: &Increment) -> Result<u64, Unmaterialized> {
    let owed = self.owed.as_ref().ok_or(Unmaterialized::NothingOwed)?;
    let version = owed.version();
    if built.base != owed.push().base_version || self.head().saturating_add(1) != version {
      return Err(Unmaterialized::OtherWork);
    }
    let judgment = self.judge(built);
    let Judgment::Accepted(held) = judgment else {
      return Err(Unmaterialized::NotAccepted);
    };
    let (committed, _) = self.commit_held(held);
    if committed != version {
      return Err(Unmaterialized::OtherWork);
    }
    self.owed = None;
    // The versions recorded after the owed one, in order, as a replay applies them.
    let mut head = committed;
    for (mut inc, applied) in std::mem::take(&mut self.owed_tail) {
      head = self.apply_recorded(&mut inc, &applied);
    }
    // The verdicts recorded while it owed, on the versions now applied.
    for (version, signature) in std::mem::take(&mut self.owed_signatures) {
      self.record_signature(version, signature);
    }
    Ok(head)
  }

  /// Submits an increment: idempotent by identity, decides every dimension of its ops document, and
  /// commits a new version when all accept, or returns the conflict windows and changes nothing.
  /// An accepted increment's outcome is remembered for good (it is in the chain); a rejected one's
  /// windows are kept in the bounded rejected-result cache, from which a retry is answered while the
  /// entry survives and judged again once it was evicted.
  pub fn submit(&mut self, inc: &Increment) -> Outcome {
    self.submit_resolved(inc).0
  }

  /// [`Green::submit`], and what its verdict resolved the increment to when it committed a new version: what the
  /// durable chain records (`crate::chain_entry`). `None` beside every other outcome, an idempotent accept included,
  /// whose version the chain already holds.
  pub fn submit_resolved(
    &mut self,
    inc: &Increment,
  ) -> (Outcome, Option<Vec<crate::chain_entry::Applied>>) {
    // One verdict for a submit and a push (A-635): judged, then committed at once, at the head it was judged at.
    let judgment = self.judge(inc);
    self.commit_judgment(judgment)
  }

  /// [`Green::submit_resolved`] for a work whose named runs are read (A-760): judged by [`Green::judge_named`], so each
  /// run's buffer is taken from `inc` into the verdict and made its file with no copy, then committed at once. `inc`
  /// keeps its names, its runs' bytes now the green's.
  pub fn submit_named(
    &mut self,
    inc: &mut Increment,
  ) -> (Outcome, Option<Vec<crate::chain_entry::Applied>>) {
    let judgment = self.judge_named(inc);
    self.commit_judgment(judgment)
  }

  /// [`Green::submit_resolved`] for a verdict computed on another copy of this green (A-658 part 3b; A-697 part c: a
  /// holder's replica computed it, and its owner takes it by position): judged by [`Green::judge_computed`], then
  /// committed at once at the head it was judged at, so the outcome and what the chain records equal what
  /// [`Green::submit_resolved`] gives at that head. Refused, typed, nothing judged or applied, as `judge_computed` is.
  pub fn submit_computed(
    &mut self,
    inc: &Increment,
    computed: Computed,
  ) -> Result<(Outcome, Option<Vec<crate::chain_entry::Applied>>), PositionRefused> {
    let judgment = self.judge_computed(inc, computed)?;
    Ok(self.commit_judgment(judgment))
  }

  /// A judgment committed at once where it accepted, as a submit's outcome, with what the chain records of a new
  /// version (`None` beside every other outcome): [`Green::submit_named`]'s second half, for a caller that sizes the
  /// accepted verdict's entry between the two (an import's batch, held to its chains' room; A-895).
  pub fn commit_judgment(
    &mut self,
    judgment: Judgment,
  ) -> (Outcome, Option<Vec<crate::chain_entry::Applied>>) {
    match judgment {
      Judgment::Accepted(judged) => {
        // Nothing to apply: every operation was already at the head (pass two's identical spans, an identical create).
        let identical = judged.effects.is_empty();
        let (version, applied) = self.commit_held(judged);
        let outcome = if identical {
          Outcome::Identical { version }
        } else {
          Outcome::Accepted { version }
        };
        (outcome, Some(applied))
      }
      Judgment::AcceptedBefore { version } => (Outcome::Accepted { version }, None),
      Judgment::Conflict { windows } => (Outcome::Conflict { windows }, None),
      Judgment::BaseUnavailable { base, floor } => (Outcome::BaseUnavailable { base, floor }, None),
      Judgment::CopyRefused { path, case } => (Outcome::CopyRefused { path, case }, None),
      Judgment::ContentUnread { identity } => (Outcome::ContentUnread { identity }, None),
    }
  }

  /// The verdict of `inc` at this green's head, computed as a pure function of the versions it is judged over (A-658;
  /// A-645 "Merges computed anywhere, committed by position"): the work's base, the head and every delta between them,
  /// none of which changes once committed, and the work. It changes nothing (no record, no cache, nothing a reader sees;
  /// only its cost counters move), so the green's owner or any copy that holds those versions (a holder's replica,
  /// rebuilt from the chain's entries) computes the same [`Computed`], and moves it to the owner, which commits it by
  /// position. An increment this green accepted before is answered its version. Refused, typed, when this green lacks a
  /// version the work is judged over: its base below the version this green was restored at, or past its head.
  ///
  /// A verdict that reads a file held by its object's name alone with no bytes lent it (A-760 (b) 4d, `crate::unlent`)
  /// is refused [`ComputeRefused::ContentUnread`] naming one such object; [`Green::unlent_reads`] names them all.
  pub fn compute(&self, inc: &Increment) -> Result<Computed, ComputeRefused> {
    let mut computing = self.begin_computing(inc);
    loop {
      if let Some(computed) = self.computing_step(inc, &mut computing, &mut || false) {
        return computed;
      }
    }
  }

  /// The owner's take of a verdict computed anywhere (A-658; A-645 "committed by position"; A-635's rule): answered as a
  /// submit answers (an increment accepted before its version, a conflict the rejected-result cache holds its windows, a
  /// base below the checkpoint unknown), else held at the head for [`Green::commit_judged`]. At the position it was
  /// computed against it stands as computed; when the green has moved, only what the versions since changed is judged
  /// again, the units whose paths the change index names since (`position`), never the whole work; a content edit from
  /// where its ops stood. The verdict held equals the one [`Green::judge`] reaches at the head. Refused, typed, nothing
  /// judged or applied: a verdict for another increment or base, one computed at a head past this green's, or one whose
  /// copy had accepted the increment at a version this green's record does not hold.
  pub fn judge_computed(
    &mut self,
    inc: &Increment,
    computed: Computed,
  ) -> Result<Judgment, PositionRefused> {
    if computed.id != inc.id || computed.base != inc.base {
      return Err(PositionRefused::OtherWork);
    }
    let head = self.head();
    if computed.at > head {
      return Err(PositionRefused::Ahead {
        at: computed.at,
        head,
      });
    }
    if let Reached::Before(version) = computed.reached
      && !self.accepted.contains_key(&inc.id)
    {
      return Err(PositionRefused::NotRecorded { version });
    }
    let mut judgment = self.hold_unlent(inc, computed, true);
    if let Judgment::Accepted(held) = &mut judgment {
      held.read = inc.named.read.copied();
    }
    Ok(judgment)
  }

  /// Like [`Green::judge_computed`], moving `inc.post_state` and `inc.named.read` into the
  /// returned [`Judged`] instead of cloning them (restoring both buffers if unlent reads force
  /// `Judgment::ContentUnread`): avoids cloning a 1 GiB post-state during cooperative sliced
  /// submission (`Green::make_step` -> `Green::commit_judged`).
  pub fn judge_computed_taking(
    &mut self,
    inc: &mut Increment,
    computed: Computed,
  ) -> Result<Judgment, PositionRefused> {
    if computed.id != inc.id || computed.base != inc.base {
      return Err(PositionRefused::OtherWork);
    }
    let head = self.head();
    if computed.at > head {
      return Err(PositionRefused::Ahead {
        at: computed.at,
        head,
      });
    }
    if let Reached::Before(version) = computed.reached
      && !self.accepted.contains_key(&inc.id)
    {
      return Err(PositionRefused::NotRecorded { version });
    }
    let (mut judgment, unlent) = crate::unlent::scope(|| self.hold_computed_taking(inc, computed));
    if let Some(identity) = unlent.first().copied() {
      match judgment {
        Judgment::Conflict { .. } => {
          self.rejected.remove(&inc.id);
        }
        Judgment::Accepted(held) => held.restore_into(inc),
        _ => {}
      }
      return Ok(Judgment::ContentUnread { identity });
    }
    if let Judgment::Accepted(held) = &mut judgment {
      held.read = core::mem::take(&mut inc.named.read);
    }
    Ok(judgment)
  }

  /// [`Green::hold_computed`] moving `inc.post_state` into `Judged` instead of cloning it.
  fn hold_computed_taking(&mut self, inc: &mut Increment, computed: Computed) -> Judgment {
    match self.hold_begin(inc, computed, true) {
      HoldBegun::Judged(answer) => answer,
      HoldBegun::Holding(mut holding) => {
        let windows = core::mem::take(&mut holding.verdict.windows);
        if !windows.is_empty() {
          self.retain_rejected(inc.id, &windows);
          return Judgment::Conflict { windows };
        }
        let effects = core::mem::take(&mut holding.verdict.effects);
        self.commit_reads(&effects, inc.post());
        let applied = holding
          .reached
          .take()
          .unwrap_or_else(|| effects.iter().map(Effect::applied).collect());
        Judgment::Accepted(Judged {
          id: inc.id,
          at: self.head(),
          effects,
          applied,
          post_state: core::mem::take(&mut inc.post_state),
          read: crate::named::Read::default(),
          runs: inc.named.runs.clone(),
          making: Making::default(),
          reads_checked: true,
        })
      }
    }
  }

  /// The units judged again at a later head than the one they were computed at ([`Green::judge_computed`]): the
  /// non-vacuity counter that a moved green judges only what changed since, never a whole work.
  pub fn judged_again(&self) -> u64 {
    self.judged_again
  }

  /// Judges an increment and holds the verdict (A-635): what a submit decides, nothing of it applied to the green but the
  /// rejected-result cache's entry for a conflict, which a submit keeps too. An increment accepted before is answered
  /// its version; a conflict the cache holds, its windows; a base below the checkpoint, or past the head (a version this
  /// green never made), unavailable; anything else is the verdict this green computes at its head ([`Green::compute`],
  /// A-658), held in a [`Judged`] for [`Green::commit_judged`]. The owner judging is the owner computing: one verdict.
  pub fn judge(&mut self, inc: &Increment) -> Judgment {
    let mut judgment = self.judge_held(inc, true);
    if let Judgment::Accepted(held) = &mut judgment {
      held.read = inc.named.read.copied();
    }
    judgment
  }

  /// [`Green::judge`] taking the work's named runs' bytes into the verdict held (A-760), so the commit makes a whole
  /// text's file of its buffer with no copy; [`Green::judge`] copies them, leaving the work as it was.
  pub fn judge_named(&mut self, inc: &mut Increment) -> Judgment {
    let mut judgment = self.judge_held(inc, true);
    if let Judgment::Accepted(held) = &mut judgment {
      held.read = core::mem::take(&mut inc.named.read);
    }
    judgment
  }

  /// [`Green::judge_named`] leaving the check of the reads its commit makes ([`Green::commit_reads`]) to that commit,
  /// which makes it a slice at a time and asks its owner to lend what it meets unlent ([`Green::committing_step`],
  /// [`CommitStep::Lend`]; A-920 piece 3a: 15 ms of a judge of 9,000 files, debug). The verdict is
  /// [`Green::judge_named`]'s; only where its check is made differs.
  pub fn judge_named_reads_later(&mut self, inc: &mut Increment) -> Judgment {
    let mut judgment = self.judge_held(inc, false);
    if let Judgment::Accepted(held) = &mut judgment {
      held.read = core::mem::take(&mut inc.named.read);
    }
    judgment
  }

  /// [`Green::judge`]'s verdict, held without the named runs' bytes, which its callers give it; its commit's reads
  /// checked where `check_reads`.
  fn judge_held(&mut self, inc: &Increment, check_reads: bool) -> Judgment {
    // The cache answers a conflict it holds before anything is judged, unless the same increment was accepted since,
    // which the computation answers first (a submit's order since A-635).
    if !self.accepted.contains_key(&inc.id)
      && let Some(windows) = self.rejected.get(&inc.id)
    {
      return Judgment::Conflict {
        windows: windows.clone(),
      };
    }
    match self.compute(inc) {
      Ok(computed) => self.hold_unlent(inc, computed, check_reads),
      Err(refused) => self.refused_judgment(refused),
    }
  }

  /// The judgment of a verdict this green refused to compute ([`Green::compute`]).
  fn refused_judgment(&self, refused: ComputeRefused) -> Judgment {
    match refused {
      ComputeRefused::BaseUnavailable { base, floor } => Judgment::BaseUnavailable { base, floor },
      // A base past the head names a version this green never made: unknown to it, as one below its checkpoint is,
      // never judged as if the work were based at the head (A-658; it was until 2026-11-19).
      ComputeRefused::BaseAhead { base, .. } => Judgment::BaseUnavailable {
        base,
        floor: self.deltas_from,
      },
      ComputeRefused::CopyRefused { path, case } => Judgment::CopyRefused { path, case },
      ComputeRefused::ContentUnread { identity } => Judgment::ContentUnread { identity },
    }
  }

  /// [`Green::hold_computed`], refused [`Judgment::ContentUnread`] where bringing the verdict to the head or committing
  /// it reads a file held by name alone with no bytes lent it (A-760 (b) 4d, `crate::unlent`): nothing is held or
  /// cached of it, so the owner lends the objects ([`Green::unlent_reads`]) and judges again.
  fn hold_unlent(&mut self, inc: &Increment, computed: Computed, check_reads: bool) -> Judgment {
    let (judgment, unlent) =
      crate::unlent::scope(|| self.hold_computed(inc, computed, check_reads));
    self.unlent_rule(inc, judgment, &unlent)
  }

  /// `judgment`, held over reads of the unlent named blocks `unlent` ([`Green::hold_unlent`]): as it is where none was
  /// read; else [`Judgment::ContentUnread`] naming the least, and a conflict judged so no verdict, its cached windows
  /// let go.
  pub(super) fn unlent_rule(
    &mut self,
    inc: &Increment,
    judgment: Judgment,
    unlent: &BTreeSet<crate::named::Identity>,
  ) -> Judgment {
    match (unlent.first(), judgment) {
      (None, judgment) => judgment,
      (Some(identity), judgment) => {
        // A conflict judged over an unlent text is no verdict: its cached windows go with it.
        if let Judgment::Conflict { .. } = judgment {
          self.rejected.remove(&inc.id);
        }
        Judgment::ContentUnread {
          identity: *identity,
        }
      }
    }
  }

  /// A verdict computed at or before this green's head, held by its owner (A-635, A-658): answered as a submit answers it
  /// (an increment accepted before its version, a conflict the cache holds its windows, a base below the checkpoint
  /// unknown), else brought to the head ([`Green::at_head`]) and held there, a conflict kept in the rejected-result
  /// cache as a submit keeps one. Its commit's reads checked where `check_reads` ([`Green::commit_reads`]).
  fn hold_computed(&mut self, inc: &Increment, computed: Computed, check_reads: bool) -> Judgment {
    match self.hold_begin(inc, computed, check_reads) {
      HoldBegun::Holding(mut holding) => self.hold_end(inc, &mut holding),
      HoldBegun::Judged(answer) => answer,
    }
  }

  /// [`Green::hold_computed`] begun: answered at once where the cache or the green's checkpoint answers it, else the
  /// units brought to the head ([`Green::at_head`]), to be held in a step of their own ([`Green::hold_end`]; A-920 piece
  /// 3g: `position::verdict` 2.26 ms whole at 9,000 files, debug, the judge's last step, before 3l made it the lists).
  pub(super) fn hold_begin(
    &mut self,
    inc: &Increment,
    computed: Computed,
    check_reads: bool,
  ) -> HoldBegun {
    if let Some(version) = self.accepted.get(&inc.id) {
      return HoldBegun::Judged(Judgment::AcceptedBefore { version: *version });
    }
    if let Some(windows) = self.rejected.get(&inc.id) {
      return HoldBegun::Judged(Judgment::Conflict {
        windows: windows.clone(),
      });
    }
    if inc.base < self.deltas_from {
      return HoldBegun::Judged(Judgment::BaseUnavailable {
        base: inc.base,
        floor: self.deltas_from,
      });
    }
    let (units, reached) = match computed.reached {
      Reached::Before(version) => return HoldBegun::Judged(Judgment::AcceptedBefore { version }),
      Reached::Verdict { units, applied, .. } => {
        // Reached at the head, nothing since: its effects are the ones reached, and so what the chain records of them.
        let unchanged = self.since(computed.at, computed.floor).is_nothing();
        let mut units = self.at_head(inc, (computed.at, computed.floor), units);
        mark_made_hardlinks(&mut units.effects, inc);
        (units, unchanged.then_some(applied))
      }
    };
    HoldBegun::Holding(Holding {
      verdict: units,
      reached,
      check_reads,
    })
  }

  /// `holding`'s verdict, its flat lists taken whole (A-920 3l): accepted and held where no unit holds a window (its
  /// commit's reads checked where its judge checks them), else a conflict kept in the rejected-result cache.
  pub(super) fn hold_end(&mut self, inc: &Increment, holding: &mut Holding) -> Judgment {
    let windows = core::mem::take(&mut holding.verdict.windows);
    if !windows.is_empty() {
      self.retain_rejected(inc.id, &windows);
      return Judgment::Conflict { windows };
    }
    let effects = core::mem::take(&mut holding.verdict.effects);
    if holding.check_reads {
      self.commit_reads(&effects, inc.post());
    }
    let applied = holding
      .reached
      .take()
      .unwrap_or_else(|| effects.iter().map(Effect::applied).collect());
    Judgment::Accepted(Judged {
      id: inc.id,
      at: self.head(),
      effects,
      applied,
      post_state: inc.post_state.clone(),
      read: crate::named::Read::default(),
      runs: inc.named.runs.clone(),
      making: Making::default(),
      reads_checked: holding.check_reads,
    })
  }

  /// The units of `inc`'s verdict reached at `at` over the fold floor `floor`, brought to the head (A-658, `position`):
  /// as reached when nothing they read changed since, else with the units the versions since changed judged again.
  fn at_head(
    &mut self,
    inc: &Increment,
    (at, floor): (u64, u64),
    units: position::Verdict,
  ) -> position::Verdict {
    let since = self.since(at, floor);
    if since.is_nothing() {
      return units;
    }
    let resolved = Green::resolve(inc);
    let mut again = position::Units::again(units, since);
    self.decide_units(inc, &resolved, &mut again);
    self.note_unit_lists(&again);
    let (units, judged) = again.into_units();
    self.judged_again = self.judged_again.saturating_add(judged);
    units
  }

  /// What changed in `(at, head]` (A-658, `position`): the paths the change index names there, the copies made among
  /// them, the files whose naming links changed (each changed link's file at `at` and at the head: a link's change is
  /// recorded at the link's own name, A-669 and A-670), and whether a work's copies are judged again (the head moved, or
  /// this green's fold floor is not `floor`). O(the changes since `at`).
  fn since(&self, at: u64, floor: u64) -> position::Since {
    let head = self.head();
    let changed: BTreeSet<String> = self.changed_between(at, head).into_iter().collect();
    let copied = changed
      .iter()
      .filter(|path| {
        self
          .copies
          .get(path.as_str())
          .is_some_and(|records| records.iter().any(|record| record.version > at))
      })
      .cloned()
      .collect();
    let relinked = changed
      .iter()
      .flat_map(|path| {
        [
          self.hardlink_at(path, at),
          self.hardlinks.get(path).cloned(),
        ]
      })
      .flatten()
      .collect();
    let copies = at != head || floor != self.floor();
    position::Since::new(at, (changed, copied), relinked, copies)
  }

  /// The oldest version whose values this green still holds: the version it was restored at, or its fold floor.
  fn floor(&self) -> u64 {
    self.folded_below.max(self.deltas_from)
  }

  /// Commits a held verdict as the version after the head it was judged at (A-635), with what the chain records of it:
  /// refused, nothing applied, once the green has moved since ([`CommitRefused::Moved`]), or while a file it makes over
  /// the head's bytes is held by name with none lent ([`CommitRefused::Unlent`], A-760 (b) 4d).
  pub fn commit_judged(
    &mut self,
    judged: Judged,
  ) -> Result<(u64, Vec<crate::chain_entry::Applied>), CommitRefused> {
    let head = self.head();
    if judged.at != head {
      return Err(CommitRefused::Moved(HeadMoved {
        judged_at: judged.at,
        head,
      }));
    }
    if let Some(identity) = self.commit_unlent(&judged).first() {
      return Err(CommitRefused::Unlent {
        identity: *identity,
      });
    }
    Ok(self.commit_held(judged))
  }

  /// Like [`Green::commit_judged`], borrowing `inc`'s post-state and named-run buffers when a
  /// pre-made verdict's buffers were restored back onto `inc` via [`Judged::restore_buffers_into`]
  /// after [`Green::make_step`] completed (zero clone of a 1 GiB post-state).
  pub fn commit_judged_for(
    &mut self,
    judged: Judged,
    inc: &Increment,
  ) -> Result<(u64, Vec<crate::chain_entry::Applied>), CommitRefused> {
    let head = self.head();
    if judged.at != head {
      return Err(CommitRefused::Moved(HeadMoved {
        judged_at: judged.at,
        head,
      }));
    }
    if let Some(identity) = self.commit_unlent_for(&judged, inc).first() {
      return Err(CommitRefused::Unlent {
        identity: *identity,
      });
    }
    Ok(self.commit_held_with(judged, (&inc.post_state, &inc.named.read)))
  }

  /// Every object a held verdict's commit (or the rest of its making) reads that no block holds the bytes of now
  /// (A-760 (b) 4d): what its owner lends ([`Green::lend`]) before [`Green::commit_judged`] or [`Green::make_step`],
  /// which refuse while any is unlent. Empty for a verdict whose files are made, or that reads no named text.
  pub fn commit_unlent(&self, judged: &Judged) -> BTreeSet<crate::named::Identity> {
    crate::unlent::scope(|| self.commit_reads(&judged.effects, judged.post())).1
  }

  /// Like [`Green::commit_unlent`], falling back to `inc`'s buffers when `judged`'s buffers were
  /// restored back onto `inc` via [`Judged::restore_buffers_into`].
  pub fn commit_unlent_for(
    &self,
    judged: &Judged,
    inc: &Increment,
  ) -> BTreeSet<crate::named::Identity> {
    let post_state = if judged.post_state.is_empty() && !inc.post_state.is_empty() {
      &inc.post_state
    } else {
      &judged.post_state
    };
    let read = if judged.read.is_empty() && !inc.named.read.is_empty() {
      &inc.named.read
    } else {
      &judged.read
    };
    let post = crate::named::Post::of(post_state, read, &judged.runs);
    crate::unlent::scope(|| self.commit_reads(&judged.effects, post)).1
  }

  /// Makes `judged`'s files a copy slice of `slice_bytes` a step (A-760; at least a byte), so its commit copies none:
  /// a file a work splices into, a large text's or any other, is made over as many steps as its bytes take, never in
  /// the commit's one step. Every file but those a named run makes whole is made first, then each whole run's buffer is
  /// moved into its file (no copy), as the commit does. Refused, as its commit is, once the green has moved since the
  /// verdict (the files are made from the head it was judged at), or while a file still to make is held by name with
  /// none lent ([`CommitRefused`]).
  pub fn make_step(&self, judged: &mut Judged, slice_bytes: u64) -> Result<Made, CommitRefused> {
    let head = self.head();
    if judged.at != head {
      return Err(CommitRefused::Moved(HeadMoved {
        judged_at: judged.at,
        head,
      }));
    }
    if let Some(identity) = self.commit_unlent(judged).first() {
      return Err(CommitRefused::Unlent {
        identity: *identity,
      });
    }
    let budget = slice_bytes.max(1);
    let mut copied = 0u64;
    if judged.making.wholes.is_none() {
      let sole = self.sole_runs(&judged.effects, judged.post());
      judged.making.names = Some(named_files(&sole, &judged.runs));
      judged.making.wholes = Some(alone(sole));
    }
    while copied < budget {
      if judged.making.current.is_none() {
        judged.making.current = self.next_to_make(judged).map(Box::new);
      }
      let Some(mut file) = judged.making.current.take() else {
        let wholes = judged.making.wholes.clone().unwrap_or_default();
        let names = judged.making.names.clone().unwrap_or_default();
        move_whole_runs(&mut judged.effects, &judged.read, (&wholes, &names));
        return Ok(Made { done: true, copied });
      };
      copied =
        copied.saturating_add(self.copy_some(judged, &mut file, budget.saturating_sub(copied)));
      if file.segment < file.segments.len() {
        judged.making.current = Some(file);
      } else if let Some(Effect::SetContent(_, bytes @ None, ..)) =
        judged.effects.get_mut(file.place)
      {
        *bytes = Some(file.out);
        self
          .files_made_in_steps
          .set(self.files_made_in_steps.get().saturating_add(1));
      }
    }
    Ok(Made {
      done: false,
      copied,
    })
  }

  /// The next file of `judged` still to make, with its pieces: none once every one is made or is a whole run's.
  fn next_to_make(&self, judged: &mut Judged) -> Option<FileMaking> {
    let wholes = judged.making.wholes.as_deref().unwrap_or_default();
    while let Some(effect) = judged.effects.get(judged.making.next) {
      let place = judged.making.next;
      judged.making.next = place.saturating_add(1);
      if holds_place(wholes, place) {
        continue;
      }
      let Effect::SetContent(path, None, ops, source) = effect else {
        continue;
      };
      let (base_len, ops) = match source {
        ContentSource::Created(declared) => (0, declared.as_slice()),
        ContentSource::Mapped | ContentSource::Copied(..) => {
          (self.content.len_of(path).unwrap_or(0), ops.as_slice())
        }
      };
      let length = usize::try_from(applied_len(base_len, ops)).unwrap_or(0);
      return Some(FileMaking {
        place,
        segments: segments(base_len, ops),
        segment: 0,
        offset: 0,
        out: Vec::with_capacity(length),
      });
    }
    None
  }

  /// Copies at most `budget` bytes more of `file` from its base at the head and `judged`'s post-state: the bytes copied.
  fn copy_some(&self, judged: &Judged, file: &mut FileMaking, budget: u64) -> u64 {
    let base: &[u8] = match judged.effects.get(file.place) {
      Some(Effect::SetContent(_, _, _, ContentSource::Created(_))) | None => &[],
      // An unlent named base reads as none, noted: the verdict is refused (`crate::unlent`).
      Some(effect) => self.head_bytes(effect.path()).unwrap_or_default(),
    };
    let post = judged.post();
    let mut copied = 0u64;
    while copied < budget {
      let Some(segment) = file.segments.get(file.segment).copied() else {
        break;
      };
      let (len, piece) = match segment {
        Segment::Base { start, len } => (len, (true, start)),
        Segment::Post { src, len } => (len, (false, src)),
      };
      let take = len
        .saturating_sub(file.offset)
        .min(budget.saturating_sub(copied));
      let from = piece.1.saturating_add(file.offset);
      if piece.0 {
        let start = usize::try_from(from).unwrap_or(usize::MAX);
        let end = usize::try_from(from.saturating_add(take))
          .unwrap_or(usize::MAX)
          .min(base.len());
        file
          .out
          .extend_from_slice(base.get(start..end).unwrap_or_default());
      } else {
        file.out.extend_from_slice(&post.span(from, take));
      }
      copied = copied.saturating_add(take);
      file.offset = file.offset.saturating_add(take);
      if file.offset >= len {
        file.segment = file.segment.saturating_add(1);
        file.offset = 0;
      }
    }
    copied
  }

  /// The work of committing `judged`, a verdict held at this green's head, as a stage takes it on
  /// ([`Green::begin_committing`]): its files a run makes whole found first where [`Green::make_step`] has not found
  /// them, then each mapped file made, then the commit's effects, removals and files a unit each. Its reads are checked
  /// between, a slice at a time, where its judge did not check them ([`Green::judge_named_reads_later`]).
  pub(crate) fn commit_work(&self, judged: Judged) -> CommitWork {
    self.commit_work_with(judged, None)
  }

  /// [`Green::commit_work`], optionally falling back to restored buffers when `judged`'s own were moved back
  /// onto its increment via [`Judged::restore_buffers_into`].
  pub(crate) fn commit_work_with(
    &self,
    judged: Judged,
    fallback: Option<(&[u8], &crate::named::Read)>,
  ) -> CommitWork {
    let Judged {
      id,
      effects,
      applied,
      post_state,
      read,
      runs,
      making,
      reads_checked,
      ..
    } = judged;
    let effective_post: &[u8] = match fallback {
      Some((inline, _)) if post_state.is_empty() && !inline.is_empty() => inline,
      _ => &post_state,
    };
    let effective_read: &crate::named::Read = match fallback {
      Some((_, fallback_read)) if read.is_empty() && !fallback_read.is_empty() => fallback_read,
      _ => &read,
    };
    // Its files' runs found already ([`Green::make_step`]): its reads checked from there where its judge did not.
    let prep = match (making.wholes, making.names) {
      (Some(wholes), Some(names)) if reads_checked => Prep::Mapped {
        names,
        wholes,
        at: 0,
      },
      (Some(wholes), Some(names)) => Prep::Reads {
        names,
        wholes,
        at: 0,
      },
      _ => Prep::sole(crate::named::Post::of(
        effective_post,
        effective_read,
        &runs,
      )),
    };
    CommitWork {
      run: Run {
        id,
        copies: Vec::new(),
        at: effects.len(),
        effects,
        prep,
        read,
        check_reads: !reads_checked,
        commit: None,
      },
      post_state,
      runs,
      applied,
    }
  }

  /// The files whose bytes are exactly one named run's, each with that run (A-760). Those whose run makes no other file
  /// ([`alone`]) take its buffer, moved, no copy ([`move_whole_runs`]), so a landing holds the text once; every other
  /// file is made by [`Green::make_mapped`], before any buffer moves. Each whose run is its object whole is named for it
  /// ([`named_files`]).
  fn sole_runs(&self, effects: &[Effect], post: crate::named::Post<'_>) -> Vec<(usize, usize)> {
    if post.runs.is_empty() && post.declared.is_empty() {
      return Vec::new();
    }
    // Every run by its place and length, found once: a lookup a file, not a walk of every run (goal 93).
    let places = post.run_places();
    let mut wanted: Vec<(usize, usize)> = Vec::new();
    for (place, effect) in effects.iter().enumerate() {
      if let Some(run) = self.sole_run_of(effect, &places) {
        wanted.push((place, run));
      }
    }
    wanted
  }

  /// The one run `effect` takes whole, where its file is made of that run alone ([`Green::sole_runs`]'s each effect).
  fn sole_run_of(&self, effect: &Effect, places: &BTreeMap<(u64, u64), usize>) -> Option<usize> {
    let Effect::SetContent(path, None, ops, source) = effect else {
      return None;
    };
    let (base_len, ops) = match source {
      ContentSource::Created(declared) => (0, declared.as_slice()),
      ContentSource::Mapped => (self.content.len_of(path).unwrap_or(0), ops.as_slice()),
      ContentSource::Copied(..) => return None,
    };
    sole_run(base_len, ops, places)
  }

  /// Commits an accepted version as its chain entry recorded it, the next version after the head (§4.16, §4.8 recovery;
  /// `crate::chain_entry`): nothing is judged, so what a checkpoint restored of the green below its version does not
  /// matter. The state after it is a function of the entry and the state before: the same effects reach the commit's run
  /// ([`Green::commit_step`]) as reached it live, so the deltas, the histories and every last-changed index come out the same,
  /// and the increment's identity is remembered, so a retry of it is answered its version. Returns the version; an
  /// increment already accepted commits nothing and returns the version it was accepted as.
  pub fn apply_recorded(
    &mut self,
    inc: &mut Increment,
    applied: &[crate::chain_entry::Applied],
  ) -> u64 {
    match self.begin_applying(inc, applied) {
      Begun::Answered(version) => version,
      Begun::Applying(mut run) => loop {
        match self.apply_step(&mut run, inc, applied, &mut || false) {
          ApplyStep::More => {}
          ApplyStep::Done(version) | ApplyStep::Answered(version) => return version,
          // No owner here to lend them: nothing commits, its stage given up, the head answered (its owner applies again
          // once it has).
          ApplyStep::Lend(_) => {
            self.abandon_staging(*run);
            return self.head();
          }
        }
      },
    }
  }

  /// Begins applying `applied` for `inc` as its chain entry records it, a slice at a time ([`Green::apply_step`]); what
  /// [`Green::apply_recorded`] is, run to its end. Answered at once, nothing begun, for a green that owes a push (the
  /// entry kept in order, its version answered), an increment accepted already (its version), or one naming a run not
  /// read yet (the head, nothing committed).
  ///
  /// **Contract.** The run is a stage (A-752 part 3c Unit A): a reader between its steps reads the green as published,
  /// and nothing else may change the green until its end ([`ApplyStep::Done`]), its publish. A run its caller drops
  /// before its end is given up first ([`Green::abandon_staging`]), the green as it was.
  pub fn begin_applying(
    &mut self,
    inc: &mut Increment,
    applied: &[crate::chain_entry::Applied],
  ) -> Begun {
    // With every run read (a landing reads them all before its apply begins) none is unread whatever the plan says, so
    // the plan, a pass over every effect and run (A-920: 4.46 ms of one step at 9,000 files, debug), is made only where
    // one is unread: a replay that did not make it a unit a step first ([`Green::begin_applying_planned`]).
    let reads = if inc.unread().is_some() {
      self.replay_plans = self.replay_plans.saturating_add(1);
      inc.replay_reads(applied)
    } else {
      Vec::new()
    };
    self.begin_applying_planned(inc, applied, &reads)
  }

  /// [`Green::begin_applying`] with the replay's choice of runs made already, `reads` by each run's place
  /// ([`ReplayReads`], a unit a step; a run it does not reach is read): what a recovery's replay begins with, its choice
  /// made once a unit a step and never again here.
  pub fn begin_applying_planned(
    &mut self,
    inc: &mut Increment,
    applied: &[crate::chain_entry::Applied],
    reads: &[bool],
  ) -> Begun {
    // A green that owes a push takes a later recorded version in order, to apply once it is materialized (P2): the
    // version it stands for is answered, so a replay goes on.
    if let Some(owed) = &self.owed {
      let at = u64::try_from(self.owed_tail.len()).unwrap_or(u64::MAX);
      let version = owed.version().saturating_add(at).saturating_add(1);
      self.owed_tail.push((inc.clone(), applied.to_vec()));
      return Begun::Answered(version);
    }
    // An increment already accepted is answered its version and commits nothing, as a submit would: a chain holding one
    // increment twice is corrupt, and its caller sees the version differ from the one the entry was recorded as.
    if let Some(version) = self.accepted.get(&inc.id) {
      return Begun::Answered(*version);
    }
    // A named run not read yet (A-760) is never applied as zeros: nothing commits, and the head answered differs from
    // the version the entry was recorded as, which its caller refuses as it refuses any chain that disagrees. A run the
    // apply names whole, which no op reads, is never read for it (A-887, [`Increment::replay_reads`]).
    if inc.unread_among(reads).is_some() {
      return Begun::Answered(self.head());
    }
    let copies = applied
      .iter()
      .enumerate()
      .filter(|(_, effect)| matches!(effect, crate::chain_entry::Applied::CopyTree { .. }))
      .map(|(place, _)| place)
      .collect();
    let run = Run {
      id: inc.id,
      copies,
      effects: Vec::with_capacity(applied.len()),
      at: 0,
      prep: Prep::Effects,
      read: crate::named::Read::default(),
      check_reads: true,
      commit: None,
    };
    Begun::Applying(Box::new(
      self.begin_stage(staging::Work::Apply(Box::new(run))),
    ))
  }

  /// A unit of a recorded version's apply, at least one, until `spent`: an effect of the entry made, or one of its
  /// commit's ([`Green::commit_step`]); [`ApplyStep::Done`] once its commit ended, its publish left to the stage
  /// ([`Green::apply_step`]).
  pub(crate) fn apply_unit(
    &mut self,
    run: &mut Run,
    inc: &mut Increment,
    applied: &[crate::chain_entry::Applied],
    spent: &mut dyn FnMut() -> bool,
  ) -> ApplyStep {
    let Some(commit) = run.commit.as_mut() else {
      return self.apply_effects_step(run, inc, applied, spent);
    };
    if self.commit_step(commit, spent) {
      ApplyStep::Done(commit.version)
    } else {
      ApplyStep::More
    }
  }

  /// [`Green::apply_step`] before its commit: the entry's effects made one at a time, at least one, until `spent`, each
  /// read the head checked for a text held by name alone with no bytes lent (`crate::unlent`); once every one is made,
  /// its commit begun.
  fn apply_effects_step(
    &mut self,
    run: &mut Run,
    inc: &mut Increment,
    applied: &[crate::chain_entry::Applied],
    spent: &mut dyn FnMut() -> bool,
  ) -> ApplyStep {
    if run.at < applied.len() {
      let copies = copy::EntryCopies::at(applied, &run.copies);
      let (from, made) = (run.at, run.effects.len());
      let ((), unlent) = crate::unlent::scope(|| {
        while let Some(effect) = applied.get(run.at) {
          run
            .effects
            .push(self.effect_of(effect, (inc.post(), &copies)));
          run.at = run.at.saturating_add(1);
          if spent() {
            break;
          }
        }
      });
      if !unlent.is_empty() {
        // The slice undone, to be made again once its texts are lent.
        run.effects.truncate(made);
        run.at = from;
        return ApplyStep::Lend(unlent);
      }
      return ApplyStep::More;
    }
    if let Prep::Effects = run.prep {
      mark_made_hardlinks(&mut run.effects, inc);
      // A file a named run makes whole takes the run's buffer, read for this apply (A-760), with no copy, as a judged
      // verdict's commit does (`Green::commit_held`); every other file is made first, while every buffer is in place.
      run.read = core::mem::take(&mut inc.named.read);
      run.prep = Prep::sole(crate::named::Post::of(
        &inc.post_state,
        &run.read,
        &inc.named.runs,
      ));
    }
    self.prepare_step_with(run, (&inc.post_state, None, &inc.named.runs), spent)
  }

  /// [`Green::apply_step`] once every effect is made: the commit's preparation a phase at a time, each an effect at a
  /// time until `spent` (A-917's owed phases, cut 3: it was one call of 30 ms at 9,000 files, debug): each effect's sole
  /// run, then each one's read of a text held by name alone checked (a slice that meets one undone, and the texts asked
  /// for, [`ApplyStep::Lend`]), then each mapped file made; then the commit begun ([`Green::beginning_some`]).
  fn prepare_step_with(
    &mut self,
    run: &mut Run,
    post: (&[u8], Option<&crate::named::Read>, &crate::named::RunTable),
    spent: &mut dyn FnMut() -> bool,
  ) -> ApplyStep {
    // Whether no unit has run in this step yet: a whole part runs only as a step's first (A-920 3m).
    let mut fresh = true;
    loop {
      let stepped = match run.prep {
        // Begun by its owner ([`Prep::sole`]); never met here.
        Prep::Effects => Some(ApplyStep::More),
        Prep::Places { .. } => Green::places_some(run, post, spent),
        Prep::Sole { .. } => self.sole_some(run, post.2, spent),
        Prep::Alone { .. } => Green::alone_some(run, spent),
        Prep::Reads { .. } => self.reads_some(run, spent),
        Prep::Mapped { .. } => Some(self.mapped_some(run, post, spent)),
        Prep::Moving { .. } => Green::moving_some(run, post.1, spent),
        Prep::Beginning(_) => self.beginning_some(run, post, (fresh, spent)),
      };
      if let Some(stepped) = stepped {
        return stepped;
      }
      fresh = false;
    }
  }

  /// [`Prep::Places`]: the runs' places found, a run a unit, until `spent`: the step where it is spent, none where the
  /// phase ended ([`Green::prepare_step_with`]).
  fn places_some(
    run: &mut Run,
    (post_state, fallback_read, runs): (
      &[u8],
      Option<&crate::named::Read>,
      &crate::named::RunTable,
    ),
    spent: &mut dyn FnMut() -> bool,
  ) -> Option<ApplyStep> {
    let Prep::Places { places, at } = &mut run.prep else {
      return Some(ApplyStep::More);
    };
    let read = fallback_read
      .filter(|read| run.read.is_empty() && !read.is_empty())
      .unwrap_or(&run.read);
    let post = crate::named::Post::of(post_state, read, runs);
    while let Some(place) = post.run_place(*at) {
      places.entry(place).or_insert(*at);
      *at = at.saturating_add(1);
      if post.run_place(*at).is_some() && spent() {
        return Some(ApplyStep::More);
      }
    }
    run.prep = Prep::Sole {
      places: core::mem::take(places),
      sole: Vec::new(),
      files_of: BTreeMap::new(),
      names: Vec::new(),
      at: 0,
    };
    None
  }

  /// [`Prep::Sole`]: each effect's sole run found, a file a unit, each file's name and its run's count of files kept as
  /// found, until `spent`: the step where it is spent, none where the phase ended.
  fn sole_some(
    &self,
    run: &mut Run,
    runs: &crate::named::RunTable,
    spent: &mut dyn FnMut() -> bool,
  ) -> Option<ApplyStep> {
    let Prep::Sole {
      places,
      sole,
      files_of,
      names,
      at,
    } = &mut run.prep
    else {
      return Some(ApplyStep::More);
    };
    while !places.is_empty()
      && let Some(effect) = run.effects.get(*at)
    {
      if let Some(found) = self.sole_run_of(effect, places) {
        note_sole((sole, files_of, names), (*at, found), runs);
      }
      *at = at.saturating_add(1);
      if run.effects.get(*at).is_some() && spent() {
        return Some(ApplyStep::More);
      }
    }
    run.prep = Prep::Alone {
      names: core::mem::take(names),
      sole: core::mem::take(sole),
      files_of: core::mem::take(files_of),
      wholes: Vec::new(),
      at: 0,
    };
    None
  }

  /// [`Prep::Alone`]: the files whose run makes no other kept, a file a unit, until `spent`: the step where it is spent,
  /// none where the phase ended (to its reads' check, or to the mapped files where its judge checked them).
  fn alone_some(run: &mut Run, spent: &mut dyn FnMut() -> bool) -> Option<ApplyStep> {
    let Prep::Alone {
      names,
      sole,
      files_of,
      wholes,
      at,
    } = &mut run.prep
    else {
      return Some(ApplyStep::More);
    };
    while let Some(&(place, found)) = sole.get(*at) {
      if files_of.get(&found) == Some(&1) {
        wholes.push((place, found));
      }
      *at = at.saturating_add(1);
      if sole.get(*at).is_some() && spent() {
        return Some(ApplyStep::More);
      }
    }
    let (names, wholes) = (core::mem::take(names), core::mem::take(wholes));
    run.prep = if run.check_reads {
      Prep::Reads {
        names,
        wholes,
        at: 0,
      }
    } else {
      Prep::Mapped {
        names,
        wholes,
        at: 0,
      }
    };
    None
  }

  /// [`Prep::Reads`]: each effect's read of a text held by name alone checked, until `spent`: the step where it is spent,
  /// the texts to lend where its slice met one unlent (the slice undone), none where the phase ended.
  fn reads_some(&self, run: &mut Run, spent: &mut dyn FnMut() -> bool) -> Option<ApplyStep> {
    let Prep::Reads { names, wholes, at } = &mut run.prep else {
      return Some(ApplyStep::More);
    };
    let from = *at;
    let ((), unlent) =
      crate::unlent::scope(|| self.note_reads_from((&run.effects, at), wholes, spent));
    if !unlent.is_empty() {
      // The slice undone, to be checked again once its texts are lent.
      *at = from;
      return Some(ApplyStep::Lend(unlent));
    }
    if run.effects.get(*at).is_some() {
      return Some(ApplyStep::More);
    }
    run.prep = Prep::Mapped {
      names: core::mem::take(names),
      wholes: core::mem::take(wholes),
      at: 0,
    };
    None
  }

  /// Each effect's read from `at` of a text held by name alone noted ([`Green::note_unlent_read`]), an effect a unit,
  /// until `spent`.
  fn note_reads_from(
    &self,
    (effects, at): (&[Effect], &mut usize),
    wholes: &[(usize, usize)],
    spent: &mut dyn FnMut() -> bool,
  ) {
    while let Some(effect) = effects.get(*at) {
      self.note_unlent_read((*at, effect), wholes);
      *at = at.saturating_add(1);
      if spent() {
        break;
      }
    }
  }

  /// [`Prep::Mapped`]: each mapped file made, a file a unit, until `spent`; once every one is,
  /// the whole runs' buffers moved into their files and the commit begun ([`Green::beginning_some`]).
  fn mapped_some(
    &mut self,
    run: &mut Run,
    (post_state, fallback_read, runs): (
      &[u8],
      Option<&crate::named::Read>,
      &crate::named::RunTable,
    ),
    spent: &mut dyn FnMut() -> bool,
  ) -> ApplyStep {
    let Prep::Mapped { names, wholes, at } = &mut run.prep else {
      return ApplyStep::More;
    };
    let read = fallback_read
      .filter(|read| run.read.is_empty() && !read.is_empty())
      .unwrap_or(&run.read);
    let post = crate::named::Post::of(post_state, read, runs);
    while let Some(effect) = run.effects.get_mut(*at) {
      self.make_mapped_one((*at, effect), post, wholes);
      *at = at.saturating_add(1);
      if run.effects.get(*at).is_some() && spent() {
        return ApplyStep::More;
      }
    }
    let (names, wholes) = (core::mem::take(names), core::mem::take(wholes));
    run.prep = Prep::Moving {
      names,
      wholes,
      at: 0,
    };
    ApplyStep::More
  }

  /// [`Prep::Moving`]: the whole runs' buffers moved into their files, a run a unit, until `spent`; once every one is,
  /// the commit's beginning begun ([`Green::beginning_some`]).
  fn moving_some(
    run: &mut Run,
    fallback_read: Option<&crate::named::Read>,
    spent: &mut dyn FnMut() -> bool,
  ) -> Option<ApplyStep> {
    let Prep::Moving { names, wholes, at } = &mut run.prep else {
      return Some(ApplyStep::More);
    };
    let read = fallback_read
      .filter(|read| run.read.is_empty() && !read.is_empty())
      .unwrap_or(&run.read);
    while let Some(whole) = wholes.get(*at) {
      move_whole_runs(
        &mut run.effects,
        read,
        (core::slice::from_ref(whole), names),
      );
      *at = at.saturating_add(1);
      if wholes.get(*at).is_some() && spent() {
        return Some(ApplyStep::More);
      }
    }
    run.prep = Prep::Beginning(Box::new(Beginning {
      names: core::mem::take(names),
      stage: BeginStage::Remapping(0),
      links: 0,
      moves: None,
      copied: Vec::new(),
      post_effects_at: run.effects.len(),
      order: PathOrder::default(),
    }));
    None
  }

  /// [`Self::beginning_some`]'s node moves. A node moves only to a link that survives its home: where the head names no
  /// link (the map's count, read with no walk) and the version makes none, there is none, and no effect is walked
  /// (A-920: every import's case; a move of 9,000 files walked its 18,000 effects in one unit, 7.99 ms debug, finding
  /// none). Otherwise they are found an effect a unit until `spent` ([`node_moves::NodeMoves`]; main's ruling of
  /// 2026-11-27: a green holding one link anywhere walked every effect in one unit). True once the moves are found and
  /// added to `effects`; false where `spent` ended the step first.
  fn begin_moves(
    &mut self,
    beginning: &mut Beginning,
    effects: &mut Vec<Effect>,
    spent: &mut dyn FnMut() -> bool,
  ) -> bool {
    if beginning.links == 0 && self.links_to.len() == 0 {
      return true;
    }
    let finding = beginning.moves.get_or_insert_with(Box::default);
    let (found, walked) = self.walk_moves(finding, effects, spent);
    self.node_moves_walked = self.node_moves_walked.saturating_add(walked);
    if walked > 0 {
      self.node_moves_units = self.node_moves_units.saturating_add(1);
    }
    if !found {
      return false;
    }
    if let Some(finding) = beginning.moves.take() {
      effects.extend(finding.into_moves());
    }
    true
  }

  /// [`Self::begin_moves`]'s walk, an effect a unit until the moves are found or `spent` ends the step: whether they
  /// were found, and the effects walked.
  fn walk_moves(
    &self,
    finding: &mut node_moves::NodeMoves,
    effects: &[Effect],
    spent: &mut dyn FnMut() -> bool,
  ) -> (bool, u64) {
    let mut walked = 0u64;
    loop {
      if finding.walking() {
        walked = walked.saturating_add(1);
      }
      if finding.step(self, effects) {
        return (true, walked);
      }
      if spent() {
        return (false, walked);
      }
    }
  }

  /// [`BeginStage::Remapping`]: counts link effects and materializes any remaining mapped file,
  /// one effect a unit until `spent`. Returns true when done.
  fn remap_some(
    &self,
    beginning: &mut Beginning,
    effects: &mut [Effect],
    post: crate::named::Post<'_>,
    spent: &mut dyn FnMut() -> bool,
  ) -> bool {
    let BeginStage::Remapping(mut at) = beginning.stage else {
      return true;
    };
    while let Some(effect) = effects.get_mut(at) {
      if matches!(effect, Effect::Hardlink(..) | Effect::RemoveHardlink(_)) {
        beginning.links = beginning.links.saturating_add(1);
      }
      self.make_mapped_one((at, effect), post, &[]);
      at = at.saturating_add(1);
      if effects.get(at).is_some() && spent() {
        beginning.stage = BeginStage::Remapping(at);
        return false;
      }
    }
    true
  }

  /// [`Prep::Beginning`]: the commit begun over the effects, a part a step ([`Beginning`]), until `spent`; a whole part
  /// (the node moves, the copied trees' links, the copies) runs only as a step's first unit (`fresh`). Once the paths are
  /// in order, the commit run made.
  fn beginning_some(
    &mut self,
    run: &mut Run,
    (post_state, fallback_read, runs): (
      &[u8],
      Option<&crate::named::Read>,
      &crate::named::RunTable,
    ),
    (fresh, spent): (bool, &mut dyn FnMut() -> bool),
  ) -> Option<ApplyStep> {
    let Prep::Beginning(beginning) = &mut run.prep else {
      return Some(ApplyStep::More);
    };
    let version = self.head().saturating_add(1);
    let whole = matches!(beginning.stage, BeginStage::Links | BeginStage::Copies);
    if whole && !fresh {
      return Some(ApplyStep::More);
    }
    match beginning.stage {
      BeginStage::Remapping(_) => {
        // Each mapped file from the head the verdict judged, before a copy or a node move changes it.
        let read = fallback_read
          .filter(|read| run.read.is_empty() && !read.is_empty())
          .unwrap_or(&run.read);
        let post = crate::named::Post::of(post_state, read, runs);
        if !self.remap_some(beginning, &mut run.effects, post, spent) {
          return Some(ApplyStep::More);
        }
        beginning.stage = BeginStage::Moves;
      }
      BeginStage::Moves => {
        if !self.begin_moves(beginning, &mut run.effects, &mut *spent) {
          return Some(ApplyStep::More);
        }
        beginning.stage = BeginStage::Links;
      }
      BeginStage::Links => {
        // A copied tree's hard links name the copy's nodes, or nodes of their own (`Green::copy_link_effects`), read from
        // the head before the copies land and applied after them.
        let linked = self.copy_link_effects(&run.effects);
        run.effects.extend(linked);
        beginning.stage = BeginStage::Copies;
      }
      BeginStage::Copies => {
        // The copies' changed paths come as their own set; counted as a tree's (A-920 3m).
        beginning.copied = self
          .commit_copies(&run.effects, version)
          .into_iter()
          .collect();
        let copied = u64::try_from(beginning.copied.len()).unwrap_or(u64::MAX);
        self.commit_tree_paths = self.commit_tree_paths.saturating_add(copied);
        beginning.stage = BeginStage::Runs(0);
      }
      BeginStage::Runs(at) => {
        let mut at = at;
        loop {
          if run.effects.is_empty() || beginning.order.find_run(&run.effects, at) {
            beginning.stage = BeginStage::Merging;
            break;
          }
          at = at.saturating_add(1);
          if spent() {
            beginning.stage = BeginStage::Runs(at);
            return Some(ApplyStep::More);
          }
        }
      }
      BeginStage::Merging => {
        while beginning.order.merge_one(&run.effects) {
          if spent() {
            return Some(ApplyStep::More);
          }
        }
        let Prep::Beginning(begun) = core::mem::replace(&mut run.prep, Prep::Effects) else {
          return Some(ApplyStep::More);
        };
        run.commit = Some(finish_beginning(
          version,
          core::mem::take(&mut run.effects),
          *begun,
        ));
        return Some(ApplyStep::More);
      }
    }
    None
  }

  /// The effects a chain entry records for `inc`, with every read its commit makes of the head checked
  /// ([`Green::commit_reads`]): what [`Green::apply_recorded`] commits.
  fn recorded_effects(
    &self,
    inc: &Increment,
    applied: &[crate::chain_entry::Applied],
  ) -> Vec<Effect> {
    let copies = copy::EntryCopies::of(applied);
    let mut effects: Vec<Effect> = applied
      .iter()
      .map(|effect| self.effect_of(effect, (inc.post(), &copies)))
      .collect();
    mark_made_hardlinks(&mut effects, inc);
    self.commit_reads(&effects, inc.post());
    effects
  }

  /// Every object applying `applied` for `inc` at this head reads that no block holds the bytes of now (A-760 (b) 4d):
  /// what a replay lends ([`Green::lend`]) before [`Green::apply_recorded`] commits the entry, which commits nothing
  /// while any is unlent. Empty for an entry applied already, or one a green owing a push keeps for later.
  pub fn recorded_unlent(
    &self,
    inc: &Increment,
    applied: &[crate::chain_entry::Applied],
  ) -> BTreeSet<crate::named::Identity> {
    if self.owed.is_some()
      || self.accepted.contains_key(&inc.id)
      || inc.unread_among(&inc.replay_reads(applied)).is_some()
    {
      return BTreeSet::new();
    }
    crate::unlent::scope(|| self.recorded_effects(inc, applied)).1
  }

  /// Records how the signature of the submit that committed `version` was judged (signed work, A-321): what the service
  /// does once the version's chain entry is durable, and recovery as it replays the entry. A version past the head is
  /// never committed, so it is not recorded, and its answer is `false`.
  pub fn record_signature(
    &mut self,
    version: u64,
    signature: crate::chain_entry::Signature,
  ) -> bool {
    // A version a green that owes a push stands for (P2): kept until it is made, never lost (an audit fact).
    if self.owed.is_some() && version > self.head() && version <= self.reached() {
      self.owed_signatures.insert(version, signature);
      return true;
    }
    if version == 0 || version > self.head() {
      return false;
    }
    self.signatures.insert(version, signature);
    true
  }

  /// How the signature of the submit that committed `version` was judged, if that submit carried one (A-321).
  pub fn signature(&self, version: u64) -> Option<crate::chain_entry::Signature> {
    self.signatures.get(&version).copied()
  }

  /// Whether committed version `version` changed nothing (A-782: an identical increment's version, [`Outcome::Identical`]),
  /// read from the change index, which holds an entry for every version that changed a path. `None` where that can no
  /// longer be told: version 0 (the origin), a version past the head, or one at or below the floor the index was folded
  /// or restored to, where entries of versions whose paths changed again are gone. One lookup.
  pub fn changed_nothing_at(&self, version: u64) -> Option<bool> {
    if version == 0 || version > self.head() || version <= self.folded_below {
      return None;
    }
    Some(!self.changes.contains_key(&version))
  }

  /// The effect a chain entry's resolved form stands for, its bytes read from the head and the increment's post-state.
  fn effect_of(
    &self,
    applied: &crate::chain_entry::Applied,
    (post_state, copies): (crate::named::Post<'_>, &copy::EntryCopies<'_>),
  ) -> Effect {
    use crate::chain_entry::Applied;
    match applied {
      Applied::Special(path, node) => Effect::Special(path.clone(), *node),
      Applied::RemoveSpecial(path) => Effect::RemoveSpecial(path.clone()),
      // Left unmade: the commit makes it from the head, or moves a named run's buffer into it whole (A-760).
      Applied::Spliced(path, ops) => {
        Effect::SetContent(path.clone(), None, ops.clone(), ContentSource::Mapped)
      }
      Applied::Created(path, declared) => {
        let ops = vec![insert_whole(made_len(0, declared, post_state.len()))];
        Effect::SetContent(
          path.clone(),
          None,
          ops,
          ContentSource::Created(declared.clone()),
        )
      }
      Applied::Copied { dst, from, ops } => {
        // A file a copy brings and the same version edits reads the bytes the copy brings (A-626 part 2).
        // A named source the ops replace whole is made over with its length alone; any other unlent one reads as
        // none, noted: the replay is refused (`Green::recorded_unlent`).
        let brought = copies.source_at(self, dst);
        let bytes = match brought.content(from) {
          Some(Content::Named(identity)) if !keeps_base(identity.len, ops) => {
            apply_over((&[], identity.len), ops, post_state)
          }
          _ => apply(brought.bytes(from).unwrap_or_default(), ops, post_state),
        };
        let whole = vec![insert_whole(bytes.len() as u64)];
        Effect::SetContent(
          dst.clone(),
          Some(bytes),
          whole,
          ContentSource::Copied(from.clone(), ops.clone()),
        )
      }
      Applied::RemoveContent(path) => Effect::RemoveContent(path.clone()),
      Applied::MakeDir(path) => Effect::MakeDir(path.clone()),
      Applied::RemoveDir(path) => Effect::RemoveDir(path.clone()),
      Applied::Mode(path, mode) => Effect::Mode(path.clone(), *mode),
      Applied::Symlink(path, target) => Effect::Symlink(path.clone(), target.clone()),
      Applied::RemoveSymlink(path) => Effect::RemoveSymlink(path.clone()),
      Applied::Hardlink(path, target) => Effect::Hardlink(path.clone(), target.clone(), false),
      Applied::RemoveHardlink(path) => Effect::RemoveHardlink(path.clone()),
      Applied::SetXattr(path, name, value) => {
        Effect::SetXattr(path.clone(), name.clone(), value.clone())
      }
      Applied::RemoveXattr(path, name) => Effect::RemoveXattr(path.clone(), name.clone()),
      Applied::CopyTree {
        dst,
        from,
        version,
        replace,
        fix,
      } => Effect::CopyTree {
        dst: dst.clone(),
        from: from.clone(),
        version: *version,
        replace: *replace,
        fix: fix.clone(),
      },
    }
  }

  /// Keeps a rejected result within the cache's byte budget: entries are evicted oldest-first until
  /// this one fits; one that cannot fit even an empty cache is not retained. Every eviction and every
  /// unretained result is counted (`rejected_evicted`), and the running byte total moves with each.
  fn retain_rejected(&mut self, id: [u8; 32], windows: &[ConflictWindow]) {
    let needed = rejected_entry_bytes(windows);
    if needed > self.rejected_budget {
      self.rejected_evicted = self.rejected_evicted.saturating_add(1);
      return;
    }
    while self.rejected_bytes.saturating_add(needed) > self.rejected_budget {
      let Some(oldest) = self.rejected_order.pop_front() else {
        break;
      };
      if let Some(evicted) = self.rejected.remove(&oldest) {
        self.rejected_bytes = self
          .rejected_bytes
          .saturating_sub(rejected_entry_bytes(&evicted));
        self.rejected_evicted = self.rejected_evicted.saturating_add(1);
      }
    }
    self.rejected.insert(id, windows.to_vec());
    self.rejected_order.push_back(id);
    self.rejected_bytes = self.rejected_bytes.saturating_add(needed);
  }

  /// Sets the rejected-result cache's byte budget (the service derives it from the merge budget of
  /// §4.2), evicting oldest-first whatever no longer fits. Zero keeps no rejected result.
  pub fn set_rejected_budget(&mut self, bytes: usize) {
    self.rejected_budget = bytes;
    while self.rejected_bytes > self.rejected_budget {
      let Some(oldest) = self.rejected_order.pop_front() else {
        break;
      };
      if let Some(evicted) = self.rejected.remove(&oldest) {
        self.rejected_bytes = self
          .rejected_bytes
          .saturating_sub(rejected_entry_bytes(&evicted));
        self.rejected_evicted = self.rejected_evicted.saturating_add(1);
      }
    }
  }

  /// Drops one rejected result from the cache (the service does this when the shard's budget cannot
  /// cover its retention: the verdict was still returned; a retry is judged again), returning the
  /// bytes released and counting it as evicted. Zero when the identity was not retained.
  pub fn forget_rejected(&mut self, id: &[u8; 32]) -> usize {
    let Some(windows) = self.rejected.remove(id) else {
      return 0;
    };
    self.rejected_order.retain(|kept| kept != id);
    let released = rejected_entry_bytes(&windows);
    self.rejected_bytes = self.rejected_bytes.saturating_sub(released);
    self.rejected_evicted = self.rejected_evicted.saturating_add(1);
    released
  }

  /// The rejected-result cache: entries held, bytes held, and results evicted or never retained.
  pub fn rejected_cache(&self) -> (usize, usize, u64) {
    (
      self.rejected.len(),
      self.rejected_bytes,
      self.rejected_evicted,
    )
  }

  /// What the change index grows by when `inc` commits (§4.2 all-cost admission): each path its ops name, recorded at
  /// the new version and as its last change, and the hard links naming any of them that is a special. Secured before
  /// the verdict with [`Green::history_reservation`]; the settle after it trues the charge up to what the index holds,
  /// crediting a path already recorded and charging the paths a directory's move derives for its children. A copy from a
  /// version its source changed after keeps its fix with its record until the fold floor reaches it (A-626 part 3),
  /// charged here as its chain entry's room is ([`Green::copy_entry_room`]). Nothing for an increment already accepted.
  pub fn changes_reservation(&self, inc: &Increment) -> usize {
    if self.accepted.contains_key(&inc.id) {
      return 0;
    }
    let mut paths: BTreeSet<&str> = BTreeSet::new();
    for op in &inc.doc.ops {
      paths.extend(inc.doc.paths.path(op.path));
      if op.kind == OpKind::Rename {
        paths.extend(inc.doc.paths.path(op.src));
      }
    }
    let links = paths
      .iter()
      .filter(|path| self.was_special(path))
      .filter_map(|path| self.links_to.get(*path))
      .flatten()
      .map(String::as_str);
    let indexed: usize = paths
      .iter()
      .copied()
      .chain(links)
      .map(|path| change_bytes(path).saturating_mul(2))
      .sum();
    indexed
      .saturating_add(Green::copy_records_reservation(inc))
      .saturating_add(self.replace_changes_reservation(inc))
      .saturating_add(self.copy_entry_room(inc))
  }

  /// The bytes the copies `inc` declares add to the change index's charge: one record each (A-586).
  fn copy_records_reservation(inc: &Increment) -> usize {
    // Each index is 64 bits (A-621); one the table does not hold names nothing.
    let name = |index: u64| inc.doc.paths.path(index).unwrap_or_default();
    inc
      .doc
      .ops
      .iter()
      .filter(|op| op.kind == OpKind::Copy)
      .map(|op| copy::appearance_bytes(name(op.path), name(op.src)))
      .fold(0usize, usize::saturating_add)
  }

  /// The most this increment can add to the retained history ([`Green::retention_charge`]), charged before the
  /// verdict (A-16): what the history would gain if every op were applied. Per path (W2: the history shares what a
  /// version kept, `crate::history`; A-728 part 4: it counts every block it keeps, and only the latest value's own block
  /// is current; A-793: a change re-anchors the path's history on the new block):
  /// - a file changed in any way (edited, created over, renamed onto, removed, or renamed away) supersedes its latest
  ///   value, which keeps its list and at most its own block, whole or cut, and every earlier value of the path may gain
  ///   pieces where the change's ops split its runs ([`Green::superseded_bytes`]); the new value's own block and list
  ///   are current;
  /// - an IPC node replaced or removed keeps the node.
  pub fn history_reservation(&self, inc: &Increment) -> usize {
    if self.accepted.contains_key(&inc.id) {
      return 0;
    }
    let mut edits: BTreeMap<&str, Vec<&Op>> = BTreeMap::new();
    let mut replaced: BTreeSet<&str> = BTreeSet::new();
    for op in &inc.doc.ops {
      let Some(path) = inc.doc.paths.path(op.path) else {
        continue;
      };
      if is_content(op.kind) {
        edits.entry(path).or_default().push(op);
      } else if matches!(
        op.kind,
        OpKind::Create | OpKind::Unlink | OpKind::Rename | OpKind::Mknod
      ) {
        replaced.insert(path);
      }
      if op.kind == OpKind::Rename
        && let Some(source) = inc.doc.paths.path(op.src)
      {
        replaced.insert(source);
      }
    }
    let content: usize = edits
      .iter()
      .filter(|(path, _)| !replaced.contains(*path))
      .map(|(path, ops)| self.superseded_bytes(path, ops.len()))
      .fold(0usize, usize::saturating_add);
    let replaced = replaced.into_iter().fold(content, |total, path| {
      let ops = edits.get(path).map_or(0, Vec::len);
      total
        .saturating_add(self.superseded_bytes(path, ops))
        .saturating_add(if self.specials.contains_key(path) {
          SPECIAL_NODE_BYTES
        } else {
          0
        })
    });
    replaced.saturating_add(self.replace_history_reservation(inc))
  }

  /// The most the history gains when a change of `ops` content ops supersedes `path`'s latest content value (A-728 part
  /// 4, the honest charge; A-793, the re-anchor; A-818 piece 2b, persistent piece trees), across all three paths
  /// (`Repr::Pieces`, `promote_and_step`, and `Repr::Tree` / `tree_step`): the superseded value's list and at most its
  /// own block (whole or cut), plus whichever of piece-list splits/flattening, `PathTree` promotion, or `BytePlaces` +
  /// AVL `PieceTrees` growth applies ([`crate::history::Chunks::superseded_bytes`]). A path with no history, or holding
  /// a copy's value (A-586), is recorded whole at its change (`seed_content`): its file's block and one piece, all of
  /// it kept, and that value is re-anchored too. A path with no file and no value gains nothing.
  fn superseded_bytes(&self, path: &str, ops: usize) -> usize {
    let split = |values: usize| {
      values
        .saturating_mul(ops.saturating_add(1))
        .saturating_mul(2)
        .saturating_mul(crate::history::PIECE_BYTES)
    };
    let head = self.head();
    let history = self.content_history.get(path);
    let covered = self
      .covered_since(path, last_entry(history, head), head)
      .is_some();
    let Some(history) = history
      .filter(|_| !covered)
      .map(|history| entries_to(history, head))
    else {
      // A file held by its object's name alone retains no bytes here.
      return self
        .content
        .get(path)
        .and_then(|content| content.bytes().ok())
        .map_or(0, |bytes| {
          crate::history::Value::whole_cost(bytes.len()).saturating_add(split(1))
        });
    };
    self.chunks.superseded_bytes(history, ops)
  }

  /// What the green charges as retention (AUD-16): the content and IPC histories' bytes and the
  /// rejected-result cache's, both running totals, so the settle after every submit costs nothing that
  /// follows the green's size. [`Green::retained_bytes`] also sums the current files, a report's figure.
  pub fn retention_charge(&self) -> usize {
    self
      .history_bytes()
      .saturating_add(self.changes_bytes)
      .saturating_add(self.rejected_bytes)
  }

  /// What the green holds in memory beyond its durable chain ([`RetainedBytes`]): the history and
  /// rejected figures read off running totals; the current files' figure is a walk of them.
  pub fn retained_bytes(&self) -> RetainedBytes {
    RetainedBytes {
      // The bytes the green holds: a file held by its object's name alone holds none here (A-760 (b) 4d).
      content: self
        .content
        .values()
        .map(|content| content.bytes().map_or(0, <[u8]>::len))
        .sum::<usize>()
        .saturating_add(self.specials.len().saturating_mul(SPECIAL_NODE_BYTES)),
      history: self.history_bytes(),
      changes: self.changes_bytes,
      rejected: self.rejected_bytes,
    }
  }

  /// The content and IPC histories' retained bytes **recounted** from the histories themselves — the oracle
  /// the running totals are checked against (balanced accounting): the distinct chunks the content values name and
  /// their piece lists, less the current values, and every earlier IPC node. Every entry held, bounded by no version (A-752
  /// part 3c U0): it audits the running totals, which charge an entry a commit appends as it appends it.
  pub fn history_bytes_recounted(&self) -> usize {
    let values = || {
      self
        .content_history
        .values()
        .flat_map(|history| history.iter().filter_map(|(_, value)| value.as_ref()))
    };
    let current: usize = self
      .content_history
      .values()
      .filter_map(|history| history.last())
      .filter_map(|(_, value)| value.as_ref())
      .map(current_bytes)
      .sum();
    self
      .chunks
      .referenced_bytes(values())
      .saturating_add(values().map(crate::history::Value::list_bytes).sum())
      .saturating_sub(current)
      .saturating_add(self.special_history_recounted())
  }

  /// The IPC history's earlier nodes, recounted: every node but each path's latest. Every entry held, bounded by no
  /// version (A-752 part 3c U0): it audits the running totals, which charge an appended entry as it is appended.
  fn special_history_recounted(&self) -> usize {
    self
      .special_history
      .values()
      .map(|history| {
        history
          .iter()
          .rev()
          .skip(1)
          .filter(|(_, node)| node.is_some())
          .count()
          .saturating_mul(SPECIAL_NODE_BYTES)
      })
      .sum()
  }

  /// The version below which the histories are folded.
  pub fn folded_below(&self) -> u64 {
    self.folded_below
  }

  /// Folds the histories **oldest-first, only as far as the retention budget needs** (§4.16 "delta
  /// retention before folding … capped by the delta memory budget"; AUD-16): while the retained
  /// history exceeds `budget` bytes, the floor rises one version at a time — never past
  /// `reachable_floor`, the oldest version a live reader still names — folding what lies below it
  /// ([`fold_history_before`](Self::fold_history_before)). Under an ample budget nothing folds, so a
  /// reader may still re-pin any earlier version; under pressure the oldest unreachable history goes
  /// first, and a version below the floor is thereafter refused rather than reconstructed wrongly.
  /// Returns the bytes released. A reachable floor at or below the current one is a no-op.
  pub fn fold_history_to_budget(&mut self, reachable_floor: u64, budget: usize) -> usize {
    let mut released = 0usize;
    while self.history_bytes().saturating_add(self.changes_bytes) > budget
      && self.folded_below < reachable_floor
    {
      let next = self.folded_below.saturating_add(1);
      released = released.saturating_add(self.fold_history_before(next));
    }
    released
  }

  /// **Folds** every history below `floor` (§4.16 "delta retention before folding"; AUD-16): of the
  /// entries recorded before `floor`, only the last — the value in effect at `floor` — survives, so
  /// `content_at`, `base_at` and `changed_between` answer exactly as before for every version at or
  /// above the floor, and a version below it is no longer reconstructible. The service calls this
  /// with the oldest version a live reader can still name (a work's base, a pinned attachment), so
  /// nothing reachable is lost, and a file rewritten many times by small edits no longer keeps a
  /// full copy per edit past what any reader needs. Returns the content and IPC metadata bytes released. Idempotent;
  /// a floor below the current one is a no-op.
  ///
  /// Only the paths the change index names at a version from the last floor to the new one, both included, are folded:
  /// every other path's history holds at most the one entry below the last floor that fold left it, and none from it
  /// to the new floor, so it folds to itself. The last floor's own version is folded again: a history may hold more
  /// than one entry at it (one work setting an attribute twice), which that fold kept as the value at its floor. The cost is the changes since the last fold, never the green: a fold of
  /// every path's history in one step held an import's shard 494 ms a landing at 9,000 files (debug), folding nothing.
  pub fn fold_history_before(&mut self, floor: u64) -> usize {
    let mut whole = || false;
    let mut released = self.fold_some(&mut whole).unwrap_or(0);
    if self.fold_begin(floor) {
      released = released.saturating_add(self.fold_some(&mut whole).unwrap_or(0));
    }
    released
  }

  /// [`Green::fold_history_before`] begun at `floor`, to be taken a unit at a time ([`Green::fold_some`], A-920 11a:
  /// whole, 7.5-23.4 ms of one step for a landing of 9,001 paths, debug): a fold still under way finished first, then
  /// the floor raised at once, which every read at or above it answers alike folded or not. Whether a fold began: none
  /// for a floor at or below the folded one, or a green that owes a push (P2), which has no history of the owed version.
  pub fn fold_begin(&mut self, floor: u64) -> bool {
    let _ = self.fold_some(&mut || false);
    if floor <= self.folded_below || self.owed.is_some() {
      return false;
    }
    // A fold rewrites the histories a stage forked: a stage standing on the green is given up (A-752 part 3c Unit B, B3).
    self.give_up_standing(StageWriter::Fold);
    // The identity reads its keys' values at the version it was last brought to, so it is brought to the head
    // before the history below the floor goes (A-202).
    if self.identity_version < floor {
      self.fold_identity();
    }
    let previous = self.folded_below;
    self.folded_below = floor;
    self.folding = Some(Box::new(Folding {
      floor,
      previous,
      before: self.history_bytes().saturating_add(self.changes_bytes),
      versions: self
        .changes
        .range(previous..=floor)
        .map(|(version, _)| *version)
        .collect(),
      ..Folding::default()
    }));
    true
  }

  /// One step of the fold under way ([`Green::fold_begin`]), a unit at least, until `spent`: the paths the change index
  /// names from the last floor to this one gathered an entry a unit; the copies' kept fixes let go; each version passed
  /// moved below the change index's floor an entry a unit; each path's content history folded a path a unit, what it
  /// dropped let go a value a unit, and each path it left its latest value alone named whole a path a unit; then every
  /// other dimension's history of each path folded a path a unit. None while units are left; once it ends, the bytes it
  /// released (none where no fold is under way).
  pub fn fold_some(&mut self, spent: &mut dyn FnMut() -> bool) -> Option<usize> {
    let Some(mut folding) = self.folding.take() else {
      return Some(0);
    };
    // A stage stood since the fold began is given up too (A-752 part 3c Unit B, B3).
    self.give_up_standing(StageWriter::Fold);
    loop {
      if self.fold_unit(&mut folding) {
        break;
      }
      if spent() {
        self.folding = Some(folding);
        return None;
      }
    }
    self.special_history_bytes = self
      .special_history_bytes
      .saturating_sub(folding.specials.saturating_mul(SPECIAL_NODE_BYTES));
    Some(
      folding
        .before
        .saturating_sub(self.history_bytes().saturating_add(self.changes_bytes)),
    )
  }

  /// One unit of `folding` ([`Green::fold_some`]): whether the fold has ended.
  fn fold_unit(&mut self, folding: &mut Folding) -> bool {
    match folding.phase {
      FoldPhase::Touching => self.touch_one(folding),
      FoldPhase::Fixes => {
        self.release_kept_fixes(folding.floor);
        folding.versions = self
          .changes
          .range(folding.previous..folding.floor)
          .map(|(version, _)| *version)
          .collect();
        folding.version_at = 0;
        folding.version_paths = None;
        folding.phase = FoldPhase::Changes;
      }
      FoldPhase::Changes => self.pass_one(folding),
      FoldPhase::Content => self.fold_content_one(folding),
      FoldPhase::Release => match folding.dropped.get_mut(folding.at).map(Option::take) {
        Some(value) => {
          self.release_content(value);
          folding.at = folding.at.saturating_add(1);
        }
        None => {
          folding.dropped = Vec::new();
          folding.at = 0;
          folding.phase = FoldPhase::Alone;
        }
      },
      FoldPhase::Alone => match folding.alone.get(folding.at).cloned() {
        Some(path) => {
          self.rename_alone(&path);
          folding.at = folding.at.saturating_add(1);
        }
        None => {
          folding.alone = Vec::new();
          folding.at = 0;
          folding.phase = FoldPhase::Rest;
        }
      },
      FoldPhase::Rest => self.fold_rest_one(folding),
      FoldPhase::Ended => return true,
    }
    false
  }

  /// One entry of the change index from the last floor to the new one, its path gathered; the paths in order once
  /// every one is.
  fn touch_one(&mut self, folding: &mut Folding) {
    let entry = folding
      .versions
      .get(folding.version_at)
      .and_then(|version| self.changes.get(version))
      .map(|entries| {
        entries
          .get(folding.entry_at)
          .map(|entry| entry.path.clone())
      });
    match entry {
      Some(Some(path)) => {
        folding.touched.insert(path);
        folding.entry_at = folding.entry_at.saturating_add(1);
      }
      Some(None) => {
        folding.version_at = folding.version_at.saturating_add(1);
        folding.entry_at = 0;
      }
      None => {
        folding.paths = core::mem::take(&mut folding.touched).into_iter().collect();
        #[cfg(test)]
        FOLD_PATHS_VISITED.with(|visited| visited.set(visited.get() + folding.paths.len()));
        folding.phase = FoldPhase::Fixes;
      }
    }
  }

  /// One entry of a version the floor passed moved below the change index's floor (`Green::fold_changes_before`'s
  /// unit): its path's last change below the floor kept, the one before it dropped. A version's paths are read once,
  /// as a unit, before its entries.
  fn pass_one(&mut self, folding: &mut Folding) {
    let Some(version) = folding.versions.get(folding.version_at).copied() else {
      folding.at = 0;
      folding.phase = FoldPhase::Content;
      return;
    };
    let Some(paths) = folding.version_paths.as_mut() else {
      folding.version_paths = Some(
        self
          .changes
          .get(&version)
          .map(|entries| entries.iter().map(|entry| entry.path.clone()).collect())
          .unwrap_or_default(),
      );
      folding.entry_at = 0;
      return;
    };
    match paths.get_mut(folding.entry_at).map(core::mem::take) {
      Some(path) => {
        folding.entry_at = folding.entry_at.saturating_add(1);
        match self.below_floor_last.insert(path.clone(), version) {
          None => self.changes_bytes = self.changes_bytes.saturating_add(change_bytes(&path)),
          Some(earlier) => self.drop_change_entry(earlier, &path),
        }
      }
      None => {
        folding.version_paths = None;
        folding.version_at = folding.version_at.saturating_add(1);
      }
    }
  }

  /// One path's content history folded (`Green::fold_content_before`'s unit): what it dropped kept to let go, and
  /// the path kept where the fold left it its latest value alone.
  fn fold_content_one(&mut self, folding: &mut Folding) {
    let Some(path) = folding.paths.get(folding.at) else {
      folding.at = 0;
      folding.phase = FoldPhase::Release;
      return;
    };
    let mut holders = crate::history::HistoryHolders {
      chunks: &mut self.chunks,
      blocks: self.content.blocks_mut(),
    };
    if let Some(history) = self.content_history.get_mut_held(path, &mut holders) {
      let folded = fold_entries(history, folding.floor);
      if !folded.is_empty() && history.len() == 1 {
        folding.alone.push(path.clone());
      }
      folding
        .dropped
        .extend(folded.into_iter().map(|(_, value)| value));
    }
    folding.at = folding.at.saturating_add(1);
  }

  /// One path's every other history folded: its special nodes', modes', symbolic links', hard links', directories' and
  /// attributes'. The fold ends after its last path.
  fn fold_rest_one(&mut self, folding: &mut Folding) {
    let floor = folding.floor;
    let Some(path) = folding.paths.get(folding.at) else {
      folding.phase = FoldPhase::Ended;
      return;
    };
    if let Some(history) = self.special_history.get_mut(path) {
      let specials = fold_entries(history, floor)
        .iter()
        .filter(|(_, node)| node.is_some())
        .count();
      folding.specials = folding.specials.saturating_add(specials);
    }
    fold_one(&mut self.mode_history, path, floor);
    fold_one(&mut self.symlink_history, path, floor);
    fold_one(&mut self.hardlink_history, path, floor);
    fold_one(&mut self.dir_history, path, floor);
    for (_, history) in self
      .xattr_history
      .range_mut((path.clone(), String::new())..)
      .take_while(|((at, _), _)| at == path)
    {
      fold_entries(history, floor);
    }
    folding.at = folding.at.saturating_add(1);
  }

  /// [`Green::fold_history_before`] over every path any history holds: the fold as a walk of the whole green, the
  /// oracle the change index's paths are held to (`fold_tests`).
  #[cfg(test)]
  pub(crate) fn fold_history_before_every_path(&mut self, floor: u64) -> usize {
    if floor <= self.folded_below || self.owed.is_some() {
      return 0;
    }
    self.give_up_standing(StageWriter::Fold);
    let every: BTreeSet<String> = self
      .special_history
      .keys()
      .chain(self.mode_history.keys())
      .chain(self.symlink_history.keys())
      .chain(self.hardlink_history.keys())
      .chain(self.dir_history.keys())
      .chain(self.xattr_history.keys().map(|(path, _)| path))
      .cloned()
      .chain(self.content_history.keys())
      .collect();
    self.fold_paths_before(floor, &every)
  }

  /// Folds the histories of `paths` below `floor` whole, in one call: what [`Green::fold_history_before`] did before
  /// A-920 11a, kept as the oracle a fold taken a unit at a time is held to (`fold_tests`).
  #[cfg(test)]
  fn fold_paths_before(&mut self, floor: u64, paths: &BTreeSet<String>) -> usize {
    #[cfg(test)]
    FOLD_PATHS_VISITED.with(|visited| visited.set(visited.get() + paths.len()));
    // The identity reads its keys' values at the version it was last brought to, so it is brought to the head
    // before the history below the floor goes (A-202).
    if self.identity_version < floor {
      self.fold_identity();
    }
    let previous = self.folded_below;
    self.folded_below = floor;
    let before = self.history_bytes().saturating_add(self.changes_bytes);
    self.release_kept_fixes(floor);
    self.fold_changes_before(previous, floor);
    self.fold_content_before(floor, paths);
    self.fold_specials_before(floor, paths);
    fold_paths(&mut self.mode_history, paths, floor);
    fold_paths(&mut self.symlink_history, paths, floor);
    fold_paths(&mut self.hardlink_history, paths, floor);
    fold_paths(&mut self.dir_history, paths, floor);
    for path in paths {
      for (_, history) in self
        .xattr_history
        .range_mut((path.clone(), String::new())..)
        .take_while(|((at, _), _)| at == path)
      {
        fold_entries(history, floor);
      }
    }
    before.saturating_sub(self.history_bytes().saturating_add(self.changes_bytes))
  }

  /// Folds the content history below `floor`: the latest value is never folded, so the current values stand, and each
  /// dropped value releases its chunks.
  #[cfg(test)]
  fn fold_content_before(&mut self, floor: u64, paths: &BTreeSet<String>) {
    let mut dropped = Vec::new();
    let mut alone = Vec::new();
    for path in paths {
      let mut holders = crate::history::HistoryHolders {
        chunks: &mut self.chunks,
        blocks: self.content.blocks_mut(),
      };
      let Some(history) = self.content_history.get_mut_held(path, &mut holders) else {
        continue;
      };
      let folded = fold_entries(history, floor);
      if !folded.is_empty() && history.len() == 1 {
        alone.push(path.clone());
      }
      dropped.extend(folded);
    }
    for (_, value) in dropped {
      self.release_content(value);
    }
    for path in alone {
      self.rename_alone(&path);
    }
  }

  /// A path the fold left only its latest value, which is its current file: that value made the file's block, named
  /// whole (A-728), so the earlier blocks and chunks it shared runs of are let go. Every read of the latest version is
  /// the head's, and the verdict's head value is the file's bytes either way. A path whose value is a copy's (A-586), or
  /// whose latest value is a removal or names the block already, is left as it is.
  fn rename_alone(&mut self, path: &str) {
    let head = self.head();
    let history = self.content_history.get(path);
    if self
      .covered_since(path, last_entry(history, head), head)
      .is_some()
    {
      return;
    }
    let Some(block) = self.content.block_of(path) else {
      return;
    };
    let Some(latest) = history
      .and_then(|history| entries_to(history, head).last())
      .and_then(|(_, value)| value.as_ref())
    else {
      return;
    };
    if latest.is_block(&self.chunks, block) {
      return;
    }
    let named = self.named_value(path);
    let mut holders = crate::history::HistoryHolders {
      chunks: &mut self.chunks,
      blocks: self.content.blocks_mut(),
    };
    let Some((_, slot)) = self
      .content_history
      .get_mut_held(path, &mut holders)
      .and_then(|history| history.last_mut())
    else {
      return;
    };
    let old = slot.replace(named);
    let new_cost = slot.as_ref().map_or(0, current_bytes);
    let new_list = slot.as_ref().map_or(0, crate::history::Value::list_bytes);
    let old_cost = old.as_ref().map_or(0, current_bytes);
    self.history_current = self
      .history_current
      .saturating_sub(old_cost)
      .saturating_add(new_cost);
    self.history_lists = self.history_lists.saturating_add(new_list);
    self.release_content(old);
  }

  /// Folds the IPC history below `floor`, its earlier nodes leaving the running total.
  #[cfg(test)]
  fn fold_specials_before(&mut self, floor: u64, paths: &BTreeSet<String>) {
    let mut specials = 0usize;
    for path in paths {
      let Some(history) = self.special_history.get_mut(path) else {
        continue;
      };
      specials = specials.saturating_add(
        fold_entries(history, floor)
          .iter()
          .filter(|(_, node)| node.is_some())
          .count(),
      );
    }
    self.special_history_bytes = self
      .special_history_bytes
      .saturating_sub(specials.saturating_mul(SPECIAL_NODE_BYTES));
  }

  /// Rebases a work's increment onto the green's head (§4.16 "Rebase, the only corrective path"):
  /// runs the same verdict `submit` would, but commits nothing to the green — instead, when every
  /// operation maps cleanly, it returns the work's new base (the head), its full rebased content
  /// (the head's files with the work's mapped edits re-applied), and its journal restated in head
  /// coordinates, so the agent can keep editing on a fresh base and submit without further mapping.
  /// A conflict returns the windows and changes nothing; the agent resolves each window and rebases
  /// again. The green — content, deltas and counters — is left exactly as it was: a rebase is a pure function of the
  /// versions it maps through and the work (A-658), so any copy of the green that holds them answers it as the owner
  /// does, and a copy that has not reached the work's base answers [`Rebased::BaseAhead`].
  pub fn rebase(&self, inc: &Increment) -> Rebased {
    self.rebase_establishing(inc, BTreeSet::new())
  }

  /// [`Green::rebase`] for a resolution (A-796, AC-6.13): `established` names the paths the resolution's replacement
  /// brings into being at the head, so the work's kept mode and attribute changes on them are judged as on a path the
  /// work establishes (a file the head removed, written anew by the replacement), never as a change to the removed one.
  /// Nothing else of the verdict changes; with no path named it is the rebase.
  ///
  /// A rebase that reads a file held by its object's name alone with no bytes lent it (A-760 (b) 4d) is refused
  /// [`Rebased::ContentUnread`] naming one such object ([`Green::unlent_reads`] names a verdict's all).
  pub fn rebase_establishing(&self, inc: &Increment, established: BTreeSet<String>) -> Rebased {
    let (rebased, unlent) = crate::unlent::scope(|| self.rebase_read(inc, established));
    match unlent.first() {
      Some(identity) => Rebased::ContentUnread {
        identity: *identity,
      },
      None => rebased,
    }
  }

  /// Like [`Green::rebase_establishing`], returning [`RebasedParts`] so mapped edits over resident head files are
  /// represented directly as O(edit_size) [`RebasedFile::Parts`] without copying or diffing the head file, and every
  /// restated journal write stays `Own` (never turning matching tail bytes into `Base` pieces that break off-owner
  /// composition; Wave 8B).
  pub fn rebase_establishing_parts(
    &self,
    inc: &Increment,
    established: BTreeSet<String>,
  ) -> RebasedParts {
    let (rebased, unlent) = crate::unlent::scope(|| self.rebase_read_parts(inc, established));
    match unlent.first() {
      Some(identity) => RebasedParts::ContentUnread {
        identity: *identity,
      },
      None => rebased,
    }
  }

  fn rebase_read_parts(&self, inc: &Increment, established: BTreeSet<String>) -> RebasedParts {
    if inc.base < self.deltas_from {
      return RebasedParts::BaseUnavailable {
        base: inc.base,
        floor: self.deltas_from,
      };
    }
    let to = self.head();
    if inc.base > to {
      return RebasedParts::BaseAhead {
        base: inc.base,
        head: to,
      };
    }
    if let Some(run) = inc.unread() {
      return RebasedParts::ContentUnread {
        identity: run.identity,
      };
    }
    let mut resolved = Green::resolve(inc);
    resolved.resolution_establishes = established;
    if let Some((path, case)) = self.copy_refusal(&resolved) {
      return RebasedParts::CopyRefused { path, case };
    }
    let fast_path_before = self.fast_path_hits.get();
    let decision = self.decide(inc, &resolved);
    self.fast_path_hits.set(fast_path_before);
    match decision {
      Err(windows) => RebasedParts::Conflict { windows },
      Ok(effects) => self.rebased_from_parts(effects, to, inc.post()),
    }
  }

  /// Like [`Green::rebased_from`], building O(edit_size) [`RebasedFile::Parts`] directly from mapped ops for every
  /// resident head file so `make_mapped` never allocates or copies untouched head bytes.
  fn rebased_from_parts(
    &self,
    mut effects: Vec<Effect>,
    to: u64,
    post_state: crate::named::Post<'_>,
  ) -> RebasedParts {
    let skip_parts: Vec<(usize, usize)> = effects
      .iter()
      .enumerate()
      .filter_map(|(place, effect)| {
        let Effect::SetContent(path, None, _, ContentSource::Mapped) = effect else {
          return None;
        };
        matches!(self.content.get(path.as_str()), Some(Content::Bytes(_))).then_some((place, 0))
      })
      .collect();
    self.make_mapped(&mut effects, post_state, &skip_parts);
    let heirs = self.heirs_of(&effects);
    let removed_links = removed_links(&effects);
    let (handed, refilled) = self.handed_in(&effects);
    let mut out = RestatePartsOut::default();
    let actions = in_replay_order(self, effects, &handed);
    let drop_remove_xattr = unreplayable_remove_xattr_paths(self, &actions, &handed);
    out.pre_remove = PreRemoveXattrs::collect(self, &actions, (&removed_links, &drop_remove_xattr));
    for action in actions {
      match action {
        ReplayAction::Effect(effect) => self.restate_part_effect(
          effect,
          post_state,
          (&removed_links, &handed, &refilled, &drop_remove_xattr),
          &mut out,
        ),
        ReplayAction::LinkFromSurvivor {
          path,
          target,
          from_len,
          edits,
          bytes,
        } => {
          out.emptied.remove(&path);
          out.journal.push(crate::increment::VolumeOp::Link {
            path: path.clone(),
            target,
          });
          out
            .journal
            .extend(content_volume_ops(&path, &edits, from_len));
          out.changed.insert(path, Some(RebasedFile::Whole(bytes)));
        }
        ReplayAction::Materialized(entry) => {
          if let Some((file_path, bytes)) = self.restate_materialized(
            entry,
            (&removed_links, &out.copies, &mut out.emptied),
            &mut out.journal,
          ) {
            out
              .changed
              .insert(file_path, Some(RebasedFile::Whole(bytes)));
          }
        }
      }
    }
    for (heir, bytes) in heirs {
      out.changed.insert(heir, bytes.map(RebasedFile::Whole));
    }
    self.prune_unchanged_rebased(&out.journal, &mut out.changed);
    RebasedParts::Rebased {
      version: to,
      changed: out.changed,
      journal: out.journal,
    }
  }

  /// Restates one effect into `out` for [`Green::rebased_from_parts`].
  fn restate_part_effect(
    &self,
    effect: Effect,
    post_state: crate::named::Post<'_>,
    (removed_links, handed, refilled, drop_remove_xattr): (
      &BTreeSet<String>,
      &BTreeSet<String>,
      &BTreeSet<String>,
      &BTreeSet<String>,
    ),
    out: &mut RestatePartsOut,
  ) {
    use crate::increment::VolumeOp;
    let RestatePartsOut {
      copies,
      moved_from,
      emptied,
      pre_remove,
      journal,
      changed,
    } = out;
    match effect {
      Effect::Special(path, node) => {
        let standing = self.effective_has_special(&path, copies);
        pre_remove.emit_before_unlink(&path, standing && !emptied.contains(&path), journal);
        restate_replace_unlink(standing, &path, emptied, journal);
        let mode = self.effective_mode(&path, copies).unwrap_or(0);
        journal.push(VolumeOp::Mknod {
          path: path.clone(),
          node,
          mode,
        });
        pre_remove.emit_preserved_special(&path, journal);
      }
      Effect::RemoveSpecial(path) => {
        pre_remove.emit_before_unlink(&path, !emptied.contains(&path), journal);
        vacate_once(path, emptied, journal);
      }
      Effect::RemoveHardlink(path) | Effect::Mode(path, _) | Effect::SetXattr(path, ..)
        if handed.contains(&path) => {}
      Effect::SetContent(path, bytes, _, ContentSource::Copied(home, edits))
        if handed.contains(&path) =>
      {
        let home_len = self.content.get(&home).map_or(0, |held| held.len());
        journal.extend(content_volume_ops(&home, &edits, home_len));
        changed.insert(path, Some(RebasedFile::Whole(bytes.unwrap_or_default())));
      }
      Effect::SetContent(path, bytes, _, ContentSource::Copied(from, edits)) => {
        emptied.remove(&path);
        let mut whole_changed: BTreeMap<String, Option<Vec<u8>>> = BTreeMap::new();
        self.restate_sourced(
          (path, bytes.unwrap_or_default(), from, edits),
          (copies, moved_from),
          (journal, &mut whole_changed),
        );
        for (p, b) in whole_changed {
          changed.insert(p, b.map(RebasedFile::Whole));
        }
      }
      Effect::SetContent(path, None, ops, ContentSource::Mapped) => {
        if self.mapped_parts_unchanged(&path, &ops, post_state, (copies, emptied)) {
          return;
        }
        let head_len = self.effective_content_len(&path, copies).unwrap_or(0);
        let restated = content_volume_ops(&path, &ops, head_len);
        let has_journal = !restated.is_empty();
        journal.extend(restated);
        if has_journal {
          let parts = parts_from_ops(&path, head_len, &ops, post_state);
          changed.insert(path, Some(parts));
        }
      }
      Effect::SetContent(path, bytes, ops, source) => {
        if self.mapped_whole_unchanged(&path, bytes.as_deref(), &source, (copies, emptied)) {
          return;
        }
        let was_emptied = emptied.remove(&path);
        let standing_len = self.effective_content_len(&path, copies);
        let absent = standing_len.is_none() || was_emptied;
        restate_content_ops(&path, &ops, absent, standing_len.unwrap_or(0), journal);
        changed.insert(path, Some(RebasedFile::Whole(bytes.unwrap_or_default())));
      }
      Effect::RemoveContent(path) => {
        let was_moved = moved_from.remove(&path);
        if emptied.insert(path.clone()) && !was_moved && !refilled.contains(&path) {
          journal.push(VolumeOp::Unlink { path: path.clone() });
        }
        changed.insert(path, None);
      }
      Effect::MakeDir(path) => {
        emptied.remove(&path);
        journal.push(VolumeOp::Mkdir { path });
      }
      Effect::RemoveDir(path) => {
        pre_remove.emit_before_rmdir(&path, journal);
        journal.push(VolumeOp::Rmdir { path });
      }
      Effect::Mode(path, mode) => journal.push(VolumeOp::SetMode { path, mode }),
      Effect::Symlink(path, target) => {
        restate_replace_unlink(
          self.effective_has_symlink(&path, copies),
          &path,
          emptied,
          journal,
        );
        journal.push(VolumeOp::Symlink { path, target });
      }
      Effect::RemoveSymlink(path) | Effect::RemoveHardlink(path) => {
        vacate_once(path, emptied, journal);
      }
      Effect::Hardlink(path, target, _) => {
        let needs_unlink =
          self.effective_has_hardlink(&path, copies) && !removed_links.contains(&path);
        restate_replace_unlink(needs_unlink, &path, emptied, journal);
        journal.push(VolumeOp::Link { path, target });
      }
      Effect::SetXattr(path, name, value) => {
        journal.push(VolumeOp::SetXattr { path, name, value });
      }
      Effect::RemoveXattr(path, name) => {
        if pre_remove.should_emit_post(&path, &name, drop_remove_xattr) {
          journal.push(VolumeOp::RemoveXattr { path, name });
        }
      }
      Effect::CopyTree {
        dst,
        from,
        version,
        replace,
        ..
      } => {
        emptied.retain(|path| !copy::in_tree(path, &dst));
        copies.push(RestatedCopy {
          dst: dst.clone(),
          from: from.clone(),
          version,
        });
        journal.push(VolumeOp::Copy {
          from,
          to: dst,
          version,
          replace,
        });
      }
    }
  }

  /// Translates `path` through the latest restated copy whose destination tree covers it,
  /// returning `(source_path, copy_version)` (`A-947` Round-35 `R34-M5`).
  fn copied_origin(&self, path: &str, copies: &[RestatedCopy]) -> Option<(String, u64)> {
    copies
      .iter()
      .rev()
      .find(|entry| copy::in_tree(path, &entry.dst))
      .map(|entry| {
        let rel = copy::relative(path, &entry.dst).unwrap_or_default();
        (copy::joined(&entry.from, rel), entry.version)
      })
  }

  /// Effective standing regular-file length at `path` on the volume after earlier restated copies
  /// (`A-947` Round-35 `R34-M5`).
  fn effective_content_len(&self, path: &str, copies: &[RestatedCopy]) -> Option<u64> {
    match self.copied_origin(path, copies) {
      Some((src, version)) => self
        .content_len_at(&src, version)
        .map(|len| u64::try_from(len).unwrap_or(u64::MAX)),
      None => self.content.get(path).map(|held| held.len()),
    }
  }

  /// Whether a special node effectively stands at `path` after earlier restated copies (`A-947`
  /// Round-35 `R34-M5`).
  fn effective_has_special(&self, path: &str, copies: &[RestatedCopy]) -> bool {
    match self.copied_origin(path, copies) {
      Some((src, version)) => self.special_at(&src, version).is_some(),
      None => self.specials.contains_key(path),
    }
  }

  /// Whether a symlink effectively stands at `path` after earlier restated copies (`A-947`
  /// Round-35 `R34-M5`).
  fn effective_has_symlink(&self, path: &str, copies: &[RestatedCopy]) -> bool {
    match self.copied_origin(path, copies) {
      Some((src, version)) => self.symlink_at(&src, version).is_some(),
      None => self.symlinks.contains_key(path),
    }
  }

  /// Effective mode at `path` after earlier restated copies (`A-947` Round-35 `R34-M5`).
  fn effective_mode(&self, path: &str, copies: &[RestatedCopy]) -> Option<u32> {
    match self.copied_origin(path, copies) {
      Some((src, version)) => self.mode_at(&src, version),
      None => self.mode(path),
    }
  }

  /// Whether a hard link effectively stands at `path` after earlier restated copies (copies never
  /// bring hard links, `A-586`; `A-947` Round-35 `R34-M5`).
  fn effective_has_hardlink(&self, path: &str, copies: &[RestatedCopy]) -> bool {
    !under_restated_copy(path, copies) && self.hardlinks.contains_key(path)
  }

  /// All xattrs held by `path` at `version` (reconstructed via `xattr_history` and live HEAD
  /// `xattrs` for historical versions, matching [`Self::entries_at`]).
  fn xattrs_at(&self, path: &str, version: u64) -> Vec<(String, Vec<u8>)> {
    if version >= self.head() {
      return self
        .xattrs
        .of(path)
        .map(|(name, value)| (name, value.clone()))
        .collect();
    }
    let from = (path.to_owned(), String::new());
    let recorded = self
      .xattr_history
      .range(from..)
      .take_while(|((attr_path, _), _)| attr_path == path)
      .map(|((_, name), _)| name.clone());
    let names: Vec<String> =
      union_keys(self.xattrs.of(path).map(|(name, _)| name), recorded).collect();
    names
      .into_iter()
      .filter_map(|name| {
        self
          .xattr_at(path, &name, version)
          .map(|value| (name, value))
      })
      .collect()
  }

  /// Whether an in-place resident `ContentSource::Mapped` edit leaves HEAD bytes unchanged, so
  /// neither `journal` nor `changed` should carry a no-op write (`A-202`, `A-947` Round-26
  /// `R25-P3`).
  fn mapped_parts_unchanged(
    &self,
    path: &str,
    ops: &[Op],
    post_state: crate::named::Post<'_>,
    (copies, emptied): (&[RestatedCopy], &BTreeSet<String>),
  ) -> bool {
    !emptied.contains(path)
      && !under_restated_copy(path, copies)
      && matches!(
        self.content.get(path),
        Some(Content::Bytes(head)) if ops_match_head(head, ops, post_state)
      )
  }

  /// Whether a materialized `ContentSource::Mapped` edit is an in-place no-op whose final bytes
  /// equal HEAD (`A-202`, `A-947` Round-26 `R25-P3`).
  fn mapped_whole_unchanged(
    &self,
    path: &str,
    bytes: Option<&[u8]>,
    source: &ContentSource,
    (copies, emptied): (&[RestatedCopy], &BTreeSet<String>),
  ) -> bool {
    matches!(source, ContentSource::Mapped)
      && !emptied.contains(path)
      && !under_restated_copy(path, copies)
      && self.content.contains_key(path)
      && same_content(bytes, self.content.get(path))
  }

  /// Emits journal ops for a cycle-broken `Base` hardlink materialized directly from its canonical
  /// HEAD inode (`A-947` Round 24 `R23-P1`), returning `Some((path, bytes))` for regular files.
  /// Freshly `Create`d regular files never emit `VolumeOp::RemoveXattr` (POSIX freshly created
  /// inodes have zero xattrs so `removexattr` fails with `ENOATTR`/`ENODATA`, and `recompose ->
  /// resubmit` already clears prior HEAD xattrs via `PathOrder::flush_replaced`, `A-947` Round-31
  /// `R30-M2`).
  fn restate_materialized(
    &self,
    entry: MaterializedEntry,
    (removed_links, copies, emptied): (&BTreeSet<String>, &[RestatedCopy], &mut BTreeSet<String>),
    journal: &mut Vec<crate::increment::VolumeOp>,
  ) -> Option<(String, Vec<u8>)> {
    use crate::increment::VolumeOp;
    let MaterializedEntry {
      path,
      node,
      mode,
      xattrs,
    } = entry;
    let needs_unlink = self.effective_has_hardlink(&path, copies) && !removed_links.contains(&path);
    restate_replace_unlink(needs_unlink, &path, emptied, journal);
    match node {
      MaterializedNode::File(bytes) => {
        journal.push(VolumeOp::Create { path: path.clone() });
        if !bytes.is_empty() {
          journal.push(VolumeOp::Insert {
            path: path.clone(),
            at: 0,
            len: len_of(&bytes),
          });
        }
        if let Some(file_mode) = mode {
          journal.push(VolumeOp::SetMode {
            path: path.clone(),
            mode: file_mode,
          });
        }
        for (name, value) in xattrs {
          journal.push(VolumeOp::SetXattr {
            path: path.clone(),
            name,
            value,
          });
        }
        Some((path, bytes))
      }
      MaterializedNode::Special(spec) => {
        // Any absent HEAD xattrs on an unshared standing same-type special node were emitted
        // pre-unlink via `PreRemoveXattrs` before `Unlink` so POSIX/APFS replay never hits
        // `ENOATTR` on this freshly `mknod`'d inode (`A-947` Round-34 `R33-M1`, Round-35 `R34-M1`).
        journal.push(VolumeOp::Mknod {
          path: path.clone(),
          node: spec,
          mode: mode.unwrap_or(0),
        });
        for (name, value) in xattrs {
          journal.push(VolumeOp::SetXattr {
            path: path.clone(),
            name,
            value,
          });
        }
        None
      }
    }
  }

  /// Drops unchanged whole files from `changed` unless their restated journal writes them (keeping `Own` bytes).
  fn prune_unchanged_rebased(
    &self,
    journal: &[crate::increment::VolumeOp],
    changed: &mut BTreeMap<String, Option<RebasedFile>>,
  ) {
    let written = journal_content_paths(journal);
    changed.retain(|path, after| match after {
      Some(RebasedFile::Parts { .. }) => true,
      Some(RebasedFile::Whole(bytes)) => {
        written.contains(path.as_str())
          || !same_content(Some(bytes.as_slice()), self.content.get(path))
      }
      None => !same_content(None, self.content.get(path)),
    });
  }

  /// [`Green::rebase_establishing`], its reads of unlent named blocks noted rather than refused (`crate::unlent`).
  fn rebase_read(&self, inc: &Increment, established: BTreeSet<String>) -> Rebased {
    if inc.base < self.deltas_from {
      return Rebased::BaseUnavailable {
        base: inc.base,
        floor: self.deltas_from,
      };
    }
    let to = self.head();
    // A base past the head is a version this green has not reached (a copy behind the work) or never made (the owner):
    // nothing is mapped, never onto an older version (A-658; before 2026-11-19 the work came back based at the head).
    if inc.base > to {
      return Rebased::BaseAhead {
        base: inc.base,
        head: to,
      };
    }
    if let Some(run) = inc.unread() {
      return Rebased::ContentUnread {
        identity: run.identity,
      };
    }
    let mut resolved = Green::resolve(inc);
    resolved.resolution_establishes = established;
    if let Some((path, case)) = self.copy_refusal(&resolved) {
      return Rebased::CopyRefused { path, case };
    }
    // The verdict is `submit`'s, on an immutable green; it adds to the fast-path counter (through `merge_content`),
    // which a rebase puts back, since it merges nothing.
    let fast_path_before = self.fast_path_hits.get();
    let decision = self.decide(inc, &resolved);
    self.fast_path_hits.set(fast_path_before);
    match decision {
      Err(windows) => Rebased::Conflict { windows },
      Ok(effects) => self.rebased_from(effects, to, inc.post()),
    }
  }

  /// The links a version's effects hand a node to with the work's writes ([`Green::merge_handed`]:
  /// a copy into the head's link immediately paired with `RemoveHardlink(path)`, never confused
  /// with a cleared-destination rename `Rename(b -> a)` onto `a`'s vacated link, `A-947` Round 22
  /// `R21-P5`), and those nodes' homes that a rename refills (a copy from another file into the
  /// home) (A-669).
  fn handed_in(&self, effects: &[Effect]) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut handed = BTreeSet::new();
    let mut homes = BTreeSet::new();
    let mut copied_into = BTreeSet::new();
    for (idx, effect) in effects.iter().enumerate() {
      if let Effect::SetContent(path, _, _, ContentSource::Copied(from, _)) = effect {
        let followed_by_unlink_heir = matches!(
          effects.get(idx.saturating_add(1)),
          Some(Effect::RemoveHardlink(removed)) if removed == path
        );
        if followed_by_unlink_heir && self.hardlinks.get(path) == Some(from) {
          handed.insert(path.clone());
          homes.insert(from.clone());
        } else {
          copied_into.insert(path.clone());
        }
      }
    }
    let refilled = homes.intersection(&copied_into).cloned().collect();
    (handed, refilled)
  }

  /// Restates the accepted effects of a clean rebase as the work's changes over the head and its
  /// journal: each content effect's file, omitting pure in-place byte-identical `Mapped` edits
  /// from both `journal` and `changed` (`A-202`, `A-947` Round-26 `R25-P3`) while retaining every
  /// file whose bytes differ from the head or whose structural recreation/swap/survivor-link edit
  /// emits content-writing ops in `journal` (`A-947` Round-23 `R22-P3`); the journal is the effects
  /// as declared operations in head coordinates (a content op keeps its mapped range, a file new to
  /// the head is created first), in the order a volume with real inodes replays them
  /// ([`in_replay_order`], A-663): each hard link where the node it names still stands at the name
  /// it names it by, and one made where the head holds another after that one's removal. A node handed
  /// on to a link with the work's writes is restated as the work made it, the writes on its home and
  /// then the home's removal ([`Green::handed_in`], A-669). A node the work's removal or replacement
  /// of its home hands on to a link is in the changes at that link, holding the node's bytes, and in
  /// no operation of the journal ([`Green::heirs_of`], A-677). The green is not touched.
  fn rebased_from(
    &self,
    mut effects: Vec<Effect>,
    to: u64,
    post_state: crate::named::Post<'_>,
  ) -> Rebased {
    self.make_mapped(&mut effects, post_state, &[]);
    // The links the version's removals and replacements hand a node to, as the commit hands it on (A-669's rule).
    let heirs = self.heirs_of(&effects);
    // The head's links the effects remove themselves (a link's rename over one): a link made at such a name follows
    // that removal and needs none of its own.
    let removed_links = removed_links(&effects);
    // The nodes handed on with the work's writes (A-669): each is restated as the work made it, the writes on the
    // node's home and then the home's removal (none where a rename refills the home, whose own restatement replaces
    // it), since a volume's link names the node already. The link's removal and the node's mode and attributes at it
    // are the commit's.
    let (handed, refilled) = self.handed_in(&effects);
    let mut out = RestateWholeOut::default();
    let actions = in_replay_order(self, effects, &handed);
    let drop_remove_xattr = unreplayable_remove_xattr_paths(self, &actions, &handed);
    out.pre_remove = PreRemoveXattrs::collect(self, &actions, (&removed_links, &drop_remove_xattr));
    for action in actions {
      self.restate_whole_action(
        action,
        (&removed_links, &handed, &refilled, &drop_remove_xattr),
        &mut out,
      );
    }
    // After the work's own changes, as the commit applies its node moves after the version's effects.
    out.changed.extend(heirs);
    // Keep every path whose bytes differ from the head AND every `Some` entry read by content
    // writes in `journal` (`A-947` Round 23 `R22-P3`, matching `prune_unchanged_rebased`).
    let written = journal_content_paths(&out.journal);
    out.changed.retain(|path, after| match after {
      Some(bytes) => {
        written.contains(path.as_str())
          || !same_content(Some(bytes.as_slice()), self.content.get(path))
      }
      None => !same_content(None, self.content.get(path)),
    });
    Rebased::Rebased {
      version: to,
      changed: out.changed,
      journal: out.journal,
    }
  }

  /// Restates one [`ReplayAction`] into `out` for [`Green::rebased_from`].
  fn restate_whole_action(
    &self,
    action: ReplayAction,
    (removed_links, handed, refilled, drop_remove_xattr): (
      &BTreeSet<String>,
      &BTreeSet<String>,
      &BTreeSet<String>,
      &BTreeSet<String>,
    ),
    out: &mut RestateWholeOut,
  ) {
    use crate::increment::VolumeOp;
    let RestateWholeOut {
      copies,
      moved_from,
      emptied,
      pre_remove,
      journal,
      changed,
    } = out;
    let effect = match action {
      ReplayAction::Effect(effect) => effect,
      ReplayAction::LinkFromSurvivor {
        path,
        target,
        from_len,
        edits,
        bytes,
      } => {
        emptied.remove(&path);
        journal.push(VolumeOp::Link {
          path: path.clone(),
          target,
        });
        journal.extend(content_volume_ops(&path, &edits, from_len));
        changed.insert(path, Some(bytes));
        return;
      }
      ReplayAction::Materialized(entry) => {
        if let Some((file_path, bytes)) =
          self.restate_materialized(entry, (removed_links, copies, emptied), journal)
        {
          changed.insert(file_path, Some(bytes));
        }
        return;
      }
    };
    match effect {
      Effect::Special(path, node) => {
        let standing = self.effective_has_special(&path, copies);
        pre_remove.emit_before_unlink(&path, standing && !emptied.contains(&path), journal);
        restate_replace_unlink(standing, &path, emptied, journal);
        let mode = self.effective_mode(&path, copies).unwrap_or(0);
        journal.push(VolumeOp::Mknod {
          path: path.clone(),
          node,
          mode,
        });
        pre_remove.emit_preserved_special(&path, journal);
      }
      Effect::RemoveSpecial(path) => {
        pre_remove.emit_before_unlink(&path, !emptied.contains(&path), journal);
        vacate_once(path, emptied, journal);
      }
      Effect::RemoveHardlink(path) | Effect::Mode(path, _) | Effect::SetXattr(path, ..)
        if handed.contains(&path) => {}
      Effect::SetContent(path, bytes, _, ContentSource::Copied(home, edits))
        if handed.contains(&path) =>
      {
        let home_len = self.content.get(&home).map_or(0, |held| held.len());
        journal.extend(content_volume_ops(&home, &edits, home_len));
        changed.insert(path, Some(bytes.unwrap_or_default()));
      }
      Effect::SetContent(path, bytes, _, ContentSource::Copied(from, edits)) => {
        emptied.remove(&path);
        self.restate_sourced(
          (path, bytes.unwrap_or_default(), from, edits),
          (copies, moved_from),
          (journal, changed),
        );
      }
      Effect::SetContent(path, bytes, ops, source) => {
        if self.mapped_whole_unchanged(&path, bytes.as_deref(), &source, (copies, emptied)) {
          return;
        }
        let was_emptied = emptied.remove(&path);
        let standing_len = self.effective_content_len(&path, copies);
        let absent = standing_len.is_none() || was_emptied;
        restate_content_ops(&path, &ops, absent, standing_len.unwrap_or(0), journal);
        changed.insert(path, Some(bytes.unwrap_or_default()));
      }
      Effect::RemoveContent(path) => {
        let was_moved = moved_from.remove(&path);
        if emptied.insert(path.clone()) && !was_moved && !refilled.contains(&path) {
          journal.push(VolumeOp::Unlink { path: path.clone() });
        }
        changed.insert(path, None);
      }
      Effect::MakeDir(path) => {
        emptied.remove(&path);
        journal.push(VolumeOp::Mkdir { path });
      }
      Effect::RemoveDir(path) => {
        pre_remove.emit_before_rmdir(&path, journal);
        journal.push(VolumeOp::Rmdir { path });
      }
      Effect::Mode(path, mode) => journal.push(VolumeOp::SetMode { path, mode }),
      Effect::Symlink(path, target) => {
        restate_replace_unlink(
          self.effective_has_symlink(&path, copies),
          &path,
          emptied,
          journal,
        );
        journal.push(VolumeOp::Symlink { path, target });
      }
      Effect::RemoveSymlink(path) | Effect::RemoveHardlink(path) => {
        vacate_once(path, emptied, journal);
      }
      Effect::Hardlink(path, target, _) => {
        let needs_unlink =
          self.effective_has_hardlink(&path, copies) && !removed_links.contains(&path);
        restate_replace_unlink(needs_unlink, &path, emptied, journal);
        journal.push(VolumeOp::Link { path, target });
      }
      Effect::SetXattr(path, name, value) => {
        journal.push(VolumeOp::SetXattr { path, name, value });
      }
      Effect::RemoveXattr(path, name) => {
        if pre_remove.should_emit_post(&path, &name, drop_remove_xattr) {
          journal.push(VolumeOp::RemoveXattr { path, name });
        }
      }
      Effect::CopyTree {
        dst,
        from,
        version,
        replace,
        ..
      } => {
        emptied.retain(|path| !copy::in_tree(path, &dst));
        copies.push(RestatedCopy {
          dst: dst.clone(),
          from: from.clone(),
          version,
        });
        journal.push(VolumeOp::Copy {
          from,
          to: dst,
          version,
          replace,
        });
      }
    }
  }
}

/// Emits `VolumeOp::Create` (when `absent` on the volume or emptied earlier in this rebase) and
/// restated content ops over `standing_len` (`0` when newly created) for [`Green::rebased_from`]
/// and [`Green::rebased_from_parts`] (`A-947` Round 20 `R19-P2`, Round 35 `R34-M5`).
fn restate_content_ops(
  path: &str,
  ops: &[Op],
  absent: bool,
  standing_len: u64,
  journal: &mut Vec<crate::increment::VolumeOp>,
) {
  if absent {
    journal.push(crate::increment::VolumeOp::Create {
      path: path.to_owned(),
    });
  }
  let head_len = if absent { 0 } else { standing_len };
  journal.extend(content_volume_ops(path, ops, head_len));
}

/// Whether `path` lies inside any destination tree restated by an earlier `VolumeOp::Copy`.
fn under_restated_copy(path: &str, copies: &[RestatedCopy]) -> bool {
  copies.iter().any(|entry| copy::in_tree(path, &entry.dst))
}

/// Whether `head[in_start..in_start + len]` equals `head[out_pos..out_pos + len]`, short-circuiting
/// identical-offset self-comparisons in O(1).
fn head_slice_matches(head: &[u8], in_start: u64, out_pos: u64, len: u64) -> bool {
  if len == 0 || in_start == out_pos {
    return true;
  }
  let (Ok(src), Ok(dst), Ok(count)) = (
    usize::try_from(in_start),
    usize::try_from(out_pos),
    usize::try_from(len),
  ) else {
    return false;
  };
  let Some(lhs) = src.checked_add(count).and_then(|end| head.get(src..end)) else {
    return false;
  };
  let Some(rhs) = dst.checked_add(count).and_then(|end| head.get(dst..end)) else {
    return false;
  };
  lhs == rhs
}

/// Whether `post_state.span(src, len)` equals `head[out_pos..]`, returning the matched byte count.
fn post_span_matches_head(
  head: &[u8],
  out_pos: u64,
  post_state: crate::named::Post<'_>,
  (src, len): (u64, u64),
) -> Option<u64> {
  let bytes = post_state.span(src, len);
  let dst = usize::try_from(out_pos).ok()?;
  let end = dst.checked_add(bytes.len())?;
  (head.get(dst..end) == Some(bytes.as_ref())).then_some(len_of(&bytes))
}

/// Whether `apply(head, ops, post_state) == head` without allocating or scanning unshifted head
/// bytes (O(edit_size) for unshifted overwrites, `A-947` Round-26 `R25-P3`).
fn ops_match_head(head: &[u8], ops: &[Op], post_state: crate::named::Post<'_>) -> bool {
  let head_len = len_of(head);
  if made_len(head_len, ops, post_state.len()) != head_len {
    return false;
  }
  let (mut pos, mut out) = (0u64, 0u64);
  for op in ops {
    if op.at > pos {
      let clamped_pos = pos.min(head_len);
      let gap = op.at.min(head_len).saturating_sub(clamped_pos);
      if !head_slice_matches(head, clamped_pos, out, gap) {
        return false;
      }
      out = out.saturating_add(gap);
      pos = op.at;
    }
    match op.kind {
      OpKind::Delete => pos = pos.saturating_add(op.len),
      OpKind::Truncate => pos = head_len,
      OpKind::Overwrite | OpKind::Insert | OpKind::Extend => {
        let Some(written) = post_span_matches_head(head, out, post_state, (op.src, op.len)) else {
          return false;
        };
        out = out.saturating_add(written);
        if op.kind == OpKind::Overwrite {
          pos = pos.saturating_add(op.len);
        }
      }
      _ => {}
    }
  }
  let tail = head_len.saturating_sub(pos);
  head_slice_matches(head, pos, out, tail) && out.saturating_add(tail) == head_len
}

/// Records `path` as emptied and emits at most one `VolumeOp::Unlink` per vacate cycle (`A-947`
/// Round-25 `R24-P3`).
fn vacate_once(
  path: String,
  emptied: &mut BTreeSet<String>,
  journal: &mut Vec<crate::increment::VolumeOp>,
) {
  if emptied.insert(path.clone()) {
    journal.push(crate::increment::VolumeOp::Unlink { path });
  }
}

/// Clears `path` from `emptied` and emits `VolumeOp::Unlink` only when `existed` at HEAD and
/// `path` was not already vacated earlier in this rebase (`A-947` Round-25 `R24-P3`).
fn restate_replace_unlink(
  existed: bool,
  path: &str,
  emptied: &mut BTreeSet<String>,
  journal: &mut Vec<crate::increment::VolumeOp>,
) {
  let was_emptied = emptied.remove(path);
  if existed && !was_emptied {
    journal.push(crate::increment::VolumeOp::Unlink {
      path: path.to_owned(),
    });
  }
}

/// Paths whose post-rebase bytes are read by restated content-writing operations in `journal`
/// (`A-947` Round 23 `R22-P3`).
fn journal_content_paths(journal: &[crate::increment::VolumeOp]) -> BTreeSet<&str> {
  use crate::increment::VolumeOp;
  journal
    .iter()
    .filter_map(|op| match op {
      VolumeOp::Overwrite { path, .. }
      | VolumeOp::Insert { path, .. }
      | VolumeOp::Extend { path, .. } => Some(path.as_str()),
      _ => None,
    })
    .collect()
}

/// Restores `made = true` on any [`Effect::Hardlink`] reconstructed from [`Applied::Hardlink`]
/// whose `(path, target)` came from a `NodeOrigin::Made` link in `inc` (`A-947` Round 21
/// `R20-P2`), keeping chain-entry and `computed_wire` formats unchanged while preserving exact
/// primary/replica parity in `NodeMoves` and `in_replay_order`.
fn mark_made_hardlinks(effects: &mut [Effect], inc: &Increment) {
  if inc.doc.nodes.node(0).is_none()
    || !effects
      .iter()
      .any(|effect| matches!(effect, Effect::Hardlink(_, _, false)))
  {
    return;
  }
  let resolved = Green::resolve(inc);
  for effect in effects {
    if let Effect::Hardlink(path, target, made) = effect
      && !*made
      && let Some(link) = resolved.hardlinks.get(path.as_str())
      && let Some((_, Some(home))) = resolved.link_node(link)
      && home == target.as_str()
    {
      *made = true;
    }
  }
}

/// Payload materialized from a canonical HEAD inode when a cyclic `Base` hardlink has no acyclic
/// surviving HEAD alias (`A-947` Round 24 `R23-P1`).
enum MaterializedNode {
  File(Vec<u8>),
  Special(SpecialNode),
}

/// Complete materialized regular-file or special-node entry emitted for a cycle-broken `Base`
/// hardlink (`A-947` Round 24 `R23-P1`).
struct MaterializedEntry {
  path: String,
  node: MaterializedNode,
  mode: Option<u32>,
  xattrs: Vec<(String, Vec<u8>)>,
}

/// One emitted action from [`in_replay_order`]: either a restated [`Effect`], a cycle-broken
/// regular-file rename restored via `VolumeOp::Link` against a surviving hardlink of its source
/// followed by any mapped post-rename edits (`A-947` Round 22 `R21-P2`), or a cycle-broken `Base`
/// hardlink materialized directly from its canonical HEAD inode (`A-947` Round 24 `R23-P1`).
enum ReplayAction {
  Effect(Effect),
  LinkFromSurvivor {
    path: String,
    target: String,
    from_len: u64,
    edits: Vec<Op>,
    bytes: Vec<u8>,
  },
  Materialized(MaterializedEntry),
}

/// One atomic unit in [`in_replay_order`]: either a single action, or a regular-file rename paired
/// with its immediate source removal (`SetContent(dst, Copied(from))` + `RemoveContent(from)`) so
/// topological ordering never splits a rename from its source removal (`A-947` Round 21 `R20-P3`,
/// Round 22 `R21-P1`/`R21-P2`/`R21-P3`/`R21-P5`).
struct ReplayStep {
  action: ReplayAction,
  paired_removal: Option<Effect>,
  /// Explicit prerequisite step (an unbroken rename or a new `Base` hardlink whose output this
  /// step links to).
  depends_on: Option<usize>,
  /// Path whose `vacates` must run strictly after this step (keeps a HEAD alias alive until a
  /// retargeted `Base` hardlink attaches to it).
  keep_alive: Option<String>,
}

impl ReplayStep {
  /// The path this step removes or moves away from, freeing that name for a later occupation.
  fn vacates(&self, handed: &BTreeSet<String>) -> Option<&str> {
    let ReplayAction::Effect(primary) = &self.action else {
      return None;
    };
    match primary {
      Effect::RemoveContent(path)
      | Effect::RemoveSymlink(path)
      | Effect::RemoveSpecial(path)
      | Effect::RemoveDir(path) => Some(path.as_str()),
      Effect::RemoveHardlink(path) if !handed.contains(path) => Some(path.as_str()),
      Effect::SetContent(_, _, _, ContentSource::Copied(from, _))
        if self.paired_removal.is_some() =>
      {
        Some(from.as_str())
      }
      _ => None,
    }
  }

  /// The path this step creates or moves a node into (including `CopyTree { dst, .. }`,
  /// `A-947` Round 22 `R21-P3`).
  fn occupies(&self, handed: &BTreeSet<String>, roots: &[&str]) -> Option<&str> {
    match &self.action {
      ReplayAction::LinkFromSurvivor { path, .. }
      | ReplayAction::Materialized(MaterializedEntry { path, .. }) => Some(path.as_str()),
      ReplayAction::Effect(primary) => match primary {
        Effect::SetContent(path, _, _, ContentSource::Created(_))
        | Effect::MakeDir(path)
        | Effect::Symlink(path, _)
        | Effect::Hardlink(path, _, _)
        | Effect::Special(path, _)
        | Effect::CopyTree { dst: path, .. } => Some(path.as_str()),
        Effect::SetContent(path, _, _, ContentSource::Copied(..))
          if !handed.contains(path) && !copy_restate::copied_edit(primary, roots) =>
        {
          Some(path.as_str())
        }
        _ => None,
      },
    }
  }

  /// The path of a node newly created in this increment (`Create` or `Mknod`) that a
  /// `NodeOrigin::Made` hardlink may target.
  fn creates_node(&self) -> Option<&str> {
    let ReplayAction::Effect(primary) = &self.action else {
      return None;
    };
    match primary {
      Effect::SetContent(path, _, _, ContentSource::Created(_)) | Effect::Special(path, _) => {
        Some(path.as_str())
      }
      _ => None,
    }
  }

  /// Homes whose base node this step removes or moves away (excluding copied-tree edits and
  /// `handed` writes, which edit the home in place).
  fn unhomes(&self, handed: &BTreeSet<String>, roots: &[&str]) -> [Option<&str>; 2] {
    let ReplayAction::Effect(primary) = &self.action else {
      return [None, None];
    };
    if copy_restate::copied_edit(primary, roots) || self.handed_home(handed).is_some() {
      return [None, None];
    }
    primary.unhomes()
  }

  /// The home modified in place by a `handed` write step, if this is one.
  fn handed_home(&self, handed: &BTreeSet<String>) -> Option<&str> {
    let ReplayAction::Effect(Effect::SetContent(path, _, _, ContentSource::Copied(home, _))) =
      &self.action
    else {
      return None;
    };
    handed.contains(path).then_some(home.as_str())
  }

  /// The target path of a non-handed metadata effect (`Mode`, `SetXattr`, `RemoveXattr`).
  fn metadata_path(&self, handed: &BTreeSet<String>) -> Option<&str> {
    let ReplayAction::Effect(primary) = &self.action else {
      return None;
    };
    match primary {
      Effect::Mode(path, _) | Effect::SetXattr(path, ..) | Effect::RemoveXattr(path, _)
        if !handed.contains(path) =>
      {
        Some(path.as_str())
      }
      _ => None,
    }
  }

  /// If this step is a paired regular-file rename (`from -> dst`), returns `(from, dst)`.
  fn rename_pair(&self) -> Option<(&str, &str)> {
    let ReplayAction::Effect(Effect::SetContent(dst, _, _, ContentSource::Copied(from, _))) =
      &self.action
    else {
      return None;
    };
    self
      .paired_removal
      .is_some()
      .then_some((from.as_str(), dst.as_str()))
  }

  /// The primary path affected by this step.
  fn path(&self) -> &str {
    match &self.action {
      ReplayAction::Effect(effect) => effect.path(),
      ReplayAction::LinkFromSurvivor { path, .. }
      | ReplayAction::Materialized(MaterializedEntry { path, .. }) => path.as_str(),
    }
  }

  /// Converts a cycle-breaking regular-file rename with no surviving hardlinks into a `Created`
  /// file write, dropping its paired source removal.
  fn break_cycle_created(&mut self) {
    if let ReplayAction::Effect(Effect::SetContent(_, _, _, source)) = &mut self.action {
      *source = ContentSource::Created(Vec::new());
    }
    self.paired_removal = None;
  }

  /// Converts a cycle-breaking regular-file rename whose source has a surviving hardlink `target`
  /// into [`ReplayAction::LinkFromSurvivor`] so inode identity and post-rename edits are both
  /// preserved (`A-947` Round 22 `R21-P2`).
  fn break_cycle_linked(&mut self, target: String, from_len: u64, dep: Option<usize>) {
    let placeholder = ReplayAction::Effect(Effect::RemoveDir(String::new()));
    let prev = core::mem::replace(&mut self.action, placeholder);
    let ReplayAction::Effect(Effect::SetContent(path, bytes, _, ContentSource::Copied(_, edits))) =
      prev
    else {
      self.action = prev;
      return;
    };
    self.action = ReplayAction::LinkFromSurvivor {
      path,
      target,
      from_len,
      edits,
      bytes: bytes.unwrap_or_default(),
    };
    self.paired_removal = None;
    self.depends_on = dep;
  }
}

/// Strict directory ancestors of `path`, nearest first (`"a/b/c"` yields `"a/b"`, `"a"`).
fn strict_ancestors(path: &str) -> impl Iterator<Item = &str> {
  let mut current = path;
  std::iter::from_fn(move || {
    let slash = current.rfind('/')?;
    current = current.get(..slash)?;
    (!current.is_empty()).then_some(current)
  })
}

/// Groups `effects` into [`ReplayStep`]s, pairing each non-handed, non-copied regular-file rename
/// `SetContent(dst, Copied(from))` with its immediate `RemoveContent(from)` partner.
fn group_replay_steps(
  effects: Vec<Effect>,
  handed: &BTreeSet<String>,
  roots: &[&str],
) -> Vec<ReplayStep> {
  let mut iter = effects.into_iter().peekable();
  let mut steps = Vec::new();
  while let Some(effect) = iter.next() {
    let paired_removal = if let Effect::SetContent(dst, _, _, ContentSource::Copied(from, _)) =
      &effect
      && !handed.contains(dst)
      && !copy_restate::copied_edit(&effect, roots)
      && matches!(iter.peek(), Some(Effect::RemoveContent(removed)) if removed == from)
    {
      iter.next()
    } else {
      None
    };
    steps.push(ReplayStep {
      action: ReplayAction::Effect(effect),
      paired_removal,
      depends_on: None,
      keep_alive: None,
    });
  }
  steps
}

/// How [`break_rename_cycles`] breaks one cycle edge.
enum CycleBreak {
  Created(usize),
  Linked {
    idx: usize,
    target: String,
    from_len: u64,
    dep: Option<usize>,
  },
}

/// Collects the sets of paths vacated and occupied across `steps`.
fn collect_step_paths(
  steps: &[ReplayStep],
  handed: &BTreeSet<String>,
  roots: &[&str],
) -> (BTreeSet<String>, BTreeSet<String>) {
  let mut vacated = BTreeSet::new();
  let mut occupied = BTreeSet::new();
  for step in steps {
    if let Some(path) = step.vacates(handed) {
      vacated.insert(path.to_owned());
    }
    if let Some(path) = step.occupies(handed, roots) {
      occupied.insert(path.to_owned());
    }
  }
  (vacated, occupied)
}

/// Returns a HEAD hardlink of `home` that is neither vacated nor occupied anywhere in `steps`.
fn untouched_head_link(
  green: &Green,
  home: &str,
  vacated: &BTreeSet<String>,
  occupied: &BTreeSet<String>,
) -> Option<String> {
  green.links_to.get(home)?.iter().find_map(|link| {
    (!vacated.contains(link.as_str()) && !occupied.contains(link.as_str())).then(|| link.clone())
  })
}

/// Indexes the first `Base` [`Effect::Hardlink`] step `(step_idx, link_path)` per target home so
/// [`score_cycle_break`] avoids scanning `steps` per cycle candidate (`A-947` Round-27 `R26-M2`).
fn index_base_links_by_home(steps: &[ReplayStep]) -> BTreeMap<String, (usize, String)> {
  let mut by_home = BTreeMap::new();
  for (idx, step) in steps.iter().enumerate() {
    if let ReplayAction::Effect(Effect::Hardlink(path, target, false)) = &step.action {
      by_home
        .entry(target.clone())
        .or_insert_with(|| (idx, path.clone()));
    }
  }
  by_home
}

/// Preference rank for breaking a paired regular-file rename in a cycle (`A-947` Round 22 `R21-P2`,
/// Round 25 `R24-P1`): no surviving hardlinks first, else an untouched HEAD hardlink, else a new
/// `Base` hardlink created in this increment.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum BreakRank {
  Created,
  UntouchedHeadLink,
  NewBaseLink,
}

/// Whether `path` is occupied by any node kind at HEAD (`A-947` Round 25 `R24-P1`, `R24-P2`).
fn path_exists_at_head(green: &Green, path: &str) -> bool {
  green.content.contains_key(path)
    || green.hardlinks.contains_key(path)
    || green.symlinks.contains_key(path)
    || green.specials.contains_key(path)
    || green.dirs.contains_key(path)
}

/// Wave-scoped read-only indexes shared across all cyclic SCCs in [`break_rename_cycles`].
struct CycleBreakWave<'w> {
  vacated: &'w BTreeSet<String>,
  occupied: &'w BTreeSet<String>,
  base_links: &'w BTreeMap<String, (usize, String)>,
}

/// Scores one paired regular-file rename candidate `idx` for cycle breaking, preferring a fresh
/// destination (`!path_exists_at_head`) so recomposing the restated journal avoids creating or
/// linking over a renamed-away base path when a fresh destination is in the cycle (`A-947` Round
/// 25 `R24-P1`), then ordering by [`BreakRank`].
fn score_cycle_break(
  green: &Green,
  steps: &[ReplayStep],
  idx: usize,
  wave: &CycleBreakWave<'_>,
) -> Option<((bool, BreakRank), CycleBreak)> {
  let (from, dst) = steps.get(idx)?.rename_pair()?;
  let dst_at_head = path_exists_at_head(green, dst);
  let from_len = green.content.get(from).map_or(0, |held| held.len());
  let (rank, chosen) =
    if let Some(target) = untouched_head_link(green, from, wave.vacated, wave.occupied) {
      (
        BreakRank::UntouchedHeadLink,
        CycleBreak::Linked {
          idx,
          target,
          from_len,
          dep: None,
        },
      )
    } else if let Some((link_idx, target)) = wave.base_links.get(from) {
      (
        BreakRank::NewBaseLink,
        CycleBreak::Linked {
          idx,
          target: target.clone(),
          from_len,
          dep: Some(*link_idx),
        },
      )
    } else {
      (BreakRank::Created, CycleBreak::Created(idx))
    };
  Some(((dst_at_head, rank), chosen))
}

/// Picks the best edge in `cycle` to break without severing hardlink inode identity (`A-947`
/// Round 22 `R21-P2`, Round 25 `R24-P1`, Round 27 `R26-M2`): prefers a fresh destination over an
/// occupied HEAD path, then no surviving hardlinks (`Created`), else an untouched HEAD hardlink
/// (`LinkFromSurvivor`), else a new `Base` hardlink created in this increment.
fn choose_cycle_break(
  green: &Green,
  steps: &[ReplayStep],
  cycle: &[usize],
  wave: &CycleBreakWave<'_>,
) -> Option<CycleBreak> {
  let mut best_score: Option<(bool, BreakRank)> = None;
  let mut best_pick: Option<CycleBreak> = None;
  for &idx in cycle {
    if let Some((score, pick)) = score_cycle_break(green, steps, idx, wave)
      && best_score.is_none_or(|prev| score < prev)
    {
      best_score = Some(score);
      best_pick = Some(pick);
    }
  }
  best_pick
}

/// Iterative Tarjan SCC state over the `unemitted` subgraph (`A-947` Round-27 `R26-M2`), avoiding
/// recursion so arbitrarily deep graphs never overflow the call stack.
struct TarjanScc {
  in_unemitted: Vec<bool>,
  index_of: Vec<Option<usize>>,
  lowlink: Vec<usize>,
  on_stack: Vec<bool>,
  tarjan_stack: Vec<usize>,
  next_index: usize,
  cyclic_sccs: Vec<Vec<usize>>,
}

impl TarjanScc {
  /// Initializes Tarjan state restricted to `unemitted` over `len` vertices.
  fn new(len: usize, unemitted: &[usize]) -> Self {
    let mut in_unemitted = vec![false; len];
    for &idx in unemitted {
      if let Some(slot) = in_unemitted.get_mut(idx) {
        *slot = true;
      }
    }
    Self {
      in_unemitted,
      index_of: vec![None; len],
      lowlink: vec![0; len],
      on_stack: vec![false; len],
      tarjan_stack: Vec::new(),
      next_index: 0,
      cyclic_sccs: Vec::new(),
    }
  }

  /// Marks `node` discovered and pushes it onto the Tarjan stack.
  fn discover(&mut self, node: usize) {
    let id = self.next_index;
    self.next_index = self.next_index.saturating_add(1);
    if let Some(slot) = self.index_of.get_mut(node) {
      *slot = Some(id);
    }
    if let Some(slot) = self.lowlink.get_mut(node) {
      *slot = id;
    }
    if let Some(slot) = self.on_stack.get_mut(node) {
      *slot = true;
    }
    self.tarjan_stack.push(node);
  }

  /// Completes `cur`: propagates `lowlink` to `parent` and pops any cyclic SCC rooted at `cur`.
  fn finish_node(&mut self, cur: usize, parent: Option<usize>) {
    let cur_low = self.lowlink.get(cur).copied().unwrap_or(usize::MAX);
    if let Some(parent_node) = parent
      && let Some(slot) = self.lowlink.get_mut(parent_node)
    {
      *slot = (*slot).min(cur_low);
    }
    if self.index_of.get(cur).copied().flatten() != Some(cur_low) {
      return;
    }
    let mut comp = Vec::new();
    while let Some(member) = self.tarjan_stack.pop() {
      if let Some(slot) = self.on_stack.get_mut(member) {
        *slot = false;
      }
      comp.push(member);
      if member == cur {
        break;
      }
    }
    if comp.len() > 1 {
      comp.sort_unstable();
      self.cyclic_sccs.push(comp);
    }
  }

  /// Explores the component reachable from `start` iteratively.
  fn walk_from(&mut self, start: usize, edges: &[Vec<usize>]) {
    self.discover(start);
    let mut call_stack = vec![(start, 0usize)];
    while let Some((node, edge_pos)) = call_stack.last_mut() {
      let cur = *node;
      let Some(&next) = edges.get(cur).and_then(|outs| outs.get(*edge_pos)) else {
        call_stack.pop();
        let parent = call_stack.last().map(|&(parent_node, _)| parent_node);
        self.finish_node(cur, parent);
        continue;
      };
      *edge_pos = edge_pos.saturating_add(1);
      if !self.in_unemitted.get(next).copied().unwrap_or(false) {
        continue;
      }
      if self.index_of.get(next).copied().flatten().is_none() {
        self.discover(next);
        call_stack.push((next, 0));
      } else if self.on_stack.get(next).copied().unwrap_or(false)
        && let Some(next_id) = self.index_of.get(next).copied().flatten()
        && let Some(slot) = self.lowlink.get_mut(cur)
      {
        *slot = (*slot).min(next_id);
      }
    }
  }
}

/// Computes all cyclic strongly connected components (`len > 1`, sorted deterministically by min
/// step index) within `unemitted` in O(V + E) (`A-947` Round-27 `R26-M2`).
fn tarjan_cyclic_sccs(len: usize, unemitted: &[usize], edges: &[Vec<usize>]) -> Vec<Vec<usize>> {
  let mut state = TarjanScc::new(len, unemitted);
  for &start in unemitted {
    if state.index_of.get(start).copied().flatten().is_none() {
      state.walk_from(start, edges);
    }
  }
  state
    .cyclic_sccs
    .sort_unstable_by_key(|comp| comp.first().copied().unwrap_or(usize::MAX));
  state.cyclic_sccs
}

/// Cyclic SCCs containing paired regular-file renames together with the wave's structural
/// dependency edges (`A-947` Round-29 `R28-M5`).
struct RenameSccs {
  sccs: Vec<Vec<usize>>,
  edges: Vec<Vec<usize>>,
}

/// Finds all cyclic strongly connected components containing at least one paired regular-file
/// rename in one O((V + E) log V) pass (`A-947` Round 25 `R24-P1`, Round 27 `R26-M2`, Round 29
/// `R28-M5`).
fn find_structural_rename_sccs(
  steps: &[ReplayStep],
  handed: &BTreeSet<String>,
  roots: &[&str],
) -> RenameSccs {
  #[cfg(test)]
  BREAK_CYCLE_GRAPH_BUILDS.with(|count| count.set(count.get().saturating_add(1)));
  let index = ReplayIndex::build(steps, handed, roots);
  let mut graph = ReplayGraph::new(steps.len());
  for (idx, step) in steps.iter().enumerate() {
    add_step_edges_inner(idx, step, &index, (handed, roots), false, &mut graph);
  }
  drop(index);
  let Err(OrderCycle {
    unemitted, edges, ..
  }) = graph.order_checked_with_edges()
  else {
    return RenameSccs {
      sccs: Vec::new(),
      edges: Vec::new(),
    };
  };
  let sccs = tarjan_cyclic_sccs(steps.len(), &unemitted, &edges)
    .into_iter()
    .filter(|comp| {
      comp
        .iter()
        .any(|&idx| steps.get(idx).and_then(ReplayStep::rename_pair).is_some())
    })
    .collect();
  RenameSccs { sccs, edges }
}

/// Outcome of applying one [`CycleBreak`]: optional detached `(from, RemoveContent(from))` plus
/// optional `dst` path converted into `ContentSource::Created` (`A-947` Round-31 `R30-M2`).
struct AppliedCycleBreak {
  detached: Option<(String, Effect)>,
  created_dst: Option<String>,
}

/// Applies one chosen [`CycleBreak`] onto `steps`, returning its `(from, RemoveContent(from))`
/// pair and any `dst` converted to `ContentSource::Created` so [`break_rename_cycles`] can detach
/// uncovered removals and preserve standing HEAD metadata (`A-947` Round 25 `R24-P1`, Round 31
/// `R30-M2`).
fn apply_cycle_break(steps: &mut [ReplayStep], chosen: CycleBreak) -> AppliedCycleBreak {
  let idx = match chosen {
    CycleBreak::Created(idx) | CycleBreak::Linked { idx, .. } => idx,
  };
  let pair = steps
    .get(idx)
    .and_then(ReplayStep::rename_pair)
    .map(|(from, dst)| (from.to_owned(), dst.to_owned()));
  let (from, dst) = match pair {
    Some((from, dst)) => (Some(from), Some(dst)),
    None => (None, None),
  };
  let removal = steps
    .get_mut(idx)
    .and_then(|step| step.paired_removal.take());
  let created_dst = match chosen {
    CycleBreak::Created(idx) => {
      if let Some(step) = steps.get_mut(idx) {
        step.break_cycle_created();
      }
      dst
    }
    CycleBreak::Linked {
      idx,
      target,
      from_len,
      dep,
    } => {
      if let Some(step) = steps.get_mut(idx) {
        step.break_cycle_linked(target, from_len, dep);
      }
      None
    }
  };
  AppliedCycleBreak {
    detached: from.zip(removal),
    created_dst,
  }
}

/// Collects existing `Effect::Mode` paths and `Effect::SetXattr`/`RemoveXattr` names on
/// `created_dsts` in one pass over `steps` (`A-947` Round-31 `R30-M2`).
fn existing_cycle_created_meta(
  steps: &[ReplayStep],
  created_dsts: &BTreeSet<String>,
) -> (BTreeSet<String>, BTreeMap<String, BTreeSet<String>>) {
  let mut has_mode: BTreeSet<String> = BTreeSet::new();
  let mut touched_xattrs: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
  for step in steps {
    match &step.action {
      ReplayAction::Effect(Effect::Mode(path, _)) if created_dsts.contains(path) => {
        has_mode.insert(path.clone());
      }
      ReplayAction::Effect(Effect::SetXattr(path, name, _) | Effect::RemoveXattr(path, name))
        if created_dsts.contains(path) =>
      {
        touched_xattrs
          .entry(path.clone())
          .or_default()
          .insert(name.clone());
      }
      _ => {}
    }
  }
  (has_mode, touched_xattrs)
}

/// Preserves the exact standing HEAD mode and xattrs that `Green::submit` keeps on a regular-file
/// rename destination (`A-618`) after [`apply_cycle_break`] converts that rename into
/// `ContentSource::Created`, so `PathOrder::flush_replaced` and POSIX `Create` do not wipe
/// destination metadata on `rebase -> recompose -> resubmit` (`A-947` Round-31 `R30-M2`).
fn preserve_cycle_created_metadata(
  green: &Green,
  steps: &mut Vec<ReplayStep>,
  created_dsts: &BTreeSet<String>,
) {
  if created_dsts.is_empty() {
    return;
  }
  let (has_mode, touched_xattrs) = existing_cycle_created_meta(steps, created_dsts);
  for dst in created_dsts {
    if !green.content.contains_key(dst) {
      continue;
    }
    if !has_mode.contains(dst)
      && let Some(&mode) = green.modes.get(dst)
    {
      steps.push(ReplayStep {
        action: ReplayAction::Effect(Effect::Mode(dst.clone(), mode)),
        paired_removal: None,
        depends_on: None,
        keep_alive: None,
      });
    }
    let skipped = touched_xattrs.get(dst);
    for (name, value) in green.xattrs.of(dst) {
      if !skipped.is_some_and(|names| names.contains(&name)) {
        steps.push(ReplayStep {
          action: ReplayAction::Effect(Effect::SetXattr(dst.clone(), name, value.clone())),
          paired_removal: None,
          depends_on: None,
          keep_alive: None,
        });
      }
    }
  }
}

/// Whether `step` is a directory removal or creation (`RemoveDir`/`MakeDir`).
fn is_dir_step(step: &ReplayStep) -> bool {
  matches!(
    step.action,
    ReplayAction::Effect(Effect::RemoveDir(_) | Effect::MakeDir(_))
  )
}

/// Whether `path` lies strictly beneath directory `dir`.
fn under_dir(path: &str, dir: &str) -> bool {
  path
    .strip_prefix(dir)
    .is_some_and(|rest| rest.starts_with('/'))
}

/// Directories replaced inside `scc` (both `RemoveDir(d)` and `MakeDir(d)` belong to `scc`,
/// `A-947` Round-28 `R27-M6`).
fn replaced_dirs_in_scc<'a>(steps: &'a [ReplayStep], scc: &[usize]) -> BTreeSet<&'a str> {
  let mut rmdirs = BTreeSet::new();
  let mut mkdirs = BTreeSet::new();
  for &idx in scc {
    match steps.get(idx).map(|step| &step.action) {
      Some(ReplayAction::Effect(Effect::RemoveDir(dir))) => {
        rmdirs.insert(dir.as_str());
      }
      Some(ReplayAction::Effect(Effect::MakeDir(dir))) => {
        mkdirs.insert(dir.as_str());
      }
      _ => {}
    }
  }
  rmdirs.intersection(&mkdirs).copied().collect()
}

/// Whether paired rename `(from, dst)` lies strictly beneath one shared replaced directory in
/// `replaced_dirs` (forming an unavoidable individual 3-cycle `rename -> Rmdir(d) -> Mkdir(d) ->
/// rename`, `A-947` Round-28 `R27-M6`).
fn shares_replaced_dir(from: &str, dst: &str, replaced_dirs: &BTreeSet<&str>) -> bool {
  strict_ancestors(from).any(|anc| replaced_dirs.contains(anc) && under_dir(dst, anc))
}

/// Outermost (shallowest) directory in `replaced_dirs` that is a strict ancestor of `path`, if any
/// (`A-947` Round-30 `R29-M1`).
fn outermost_replaced_dir<'a>(path: &'a str, replaced_dirs: &BTreeSet<&str>) -> Option<&'a str> {
  strict_ancestors(path)
    .filter(|anc| replaced_dirs.contains(anc))
    .last()
}

/// Which hub-boundary cut owns a cross-boundary paired rename (`A-947` Round-30 `R29-M1`).
enum BoundarySide {
  Entering,
  Leaving,
}

/// Classifies a cross-boundary paired rename `(from, dst)` relative to `replaced_dirs` into
/// [`BoundarySide`]:
/// - `Entering`: outside->replaced renames (`None -> Some(_)`) and lexicographically downward
///   replaced->replaced renames (`src_dir > dst_dir`, entering the lexicographically smaller
///   replaced directory, `ReplayGraph` flow `dst_dir -> src_dir`);
/// - `Leaving`: replaced->outside renames (`Some(_) -> None`) and lexicographically upward
///   replaced->replaced renames (`src_dir < dst_dir`, leaving the lexicographically smaller
///   replaced directory, `ReplayGraph` flow `src_dir -> dst_dir`).
///
/// Because [`collect_hub_same_dir_breaks`] already broke every rename sharing a replaced ancestor,
/// `src_dir != dst_dir` whenever both are `Some`, so either full side makes all surviving
/// replaced-directory flows strictly monotonic in `replaced_dirs` and eliminates every cycle
/// routed through any `d ∈ replaced_dirs` in one wave.
fn classify_hub_boundary(
  from: &str,
  dst: &str,
  replaced_dirs: &BTreeSet<&str>,
) -> Option<BoundarySide> {
  match (
    outermost_replaced_dir(from, replaced_dirs),
    outermost_replaced_dir(dst, replaced_dirs),
  ) {
    (None, Some(_)) => Some(BoundarySide::Entering),
    (Some(_), None) => Some(BoundarySide::Leaving),
    (Some(src_dir), Some(dst_dir)) => match src_dir.cmp(dst_dir) {
      std::cmp::Ordering::Greater => Some(BoundarySide::Entering),
      std::cmp::Ordering::Less => Some(BoundarySide::Leaving),
      std::cmp::Ordering::Equal => None,
    },
    (None, None) => None,
  }
}

/// Candidate hub-boundary cut set for one replaced-directory SCC, scored by cut size, then
/// HEAD-occupied destinations, then hardlink-preserving breaks (`A-947` Round-30 `R29-M1`).
#[derive(Default)]
struct BoundaryCut {
  picks: Vec<CycleBreak>,
  head_dsts: usize,
  linked: usize,
}

impl BoundaryCut {
  /// Adds one scored cycle break to this candidate cut.
  fn push(&mut self, (dst_at_head, rank): (bool, BreakRank), pick: CycleBreak) {
    self.picks.push(pick);
    if dst_at_head {
      self.head_dsts = self.head_dsts.saturating_add(1);
    }
    if rank != BreakRank::Created {
      self.linked = self.linked.saturating_add(1);
    }
  }

  /// Comparison key preferring smaller cuts, then fewer HEAD-occupied destinations, then fewer
  /// hardlink breaks.
  fn score(&self) -> (usize, usize, usize) {
    (self.picks.len(), self.head_dsts, self.linked)
  }
}

/// Selects the better-scored non-empty [`BoundaryCut`], preferring `entering` on ties.
fn choose_better_boundary_cut(entering: BoundaryCut, leaving: BoundaryCut) -> Vec<CycleBreak> {
  match (entering.picks.is_empty(), leaving.picks.is_empty()) {
    (false, true) => entering.picks,
    (true, false) => leaving.picks,
    (false, false) if leaving.score() < entering.score() => leaving.picks,
    (false, false) => entering.picks,
    (true, true) => Vec::new(),
  }
}

/// Cuts all cycles routed across the boundaries of `replaced_dirs` inside `scc` in one wave for
/// any unbroken replaced-directory SCC (1-dir asymmetric cross-boundary, 2-dir outside-routed,
/// nested replaced dirs, cross-dir stars, and K-dir chains, `A-947` Round-29 `R28-M5`, Round-30
/// `R29-M1`).
fn collect_hub_boundary_breaks(
  green: &Green,
  steps: &[ReplayStep],
  scc: &[usize],
  replaced_dirs: &BTreeSet<&str>,
  wave: &CycleBreakWave<'_>,
) -> Vec<CycleBreak> {
  let mut entering = BoundaryCut::default();
  let mut leaving = BoundaryCut::default();
  for &idx in scc {
    let Some((from, dst)) = steps.get(idx).and_then(ReplayStep::rename_pair) else {
      continue;
    };
    let Some(side) = classify_hub_boundary(from, dst, replaced_dirs) else {
      continue;
    };
    if let Some((score, pick)) = score_cycle_break(green, steps, idx, wave) {
      match side {
        BoundarySide::Entering => entering.push(score, pick),
        BoundarySide::Leaving => leaving.push(score, pick),
      }
    }
  }
  choose_better_boundary_cut(entering, leaving)
}

/// Replaced-directory SCC metadata tracked across the O(V + E) wave break pass (`A-947` Round-29
/// `R28-M5`).
struct HubScc<'a> {
  scc_id: usize,
  replaced_dirs: BTreeSet<&'a str>,
  broke: bool,
}

/// Collects same-replaced-directory hub breaks for `scc` and appends remaining non-directory
/// vertices to `hub_non_dir` (tagged with `hub_idx` in `owner_hub`) for the single wave-wide
/// non-directory sub-SCC Tarjan pass (`A-947` Round-28 `R27-M6`, Round-29 `R28-M5`).
fn collect_hub_same_dir_breaks(
  green: &Green,
  steps: &[ReplayStep],
  (scc, hub_idx): (&[usize], usize),
  replaced_dirs: &BTreeSet<&str>,
  wave: &CycleBreakWave<'_>,
  (picks, hub_non_dir, owner_hub): (&mut Vec<CycleBreak>, &mut Vec<usize>, &mut [usize]),
) -> bool {
  let mut broke = false;
  for &idx in scc {
    if let Some((from, dst)) = steps.get(idx).and_then(ReplayStep::rename_pair)
      && shares_replaced_dir(from, dst, replaced_dirs)
      && let Some((_, pick)) = score_cycle_break(green, steps, idx, wave)
    {
      picks.push(pick);
      broke = true;
      continue;
    }
    if steps.get(idx).is_some_and(|step| !is_dir_step(step)) {
      hub_non_dir.push(idx);
      if let Some(slot) = owner_hub.get_mut(idx) {
        *slot = hub_idx;
      }
    }
  }
  broke
}

/// Runs the single wave-wide Tarjan pass over non-directory vertices of replaced-directory SCCs
/// (`hub_non_dir`), breaking every disjoint cross-boundary swap sub-cycle in one wave (`A-947`
/// Round-29 `R28-M5`).
fn collect_hub_sub_scc_breaks(
  green: &Green,
  steps: &[ReplayStep],
  (hub_non_dir, owner_hub, edges): (&[usize], &[usize], &[Vec<usize>]),
  wave: &CycleBreakWave<'_>,
  (hub_sccs, picks): (&mut [HubScc<'_>], &mut Vec<CycleBreak>),
) {
  for sub_scc in tarjan_cyclic_sccs(steps.len(), hub_non_dir, edges) {
    let Some(pick) = choose_cycle_break(green, steps, &sub_scc, wave) else {
      continue;
    };
    picks.push(pick);
    if let Some(&first) = sub_scc.first()
      && let Some(&hub_idx) = owner_hub.get(first)
      && let Some(hub) = hub_sccs.get_mut(hub_idx)
    {
      hub.broke = true;
    }
  }
}

/// Resolves any replaced-directory SCC left unbroken after same-directory and non-directory
/// sub-SCC passes by cutting the better-scored hub boundary ([`collect_hub_boundary_breaks`]),
/// else falling back to a single [`choose_cycle_break`] (`A-947` Round-29 `R28-M5`, Round-30
/// `R29-M1`).
fn collect_hub_fallback_breaks(
  green: &Green,
  steps: &[ReplayStep],
  sccs: &[Vec<usize>],
  hub_sccs: &[HubScc<'_>],
  wave: &CycleBreakWave<'_>,
  picks: &mut Vec<CycleBreak>,
) {
  for hub in hub_sccs {
    if hub.broke {
      continue;
    }
    let Some(scc) = sccs.get(hub.scc_id) else {
      continue;
    };
    let batch = collect_hub_boundary_breaks(green, steps, scc, &hub.replaced_dirs, wave);
    if !batch.is_empty() {
      picks.extend(batch);
    } else {
      picks.extend(choose_cycle_break(green, steps, scc, wave));
    }
  }
}

/// Collects all [`CycleBreak`] picks for one wave in O(V + E):
/// 1. Plain (non-replaced-dir) SCCs pick one [`choose_cycle_break`] each;
/// 2. Replaced-directory SCCs batch all same-replaced-directory renames (`shares_replaced_dir`);
/// 3. One wave-wide Tarjan pass over remaining non-directory vertices inside replaced-directory
///    SCCs breaks every disjoint cross-boundary swap sub-cycle in the same wave;
/// 4. Any remaining unbroken replaced-directory SCC cuts its hub boundary in one batch
///    (`collect_hub_boundary_breaks`) or falls back to a single [`choose_cycle_break`] (`A-947`
///    Round-28 `R27-M6`, Round-29 `R28-M5`, Round-30 `R29-M1`).
fn collect_wave_cycle_breaks(
  green: &Green,
  steps: &[ReplayStep],
  found: &RenameSccs,
  wave: &CycleBreakWave<'_>,
) -> Vec<CycleBreak> {
  let mut picks = Vec::new();
  let mut hub_sccs: Vec<HubScc<'_>> = Vec::new();
  let mut hub_non_dir: Vec<usize> = Vec::new();
  let mut owner_hub: Vec<usize> = Vec::new();
  for (scc_id, scc) in found.sccs.iter().enumerate() {
    let replaced_dirs = replaced_dirs_in_scc(steps, scc);
    if replaced_dirs.is_empty() {
      picks.extend(choose_cycle_break(green, steps, scc, wave));
      continue;
    }
    if owner_hub.is_empty() {
      owner_hub.resize(steps.len(), usize::MAX);
    }
    let hub_idx = hub_sccs.len();
    let broke = collect_hub_same_dir_breaks(
      green,
      steps,
      (scc, hub_idx),
      &replaced_dirs,
      wave,
      (&mut picks, &mut hub_non_dir, &mut owner_hub),
    );
    hub_sccs.push(HubScc {
      scc_id,
      replaced_dirs,
      broke,
    });
  }
  if !hub_non_dir.is_empty() {
    collect_hub_sub_scc_breaks(
      green,
      steps,
      (&hub_non_dir, &owner_hub, &found.edges),
      wave,
      (&mut hub_sccs, &mut picks),
    );
  }
  collect_hub_fallback_breaks(green, steps, &found.sccs, &hub_sccs, wave, &mut picks);
  picks
}

/// Lazily initialized wave indexes shared across all waves in [`break_rename_cycles`] (`A-947`
/// Round-28 `N1`).
struct CycleBreakCache {
  vacated: BTreeSet<String>,
  occupied: BTreeSet<String>,
  base_links: BTreeMap<String, (usize, String)>,
}

/// Breaks any structural cycle involving paired regular-file renames — both direct rename swap
/// cycles (`Rename(a->b) + Rename(b->a)`) and directory-ancestry cycles routed through `Rmdir`/
/// `Mkdir` (same-directory hubs, cross-boundary swap pairs, asymmetric cross-boundary/outside-
/// routed cycles, cross-directory stars, nested hubs, and K-dir chains) — in O(waves × (V + E)
/// log V) with lazily indexed `(vacated, occupied, base_links)` across waves (2 graph builds for N
/// disjoint swap pairs, N same-replaced-dir renames, N cross-boundary swaps, or N hub-boundary
/// cycles instead of N + 1, `A-947` Round 21 `R20-P3`, Round 22 `R21-P2`, Round 25 `R24-P1`,
/// Round 27 `R26-M2`, Round 28 `R27-M6`/`N1`, Round 29 `R28-M5`, Round 30 `R29-M1`).
fn break_rename_cycles(
  green: &Green,
  steps: &mut Vec<ReplayStep>,
  handed: &BTreeSet<String>,
  roots: &[&str],
) {
  if !steps.iter().any(|step| step.rename_pair().is_some()) {
    return;
  }
  let rmdirs: BTreeSet<String> = steps
    .iter()
    .filter_map(|step| match &step.action {
      ReplayAction::Effect(Effect::RemoveDir(dir)) => Some(dir.clone()),
      _ => None,
    })
    .collect();
  let mut broken_removals: Vec<(String, Effect)> = Vec::new();
  let mut created_dsts: BTreeSet<String> = BTreeSet::new();
  let mut wave_cache: Option<CycleBreakCache> = None;
  let limit = steps.len().saturating_add(1);
  for _ in 0..limit {
    let found = find_structural_rename_sccs(steps, handed, roots);
    if found.sccs.is_empty() {
      break;
    }
    let cache = wave_cache.get_or_insert_with(|| {
      let (vacated, occupied) = collect_step_paths(steps, handed, roots);
      let base_links = index_base_links_by_home(steps);
      CycleBreakCache {
        vacated,
        occupied,
        base_links,
      }
    });
    let wave = CycleBreakWave {
      vacated: &cache.vacated,
      occupied: &cache.occupied,
      base_links: &cache.base_links,
    };
    let picks = collect_wave_cycle_breaks(green, steps, &found, &wave);
    if picks.is_empty() {
      break;
    }
    for chosen in picks {
      let applied = apply_cycle_break(steps, chosen);
      if let Some(detached) = applied.detached {
        broken_removals.push(detached);
      }
      if let Some(dst) = applied.created_dst {
        created_dsts.insert(dst);
      }
    }
  }
  detach_broken_removals(steps, &rmdirs, broken_removals);
  preserve_cycle_created_metadata(green, steps, &created_dsts);
}

/// Appends detached `RemoveContent(from)` steps for cycle-broken renames whose `from` is under an
/// `Rmdir` or not overwritten in place by a surviving unbroken rename.
fn detach_broken_removals(
  steps: &mut Vec<ReplayStep>,
  rmdirs: &BTreeSet<String>,
  broken_removals: Vec<(String, Effect)>,
) {
  if broken_removals.is_empty() {
    return;
  }
  let unbroken_dsts: BTreeSet<String> = steps
    .iter()
    .filter_map(|step| Some(step.rename_pair()?.1.to_owned()))
    .collect();
  let mut existing_removes: BTreeSet<String> = steps
    .iter()
    .filter_map(|step| match &step.action {
      ReplayAction::Effect(Effect::RemoveContent(path)) => Some(path.clone()),
      _ => None,
    })
    .collect();
  for (from, removal) in broken_removals {
    let under_rmdir = strict_ancestors(&from).any(|anc| rmdirs.contains(anc));
    if (under_rmdir || !unbroken_dsts.contains(&from)) && existing_removes.insert(from) {
      steps.push(ReplayStep {
        action: ReplayAction::Effect(removal),
        paired_removal: None,
        depends_on: None,
        keep_alive: None,
      });
    }
  }
}

/// Resolved strategy for one canonical HEAD inode group of pending `Base` hardlinks (`A-947`
/// Round 24 `R23-P1`–`R23-P3`).
enum PendingGroupChoice {
  /// Leader acquires the inode via HEAD `alias` with `keep_alive`; followers chain onto leader.
  ViaAlias { leader_idx: usize, alias: String },
  /// No acyclic HEAD alias exists: materialize leader directly and chain followers onto leader.
  Materialize { leader_idx: usize },
}

/// All HEAD path names referring to `home`'s inode (`home` itself plus its HEAD hardlinks).
fn head_aliases(green: &Green, home: &str) -> Vec<String> {
  let mut aliases = vec![home.to_owned()];
  if let Some(links) = green.links_to.get(home) {
    aliases.extend(links.iter().cloned());
  }
  aliases
}

/// Every step index that removes, overwrites, or unhomes HEAD path `alias`.
fn alias_outgoing_targets<'a>(
  alias: &str,
  index: &'a ReplayIndex<'a>,
) -> impl Iterator<Item = usize> + 'a {
  index
    .vacates
    .get(alias)
    .into_iter()
    .flatten()
    .chain(index.occupies.get(alias).into_iter().flatten())
    .chain(index.unhomes.get(alias).into_iter().flatten())
    .copied()
}

/// Collects every ancestor of `start` (including `start`) along `rev` reverse adjacency lists.
fn ancestors_of(start: usize, rev: &[Vec<usize>]) -> BTreeSet<usize> {
  let mut seen = BTreeSet::new();
  let mut stack = vec![start];
  while let Some(node) = stack.pop() {
    if seen.insert(node) {
      stack.extend(rev.get(node).into_iter().flatten().copied());
    }
  }
  seen
}

/// Pushes reverse edges `from -> to` (`to != from`) onto `rev` and returns the touched targets for
/// exact rollback via [`pop_tentative_rev`].
fn push_tentative_rev(
  rev: &mut [Vec<usize>],
  from: usize,
  targets: impl Iterator<Item = usize>,
) -> Vec<usize> {
  let mut pushed = Vec::new();
  for to in targets {
    if to != from
      && let Some(preds) = rev.get_mut(to)
    {
      preds.push(from);
      pushed.push(to);
    }
  }
  pushed
}

/// Reverts reverse edges pushed by [`push_tentative_rev`] in exact LIFO order.
fn pop_tentative_rev(rev: &mut [Vec<usize>], pushed: &[usize]) {
  for &to in pushed.iter().rev() {
    if let Some(preds) = rev.get_mut(to) {
      preds.pop();
    }
  }
}

/// All acyclic `(leader_idx, alias)` options for one `leader_idx` in `members`.
fn leader_unblocked_options(
  aliases: &[String],
  leader_idx: usize,
  leader_path: &str,
  members: &[usize],
  rev: &[Vec<usize>],
  index: &ReplayIndex<'_>,
) -> Vec<(usize, String)> {
  let anc = ancestors_of(leader_idx, rev);
  if members
    .iter()
    .any(|&other| other != leader_idx && anc.contains(&other))
  {
    return Vec::new();
  }
  aliases
    .iter()
    .filter(|alias| {
      alias.as_str() != leader_path
        && alias_outgoing_targets(alias, index)
          .all(|target| target == leader_idx || !anc.contains(&target))
    })
    .map(|alias| (leader_idx, alias.clone()))
    .collect()
}

/// All currently-unblocked `(leader_idx, alias)` options for pending group `(home, members)`.
fn group_unblocked_options(
  green: &Green,
  steps: &[ReplayStep],
  home: &str,
  members: &[usize],
  rev: &[Vec<usize>],
  index: &ReplayIndex<'_>,
) -> Vec<(usize, String)> {
  let aliases = head_aliases(green, home);
  let mut options = Vec::new();
  for &leader_idx in members {
    let leader_path = steps
      .get(leader_idx)
      .map(ReplayStep::path)
      .unwrap_or_default();
    options.extend(leader_unblocked_options(
      &aliases,
      leader_idx,
      leader_path,
      members,
      rev,
      index,
    ));
  }
  options
}

/// Builds reverse adjacency lists over `steps` omitting tentative `-> unhomes` edges for `skip`.
fn structural_rev_edges(
  steps: &[ReplayStep],
  index: &ReplayIndex<'_>,
  (handed, roots): (&BTreeSet<String>, &[&str]),
  skip: &BTreeSet<usize>,
) -> Vec<Vec<usize>> {
  let mut graph = ReplayGraph::new(steps.len());
  for (idx, step) in steps.iter().enumerate() {
    add_step_edges_inner(
      idx,
      step,
      index,
      (handed, roots),
      !skip.contains(&idx),
      &mut graph,
    );
  }
  let mut rev = vec![Vec::new(); steps.len()];
  for (from, outs) in graph.edges.iter().enumerate() {
    for &to in outs {
      if let Some(preds) = rev.get_mut(to) {
        preds.push(from);
      }
    }
  }
  rev
}

/// One-step lookahead score `(starves_other_group, options_blocked, alias_is_occupied)`.
type AliasScore = (bool, usize, bool);

/// Remaining unsolved group summary with its baseline unblocked option count.
struct OtherGroup {
  home: String,
  members: Vec<usize>,
  baseline: usize,
}

/// Most-constrained pending group selected for Stage-3 resolution along with its unblocked
/// options and the remaining unsolved groups' baseline counts.
struct PendingGroupEval {
  home: String,
  members: Vec<usize>,
  options: Vec<(usize, String)>,
  others: Vec<OtherGroup>,
}

/// One-step lookahead score `(starves_other_group, options_blocked, alias_is_occupied)` for
/// committing `(leader_idx, alias)` on `members`; smaller tuples are strictly preferred (`A-947`
/// Round 24 `R23-P3`).
fn score_alias_option(
  green: &Green,
  steps: &[ReplayStep],
  (leader_idx, alias, members): (usize, &str, &[usize]),
  others: &[OtherGroup],
  (rev, index, occupied): (&mut [Vec<usize>], &ReplayIndex<'_>, &BTreeSet<String>),
) -> AliasScore {
  let targets = alias_outgoing_targets(alias, index).chain(members.iter().copied());
  let pushed = push_tentative_rev(rev, leader_idx, targets);
  let mut starves = false;
  let mut blocked = 0usize;
  for other in others {
    let after =
      group_unblocked_options(green, steps, &other.home, &other.members, rev, index).len();
    if after == 0 {
      starves = true;
    }
    blocked = blocked.saturating_add(other.baseline.saturating_sub(after));
  }
  pop_tentative_rev(rev, &pushed);
  (starves, blocked, occupied.contains(alias))
}

/// Picks the best unblocked `(leader_idx, alias)` option via 1-step lookahead over `others`.
fn pick_best_alias_option(
  green: &Green,
  steps: &[ReplayStep],
  options: Vec<(usize, String)>,
  members: &[usize],
  others: &[OtherGroup],
  (rev, index, occupied): (&mut [Vec<usize>], &ReplayIndex<'_>, &BTreeSet<String>),
) -> Option<(usize, String)> {
  let mut best_score: Option<AliasScore> = None;
  let mut best_choice: Option<(usize, String)> = None;
  for (leader_idx, alias) in options {
    let score = score_alias_option(
      green,
      steps,
      (leader_idx, alias.as_str(), members),
      others,
      (rev, index, occupied),
    );
    if best_score.is_none_or(|prev| score < prev) {
      best_score = Some(score);
      best_choice = Some((leader_idx, alias));
    }
  }
  best_choice
}

/// Picks a minimal-ancestor leader in `members` for materialization so chaining `members \ {leader}`
/// onto `leader` never introduces a cycle, preferring a member absent from HEAD altogether (none of
/// `content`, `hardlinks`, `symlinks`, `specials`, `dirs`), then a non-HEAD-hardlink member (`A-947`
/// Round 25 `R24-P2`).
fn pick_materialized_leader(
  green: &Green,
  steps: &[ReplayStep],
  members: &[usize],
  rev: &[Vec<usize>],
) -> Option<usize> {
  let minimal: Vec<usize> = members
    .iter()
    .copied()
    .filter(|&leader_idx| {
      let anc = ancestors_of(leader_idx, rev);
      !members
        .iter()
        .any(|&other| other != leader_idx && anc.contains(&other))
    })
    .collect();
  minimal
    .iter()
    .copied()
    .find(|&idx| {
      steps
        .get(idx)
        .is_some_and(|step| !path_exists_at_head(green, step.path()))
    })
    .or_else(|| {
      minimal.iter().copied().find(|&idx| {
        steps
          .get(idx)
          .is_some_and(|step| !green.hardlinks.contains_key(step.path()))
      })
    })
    .or_else(|| minimal.first().copied())
    .or_else(|| members.first().copied())
}

/// Converts a `Base` hardlink step into [`ReplayAction::Materialized`] carrying `home`'s exact
/// HEAD bytes/special payload, mode, and xattrs, dropping all outgoing alias dependencies. Returns
/// `false` without mutating `step` if `home` holds neither a HEAD special nor readable HEAD bytes
/// (never fabricating 0-byte files on a missing home, `A-947` Round 25 `R24-P1`).
fn materialize_step(green: &Green, step: &mut ReplayStep, home: &str) -> bool {
  let path = step.path().to_owned();
  let node = if let Some(spec) = green.specials.get(home) {
    MaterializedNode::Special(*spec)
  } else if let Some(bytes) = green.head_bytes(home) {
    MaterializedNode::File(bytes.to_vec())
  } else {
    return false;
  };
  let mode = green.modes.get(home).copied();
  let xattrs = green
    .xattrs
    .of(home)
    .map(|(name, value)| (name, value.clone()))
    .collect();
  step.action = ReplayAction::Materialized(MaterializedEntry {
    path,
    node,
    mode,
    xattrs,
  });
  step.depends_on = None;
  step.keep_alive = None;
  true
}

/// Chains all follower steps in `members \ {leader_idx}` directly onto `leader_idx`'s path.
fn chain_group_followers(steps: &mut [ReplayStep], leader_idx: usize, members: &[usize]) {
  let Some(leader_path) = steps.get(leader_idx).map(|step| step.path().to_owned()) else {
    return;
  };
  for &other in members {
    if other == leader_idx {
      continue;
    }
    if let Some(step) = steps.get_mut(other)
      && let ReplayAction::Effect(Effect::Hardlink(_, home, false)) = &mut step.action
    {
      *home = leader_path.clone();
      step.depends_on = Some(leader_idx);
      step.keep_alive = None;
    }
  }
}

/// Applies one resolved [`PendingGroupChoice`] onto `steps`.
fn apply_pending_choice(
  green: &Green,
  steps: &mut [ReplayStep],
  home: &str,
  members: &[usize],
  choice: PendingGroupChoice,
) {
  match choice {
    PendingGroupChoice::ViaAlias { leader_idx, alias } => {
      if let Some(step) = steps.get_mut(leader_idx)
        && let ReplayAction::Effect(Effect::Hardlink(_, target, false)) = &mut step.action
      {
        *target = alias.clone();
        step.depends_on = None;
        step.keep_alive = Some(alias);
      }
      chain_group_followers(steps, leader_idx, members);
    }
    PendingGroupChoice::Materialize { leader_idx } => {
      if let Some(step) = steps.get_mut(leader_idx) {
        materialize_step(green, step, home);
      }
      chain_group_followers(steps, leader_idx, members);
    }
  }
}

/// Evaluates unblocked option lists for every unsolved group and removes the most-constrained
/// (fewest options, immediately surfacing any 0-option group for materialization).
fn pop_most_constrained_group(
  green: &Green,
  steps: &[ReplayStep],
  unsolved: &mut Vec<(String, Vec<usize>)>,
  rev: &[Vec<usize>],
  index: &ReplayIndex<'_>,
) -> Option<PendingGroupEval> {
  let mut evaluated: Vec<Vec<(usize, String)>> = unsolved
    .iter()
    .map(|(home, members)| group_unblocked_options(green, steps, home, members, rev, index))
    .collect();
  let best_pos = evaluated
    .iter()
    .enumerate()
    .min_by_key(|(_, opts)| opts.len())
    .map(|(pos, _)| pos)?;
  let (home, members) = unsolved.remove(best_pos);
  let options = evaluated.remove(best_pos);
  let others = unsolved
    .iter()
    .zip(evaluated.iter())
    .map(|((other_home, other_members), other_opts)| OtherGroup {
      home: other_home.clone(),
      members: other_members.clone(),
      baseline: other_opts.len(),
    })
    .collect();
  Some(PendingGroupEval {
    home,
    members,
    options,
    others,
  })
}

/// Resolves every pending canonical-HEAD-inode group jointly via MRV + 1-step lookahead,
/// materializing a leader whenever no acyclic HEAD alias exists (`A-947` Round 24
/// `R23-P1`–`R23-P3`).
fn resolve_pending_groups(
  green: &Green,
  steps: &mut [ReplayStep],
  pending_by_home: BTreeMap<String, Vec<usize>>,
  (handed, roots, occupied): (&BTreeSet<String>, &[&str], &BTreeSet<String>),
) {
  if pending_by_home.is_empty() {
    return;
  }
  let skip: BTreeSet<usize> = pending_by_home.values().flatten().copied().collect();
  let index = ReplayIndex::build(steps, handed, roots);
  let mut rev = structural_rev_edges(steps, &index, (handed, roots), &skip);
  let mut unsolved: Vec<(String, Vec<usize>)> = pending_by_home.into_iter().collect();
  let mut resolved = Vec::with_capacity(unsolved.len());
  while let Some(PendingGroupEval {
    home,
    members,
    options,
    others,
  }) = pop_most_constrained_group(green, steps, &mut unsolved, &rev, &index)
  {
    let choice = if let Some((leader_idx, alias)) = pick_best_alias_option(
      green,
      steps,
      options,
      &members,
      &others,
      (&mut rev, &index, occupied),
    ) {
      let targets = alias_outgoing_targets(&alias, &index).chain(members.iter().copied());
      let _pushed = push_tentative_rev(&mut rev, leader_idx, targets);
      PendingGroupChoice::ViaAlias { leader_idx, alias }
    } else if let Some(leader_idx) = pick_materialized_leader(green, steps, &members, &rev) {
      let _pushed = push_tentative_rev(&mut rev, leader_idx, members.iter().copied());
      PendingGroupChoice::Materialize { leader_idx }
    } else {
      continue;
    };
    resolved.push((home, members, choice));
  }
  drop(index);
  for (home, members, choice) in resolved {
    apply_pending_choice(green, steps, &home, &members, choice);
  }
}

/// Unified cycle-free `Base` [`Effect::Hardlink`] resolver (`A-947` Round 22 `R21-P1`/`R21-P5`,
/// Round 23 `R22-P1`/`R22-S1`, Round 24 `R23-P1`–`R23-P3`):
/// 1. Edge-free exact retargets onto unbroken paired renames (`rename -> link`) and untouched HEAD
///    hardlinks (neither vacated nor occupied).
/// 2. Per-canonical-HEAD-inode grouping of every remaining unhomed or self-linked `Base` hardlink
///    (never eagerly pre-picking self-link aliases before graph construction), electing one leader
///    per group via MRV + 1-step lookahead (or materializing the leader when no acyclic alias
///    exists) and chaining all same-inode followers onto the leader.
///
/// Returns a map from pending step index to canonical HEAD home for Stage-4 safety verification.
fn retarget_base_hardlinks(
  green: &Green,
  steps: &mut [ReplayStep],
  handed: &BTreeSet<String>,
  roots: &[&str],
) -> BTreeMap<usize, String> {
  let unbroken_renames: BTreeMap<String, (usize, String)> = steps
    .iter()
    .enumerate()
    .filter_map(|(idx, step)| {
      let (from, dst) = step.rename_pair()?;
      Some((from.to_owned(), (idx, dst.to_owned())))
    })
    .collect();
  let (vacated, occupied) = collect_step_paths(steps, handed, roots);
  let unhomed: BTreeSet<String> = steps
    .iter()
    .flat_map(|step| step.unhomes(handed, roots))
    .flatten()
    .map(str::to_owned)
    .collect();
  let mut pending_by_home: BTreeMap<String, Vec<usize>> = BTreeMap::new();
  let mut canonical_homes: BTreeMap<usize, String> = BTreeMap::new();
  for (idx, step) in steps.iter_mut().enumerate() {
    let ReplayAction::Effect(Effect::Hardlink(path, home, false)) = &mut step.action else {
      continue;
    };
    canonical_homes.insert(idx, green.file_named(home).to_owned());
    if let Some((rename_idx, new_home)) = unbroken_renames.get(home.as_str()) {
      *home = new_home.clone();
      step.depends_on = Some(*rename_idx);
      step.keep_alive = None;
    } else if unhomed.contains(home.as_str()) || path == home {
      if let Some(alias) = untouched_head_link(green, home, &vacated, &occupied) {
        *home = alias;
        step.depends_on = None;
        step.keep_alive = None;
      } else {
        pending_by_home.entry(home.clone()).or_default().push(idx);
      }
    }
  }
  resolve_pending_groups(green, steps, pending_by_home, (handed, roots, &occupied));
  canonical_homes
}

/// Path-indexed lookup tables for O(N * depth) POSIX dependency graph construction.
#[derive(Default)]
struct ReplayIndex<'a> {
  vacates: BTreeMap<&'a str, Vec<usize>>,
  occupies: BTreeMap<&'a str, Vec<usize>>,
  unhomes: BTreeMap<&'a str, Vec<usize>>,
  creates: BTreeMap<&'a str, Vec<usize>>,
  mkdirs: BTreeMap<&'a str, Vec<usize>>,
  rmdirs: BTreeMap<&'a str, Vec<usize>>,
  copies: BTreeMap<&'a str, Vec<usize>>,
}

impl<'a> ReplayIndex<'a> {
  /// Indexes every step's POSIX path roles once.
  fn build(steps: &'a [ReplayStep], handed: &BTreeSet<String>, roots: &[&str]) -> Self {
    let mut index = Self::default();
    for (idx, step) in steps.iter().enumerate() {
      if let Some(path) = step.vacates(handed) {
        index.vacates.entry(path).or_default().push(idx);
      }
      if let Some(path) = step.occupies(handed, roots) {
        index.occupies.entry(path).or_default().push(idx);
      }
      for home in step.unhomes(handed, roots).into_iter().flatten() {
        index.unhomes.entry(home).or_default().push(idx);
      }
      if let Some(path) = step.creates_node() {
        index.creates.entry(path).or_default().push(idx);
      }
      if let ReplayAction::Effect(primary) = &step.action {
        match primary {
          Effect::MakeDir(dir) => index.mkdirs.entry(dir.as_str()).or_default().push(idx),
          Effect::RemoveDir(dir) => index.rmdirs.entry(dir.as_str()).or_default().push(idx),
          Effect::CopyTree { dst, .. } => index.copies.entry(dst.as_str()).or_default().push(idx),
          _ => {}
        }
      }
    }
    index
  }
}

/// Residual state when [`ReplayGraph::order_checked_with_edges`] detects a directed cycle.
struct OrderCycle {
  partial: Vec<usize>,
  unemitted: Vec<usize>,
  edges: Vec<Vec<usize>>,
}

/// Directed adjacency list + in-degree counts for Kahn's deterministic topological sort.
struct ReplayGraph {
  edges: Vec<Vec<usize>>,
  in_degree: Vec<usize>,
}

impl ReplayGraph {
  /// Empty graph of `len` steps.
  fn new(len: usize) -> Self {
    Self {
      edges: vec![Vec::new(); len],
      in_degree: vec![0; len],
    }
  }

  /// Adds directed edge `from -> to` when `from != to`.
  fn add(&mut self, from: usize, to: usize) {
    if from == to {
      return;
    }
    if let (Some(out), Some(deg)) = (self.edges.get_mut(from), self.in_degree.get_mut(to)) {
      out.push(to);
      *deg = deg.saturating_add(1);
    }
  }

  /// Adds edges `u -> to` for every `u` in `sources`.
  fn add_all_to(&mut self, sources: Option<&Vec<usize>>, to: usize) {
    for &from in sources.into_iter().flatten() {
      self.add(from, to);
    }
  }

  /// Adds edges `from -> v` for every `v` in `targets`.
  fn add_from_to_all(&mut self, from: usize, targets: Option<&Vec<usize>>) {
    for &to in targets.into_iter().flatten() {
      self.add(from, to);
    }
  }

  /// Decrements in-degrees of `node`'s outgoing neighbors and enqueues newly ready steps.
  fn release_outgoing(&mut self, node: usize, emitted: &[bool], ready: &mut BTreeSet<usize>) {
    for &next in self.edges.get(node).into_iter().flatten() {
      if let Some(deg) = self.in_degree.get_mut(next) {
        *deg = deg.saturating_sub(1);
        if *deg == 0 && !emitted.get(next).copied().unwrap_or(true) {
          ready.insert(next);
        }
      }
    }
  }

  /// Deterministic topological order breaking ties by smallest original index. Returns
  /// `Err(OrderCycle)` whenever any graph cycle remains (`A-947` Round 24, Round 25 `R24-P1`).
  fn order_checked_with_edges(mut self) -> Result<Vec<usize>, OrderCycle> {
    let len = self.in_degree.len();
    let mut ready: BTreeSet<usize> = self
      .in_degree
      .iter()
      .enumerate()
      .filter_map(|(idx, &deg)| (deg == 0).then_some(idx))
      .collect();
    let mut emitted = vec![false; len];
    let mut order = Vec::with_capacity(len);
    while let Some(node) = ready.pop_first() {
      if emitted.get(node).copied().unwrap_or(true) {
        continue;
      }
      if let Some(slot) = emitted.get_mut(node) {
        *slot = true;
      }
      order.push(node);
      self.release_outgoing(node, &emitted, &mut ready);
    }
    if order.len() == len {
      Ok(order)
    } else {
      let unemitted = emitted
        .into_iter()
        .enumerate()
        .filter_map(|(idx, done)| (!done).then_some(idx))
        .collect();
      Err(OrderCycle {
        partial: order,
        unemitted,
        edges: self.edges,
      })
    }
  }

  /// Deterministic topological order breaking ties by smallest original index. Returns
  /// `Err((partial_order, unemitted))` whenever any graph cycle remains (`A-947` Round 24).
  fn order_checked(self) -> Result<Vec<usize>, (Vec<usize>, Vec<usize>)> {
    self
      .order_checked_with_edges()
      .map_err(|cycle| (cycle.partial, cycle.unemitted))
  }
}

/// Adds `CopyTree -> copied-tree op` edges for step `idx`.
fn add_copy_edges(
  idx: usize,
  path: &str,
  copies: &BTreeMap<&str, Vec<usize>>,
  graph: &mut ReplayGraph,
) {
  if copies.is_empty() {
    return;
  }
  for anc in copy::ancestors(path) {
    for &copy_idx in copies.get(anc).into_iter().flatten() {
      if copy_idx < idx {
        graph.add(copy_idx, idx);
      }
    }
  }
}

/// Adds hardlink, handed-write, explicit prerequisite/keep-alive, and metadata ordering edges for
/// step `idx`.
fn add_link_and_meta_edges(
  idx: usize,
  step: &ReplayStep,
  index: &ReplayIndex<'_>,
  handed: &BTreeSet<String>,
  include_unhomed_link: bool,
  graph: &mut ReplayGraph,
) {
  if let Some(dep) = step.depends_on {
    graph.add(dep, idx);
  }
  if let Some(keep) = step.keep_alive.as_deref() {
    graph.add_from_to_all(idx, index.vacates.get(keep));
    graph.add_from_to_all(idx, index.occupies.get(keep));
    graph.add_from_to_all(idx, index.unhomes.get(keep));
  }
  if let Some(home) = step.handed_home(handed) {
    graph.add_from_to_all(idx, index.unhomes.get(home));
  }
  if let ReplayAction::Effect(Effect::Hardlink(_, home, made)) = &step.action {
    if *made {
      graph.add_all_to(index.creates.get(home.as_str()), idx);
    } else if include_unhomed_link && step.depends_on.is_none() && step.keep_alive.is_none() {
      graph.add_from_to_all(idx, index.unhomes.get(home.as_str()));
    }
  }
  if let Some(path) = step.metadata_path(handed) {
    graph.add_all_to(index.occupies.get(path), idx);
  }
}

/// Whether `copies` contains an `Effect::CopyTree` targeting `path` at a step index `< idx`.
fn has_earlier_copy(copies: &BTreeMap<&str, Vec<usize>>, path: &str, idx: usize) -> bool {
  copies
    .get(path)
    .is_some_and(|indices| indices.iter().any(|&copy_idx| copy_idx < idx))
}

/// Adds `vacate_idx -> RemoveDir(anc)` edges for every strict ancestor `anc` of `path`, skipping
/// recreated ancestors (`MakeDir(anc)` present) whenever `path` lies inside an earlier `CopyTree`
/// strictly beneath `anc` (`copy_root != anc`), which already depends on `MakeDir(anc)` and runs
/// after `RemoveDir(anc)` (`A-947` Round-35 `R34-M2`).
fn add_vacate_rmdir_edges(
  idx: usize,
  path: &str,
  index: &ReplayIndex<'_>,
  graph: &mut ReplayGraph,
) {
  let mut seen_copy_below = has_earlier_copy(&index.copies, path, idx);
  for anc in strict_ancestors(path) {
    if !(seen_copy_below && index.mkdirs.contains_key(anc)) {
      graph.add_from_to_all(idx, index.rmdirs.get(anc));
    }
    if has_earlier_copy(&index.copies, anc, idx) {
      seen_copy_below = true;
    }
  }
}

/// Adds all POSIX ordering edges incident to step `idx`, optionally omitting undecided `Base`
/// hardlink `-> unhomes` edges while [`resolve_pending_groups`] checks structural ancestors.
fn add_step_edges_inner(
  idx: usize,
  step: &ReplayStep,
  index: &ReplayIndex<'_>,
  (handed, roots): (&BTreeSet<String>, &[&str]),
  include_unhomed_link: bool,
  graph: &mut ReplayGraph,
) {
  if let Some(path) = step.occupies(handed, roots) {
    // `Effect::CopyTree` runs in `PHASES[1]` before every vacate phase (`PHASES[5..9]`): a
    // replacing copy overwrites `dst` directly and any vacate at `dst` is a post-copy removal
    // already ordered after `CopyTree` by `add_copy_edges` (`A-947` Round-34 `R33-M2`, Round-35
    // `R34-M2`/`S2`).
    if !matches!(step.action, ReplayAction::Effect(Effect::CopyTree { .. })) {
      graph.add_all_to(index.vacates.get(path), idx);
    }
    for anc in strict_ancestors(path) {
      graph.add_all_to(index.mkdirs.get(anc), idx);
    }
  }
  if let Some(path) = step.vacates(handed) {
    add_vacate_rmdir_edges(idx, path, index, graph);
  }
  add_link_and_meta_edges(idx, step, index, handed, include_unhomed_link, graph);
  add_copy_edges(idx, step.path(), &index.copies, graph);
}

/// Adds all POSIX ordering edges incident to step `idx`.
fn add_step_edges(
  idx: usize,
  step: &ReplayStep,
  index: &ReplayIndex<'_>,
  (handed, roots): (&BTreeSet<String>, &[&str]),
  graph: &mut ReplayGraph,
) {
  add_step_edges_inner(idx, step, index, (handed, roots), true, graph);
}

/// Picks one unemitted `Base` hardlink in `unemitted` to materialize as Stage-4 cycle breaker,
/// preferring a group leader with `keep_alive` so its chained followers keep shared inode identity.
fn pick_unemitted_base_link(steps: &[ReplayStep], unemitted: &[usize]) -> Option<usize> {
  let is_base_link = |idx: usize| {
    steps.get(idx).is_some_and(|step| {
      matches!(
        step.action,
        ReplayAction::Effect(Effect::Hardlink(_, _, false))
      )
    })
  };
  unemitted
    .iter()
    .copied()
    .find(|&idx| is_base_link(idx) && steps.get(idx).is_some_and(|step| step.keep_alive.is_some()))
    .or_else(|| unemitted.iter().copied().find(|&idx| is_base_link(idx)))
}

/// Builds the full POSIX dependency graph and verifies zero cycles remain; if a deeper multi-group
/// `Base`-hardlink cycle survives Stage 3, materializes one unemitted `Base` hardlink per pass
/// until `order_checked` succeeds (`A-947` Round 24 `R23-P1`–`R23-P3`).
fn resolve_acyclic_order(
  green: &Green,
  steps: &mut [ReplayStep],
  canonical_homes: &BTreeMap<usize, String>,
  (handed, roots): (&BTreeSet<String>, &[&str]),
) -> Vec<usize> {
  let limit = steps.len().saturating_add(1);
  for _ in 0..limit {
    let index = ReplayIndex::build(steps, handed, roots);
    let mut graph = ReplayGraph::new(steps.len());
    for (idx, step) in steps.iter().enumerate() {
      add_step_edges(idx, step, &index, (handed, roots), &mut graph);
    }
    drop(index);
    match graph.order_checked() {
      Ok(order) => return order,
      Err((mut partial, unemitted)) => {
        if let Some(break_idx) = pick_unemitted_base_link(steps, &unemitted)
          && let Some(home) = canonical_homes.get(&break_idx).map(String::as_str)
          && let Some(step) = steps.get_mut(break_idx)
          && materialize_step(green, step, home)
        {
          continue;
        }
        #[cfg(test)]
        REPLAY_CYCLE_FALLBACKS.with(|count| count.set(count.get().saturating_add(1)));
        partial.extend(unemitted);
        return partial;
      }
    }
  }
  (0..steps.len()).collect()
}

/// Follows `depends_on` hops from `start` to find a materialized regular-file leader step, if any
/// (`A-947` Round-27 `R26-M1`).
fn materialized_file_root_idx(steps: &[ReplayStep], start: usize) -> Option<usize> {
  let mut cur = start;
  for _ in 0..steps.len() {
    let step = steps.get(cur)?;
    if matches!(
      step.action,
      ReplayAction::Materialized(MaterializedEntry {
        node: MaterializedNode::File(_),
        ..
      })
    ) {
      return Some(cur);
    }
    cur = step.depends_on?;
  }
  None
}

/// Redirects `Mode`/`SetXattr`/`RemoveXattr` steps targeting materialized `LinkFromSurvivor`
/// paths onto their materialized regular-file leader, returning the redirected step indices
/// (`A-947` Round-28 `R27-M1`, Round-33 `R32-M2`).
fn redirect_materialized_survivor_meta(
  steps: &mut [ReplayStep],
  meta_redirect: &BTreeMap<String, String>,
) -> BTreeSet<usize> {
  let mut redirected = BTreeSet::new();
  if meta_redirect.is_empty() {
    return redirected;
  }
  for (idx, step) in steps.iter_mut().enumerate() {
    if let ReplayAction::Effect(
      Effect::Mode(path, _) | Effect::SetXattr(path, ..) | Effect::RemoveXattr(path, _),
    ) = &mut step.action
      && let Some(mat_path) = meta_redirect.get(path.as_str())
    {
      *path = mat_path.clone();
      redirected.insert(idx);
    }
  }
  redirected
}

/// Reseeds a materialized regular-file leader's baseline `mode` and `xattrs` from the standing
/// HEAD regular-file metadata of its `LinkFromSurvivor` rename destination `dst` (matching
/// `Green::submit`'s `A-618` path-keyed rename destination semantics, or empty metadata when `dst`
/// is fresh / cross-kind replaced; `A-947` Round-33 `R32-M2`).
fn seed_materialized_rename_meta(
  green: &Green,
  steps: &mut [ReplayStep],
  rename_baselines: &[(usize, String)],
) {
  for (mat_idx, dst) in rename_baselines {
    let Some(ReplayStep {
      action:
        ReplayAction::Materialized(MaterializedEntry {
          node: MaterializedNode::File(_),
          mode,
          xattrs,
          ..
        }),
      ..
    }) = steps.get_mut(*mat_idx)
    else {
      continue;
    };
    if green.content.contains_key(dst.as_str()) {
      *mode = green.modes.get(dst.as_str()).copied();
      *xattrs = green
        .xattrs
        .of(dst.as_str())
        .map(|(name, value)| (name, value.clone()))
        .collect();
    } else {
      *mode = None;
      xattrs.clear();
    }
  }
}

/// Metadata mutation folded into a [`ReplayAction::Materialized`] regular file during
/// [`fold_materialized_file_meta`] (`A-947` Round-32 `R31-M1`).
enum MaterializedMetaOp {
  Mode(u32),
  SetXattr(String, Vec<u8>),
  RemoveXattr(String),
}

/// Updates an existing xattr entry in `xattrs` by `name`, or appends `(name, value)` when absent.
fn upsert_xattr(xattrs: &mut Vec<(String, Vec<u8>)>, name: &str, value: &[u8]) {
  if let Some((_, existing)) = xattrs.iter_mut().find(|(key, _)| key == name) {
    existing.clear();
    existing.extend_from_slice(value);
  } else {
    xattrs.push((name.to_owned(), value.to_vec()));
  }
}

/// Extracts `(materialized_step_idx, op)` when `step` is a non-handed `Mode`, `SetXattr`, or
/// `RemoveXattr` effect targeting a materialized regular file in `mat_files`.
fn materialized_meta_op(
  step: &ReplayStep,
  mat_files: &BTreeMap<String, usize>,
  handed: &BTreeSet<String>,
) -> Option<(usize, MaterializedMetaOp)> {
  let ReplayAction::Effect(effect) = &step.action else {
    return None;
  };
  let (path, op) = match effect {
    Effect::Mode(path, mode) => (path.as_str(), MaterializedMetaOp::Mode(*mode)),
    Effect::SetXattr(path, name, value) => (
      path.as_str(),
      MaterializedMetaOp::SetXattr(name.clone(), value.clone()),
    ),
    Effect::RemoveXattr(path, name) => {
      (path.as_str(), MaterializedMetaOp::RemoveXattr(name.clone()))
    }
    _ => return None,
  };
  if handed.contains(path) {
    return None;
  }
  mat_files.get(path).copied().map(|mat_idx| (mat_idx, op))
}

/// Applies one folded [`MaterializedMetaOp`] directly onto a [`ReplayAction::Materialized`] file.
fn apply_materialized_meta_op(step: Option<&mut ReplayStep>, op: MaterializedMetaOp) {
  let Some(ReplayStep {
    action: ReplayAction::Materialized(MaterializedEntry { mode, xattrs, .. }),
    ..
  }) = step
  else {
    return;
  };
  match op {
    MaterializedMetaOp::Mode(new_mode) => *mode = Some(new_mode),
    MaterializedMetaOp::SetXattr(name, value) => upsert_xattr(xattrs, &name, &value),
    MaterializedMetaOp::RemoveXattr(name) => xattrs.retain(|(existing, _)| existing != &name),
  }
}

/// Folds redirected `Mode`/`SetXattr`/`RemoveXattr` steps (originating on `LinkFromSurvivor`
/// aliases in `redirected`) targeting any [`ReplayAction::Materialized`] regular file in replay
/// `order` into that entry's own metadata, leaving direct non-redirected `RemoveXattr` effects
/// untouched so `NodeMoves::hand_over` xattrs survive and `unreplayable_remove_xattr_paths` omits
/// them (`A-947` Round-32 `R31-M1`, Round-33 `R32-M2`).
fn fold_materialized_file_meta(
  steps: &mut [ReplayStep],
  order: &[usize],
  handed: &BTreeSet<String>,
  redirected: &BTreeSet<usize>,
) -> BTreeSet<usize> {
  if redirected.is_empty() {
    return BTreeSet::new();
  }
  let mut mat_files: BTreeMap<String, usize> = BTreeMap::new();
  let mut folded: BTreeSet<usize> = BTreeSet::new();
  for &idx in order {
    let Some(step) = steps.get(idx) else {
      continue;
    };
    if let ReplayAction::Materialized(MaterializedEntry {
      path,
      node: MaterializedNode::File(_),
      ..
    }) = &step.action
    {
      mat_files.insert(path.clone(), idx);
      continue;
    }
    if !redirected.contains(&idx) || step.paired_removal.is_some() {
      continue;
    }
    let Some((mat_idx, op)) = materialized_meta_op(step, &mat_files, handed) else {
      continue;
    };
    apply_materialized_meta_op(steps.get_mut(mat_idx), op);
    folded.insert(idx);
  }
  folded
}

/// Folds post-rename edits and metadata ops from any [`ReplayAction::LinkFromSurvivor`] whose
/// target chain leads to a [`ReplayAction::Materialized`] regular file onto that materialized
/// leader: updates the materialized entry's final bytes, reseeds its baseline metadata from the
/// rename destination's standing HEAD regular-file metadata (`A-618`), clears redundant edits on
/// the link step, redirects `Mode`/`SetXattr`/`RemoveXattr` steps from the link path onto the
/// leader path, and folds redirected metadata ops into the materialized entry itself (`A-947`
/// Round-27 `R26-M1`, Round-28 `R27-M1`, Round-32 `R31-M1`, Round-33 `R32-M2`).
fn fold_materialized_survivor_edits(
  green: &Green,
  steps: &mut [ReplayStep],
  order: &[usize],
  handed: &BTreeSet<String>,
) -> BTreeSet<usize> {
  let mut updates: Vec<(usize, usize, Vec<u8>)> = Vec::new();
  let mut meta_redirect: BTreeMap<String, String> = BTreeMap::new();
  let mut rename_baselines: Vec<(usize, String)> = Vec::new();
  for (idx, step) in steps.iter().enumerate() {
    if let ReplayAction::LinkFromSurvivor {
      path, edits, bytes, ..
    } = &step.action
      && let Some(dep) = step.depends_on
      && let Some(mat_idx) = materialized_file_root_idx(steps, dep)
    {
      rename_baselines.push((mat_idx, path.clone()));
      if let Some(mat_path) = steps.get(mat_idx).map(ReplayStep::path) {
        meta_redirect.insert(path.clone(), mat_path.to_owned());
      }
      if !edits.is_empty() {
        updates.push((idx, mat_idx, bytes.clone()));
      }
    }
  }
  for (link_idx, mat_idx, final_bytes) in updates {
    if let Some(ReplayStep {
      action:
        ReplayAction::Materialized(MaterializedEntry {
          node: MaterializedNode::File(mat_bytes),
          ..
        }),
      ..
    }) = steps.get_mut(mat_idx)
    {
      *mat_bytes = final_bytes;
    }
    if let Some(ReplayStep {
      action: ReplayAction::LinkFromSurvivor { edits, .. },
      ..
    }) = steps.get_mut(link_idx)
    {
      edits.clear();
    }
  }
  seed_materialized_rename_meta(green, steps, &rename_baselines);
  let redirected = redirect_materialized_survivor_meta(steps, &meta_redirect);
  fold_materialized_file_meta(steps, order, handed, &redirected)
}

/// Copy prefixes recorded in replay order, indexed by destination root so finding the latest
/// earlier `Effect::CopyTree` covering `path` runs in O(depth(path) * log C) with O(C) space
/// instead of cloning or linearly scanning every copy per target (`A-947` Round-37 `R36-P2`).
#[derive(Default)]
struct CopyPrefixIndex<'a> {
  /// Latest `(from, version, seq)` seen at each `CopyTree` destination root.
  by_dst: BTreeMap<&'a str, (&'a str, u64, usize)>,
  next_seq: usize,
}

impl<'a> CopyPrefixIndex<'a> {
  /// Records one `Effect::CopyTree { dst, from, version, .. }` in replay order.
  fn push(&mut self, dst: &'a str, from: &'a str, version: u64) {
    let seq = self.next_seq;
    self.next_seq = self.next_seq.saturating_add(1);
    self.by_dst.insert(dst, (from, version, seq));
  }

  /// Translates `path` through the latest recorded `CopyTree` whose destination tree covers it.
  fn source_of(&self, path: &str) -> Option<(String, u64)> {
    if self.by_dst.is_empty() {
      return None;
    }
    let mut best = self.newer_at("", None);
    if !path.is_empty() {
      best = self.newer_at(path, best);
      for (slash, _) in path.match_indices('/') {
        if let Some(prefix) = path.get(..slash) {
          best = self.newer_at(prefix, best);
        }
      }
    }
    best.map(|(dst, from, version, _)| {
      let rel = copy::relative(path, dst).unwrap_or_default();
      (copy::joined(from, rel), version)
    })
  }

  /// Returns the entry at `dst` if it exists and was recorded later than `best`.
  fn newer_at(
    &self,
    dst: &str,
    best: Option<(&'a str, &'a str, u64, usize)>,
  ) -> Option<(&'a str, &'a str, u64, usize)> {
    let Some((&key, &(from, version, seq))) = self.by_dst.get_key_value(dst) else {
      return best;
    };
    match best {
      Some((_, _, _, best_seq)) if best_seq >= seq => best,
      _ => Some((key, from, version, seq)),
    }
  }
}

/// Whether `path` stood as a directory at `origin` (an earlier covering `CopyTree`), or at HEAD
/// when uncovered (`A-947` Round-35 `R34-M3`).
fn standing_dir_at_origin(green: &Green, path: &str, origin: Option<&(String, u64)>) -> bool {
  match origin {
    Some((src, version)) => green.dir_at(src, *version),
    None => green.dirs.contains_key(path),
  }
}

/// Standing `SpecialNode` at `path` from `origin` (an earlier covering `CopyTree`), or at HEAD
/// when uncovered (`A-947` Round-35 `R34-M5`).
fn standing_special_at_origin(
  green: &Green,
  path: &str,
  origin: Option<&(String, u64)>,
) -> Option<SpecialNode> {
  match origin {
    Some((src, version)) => green.special_at(src, *version),
    None => green.specials.get(path).copied(),
  }
}

/// Standing xattrs at `path` from `origin` (an earlier covering `CopyTree`), or at HEAD when
/// uncovered.
fn standing_xattrs_at_origin(
  green: &Green,
  path: &str,
  origin: Option<&(String, u64)>,
) -> Vec<(String, Vec<u8>)> {
  match origin {
    Some((src, version)) => green.xattrs_at(src, *version),
    None if green.xattrs.is_empty() => Vec::new(),
    None => green
      .xattrs
      .of(path)
      .map(|(name, value)| (name, value.clone()))
      .collect(),
  }
}

/// Mutable state threaded through [`unreplayable_remove_xattr_paths`].
struct MetaStandTrack<'a> {
  stands: BTreeMap<&'a str, bool>,
  copies: CopyPrefixIndex<'a>,
  removed_specials: BTreeSet<&'a str>,
}

/// Updates `stands[path]` when `path` is a tracked `RemoveXattr` candidate.
fn set_meta_stand(stands: &mut BTreeMap<&str, bool>, path: &str, live: bool) {
  if let Some(slot) = stands.get_mut(path) {
    *slot = live;
  }
}

/// Updates post-rebase metadata-bearing status of tracked `RemoveXattr` candidate paths for one
/// [`ReplayAction`] (`A-947` Round-27 `R26-M-S2`, Round-31 `R30-M2`, Round-33 `R32-M3`/`R32-S1`,
/// Round-34 `R33-M1`, Round-35 `R34-M1`/`R34-M3`/`R34-M5`/`M7`: materialized entries and freshly
/// `Create`d files, cross-kind/fresh/unlinked `Mknod`, and cross-kind/fresh `MakeDir` start with
/// zero xattrs on POSIX, whereas in-place same-type standing/copied special nodes and standing or
/// copied recreated directories retain `RemoveXattr` parity via [`PreRemoveXattrs`]).
fn track_meta_standing_action<'a>(
  green: &Green,
  action: &'a ReplayAction,
  handed: &BTreeSet<String>,
  track: &mut MetaStandTrack<'a>,
) {
  match action {
    ReplayAction::Materialized(entry) => set_meta_stand(&mut track.stands, &entry.path, false),
    ReplayAction::LinkFromSurvivor { path, .. } => set_meta_stand(&mut track.stands, path, true),
    ReplayAction::Effect(effect) => track_meta_standing_effect(green, effect, handed, track),
  }
}

/// Effect half of [`track_meta_standing_action`].
fn track_meta_standing_effect<'a>(
  green: &Green,
  effect: &'a Effect,
  handed: &BTreeSet<String>,
  track: &mut MetaStandTrack<'a>,
) {
  match effect {
    Effect::SetContent(path, _, _, source) if !handed.contains(path) => {
      set_meta_stand(
        &mut track.stands,
        path,
        !matches!(source, ContentSource::Created(_)),
      );
    }
    Effect::Special(path, node) => {
      let origin = track.copies.source_of(path);
      let live = !track.removed_specials.contains(path.as_str())
        && standing_special_at_origin(green, path, origin.as_ref())
          .is_some_and(|cur| cur.kind.same_type(node.kind));
      set_meta_stand(&mut track.stands, path, live);
    }
    Effect::RemoveSpecial(path) => {
      track.removed_specials.insert(path.as_str());
      set_meta_stand(&mut track.stands, path, false);
    }
    Effect::MakeDir(path) => {
      let origin = track.copies.source_of(path);
      let live = standing_dir_at_origin(green, path, origin.as_ref());
      set_meta_stand(&mut track.stands, path, live);
    }
    Effect::RemoveContent(path)
    | Effect::RemoveDir(path)
    | Effect::Symlink(path, _)
    | Effect::Hardlink(path, _, _) => set_meta_stand(&mut track.stands, path, false),
    Effect::CopyTree {
      dst, from, version, ..
    } => {
      track.copies.push(dst.as_str(), from.as_str(), *version);
      for (&path, slot) in track.stands.iter_mut() {
        if copy::in_tree(path, dst) {
          *slot = true;
        }
      }
    }
    _ => {}
  }
}

/// Returns paths carrying an `Effect::RemoveXattr` whose post-rebase node is absent or a
/// non-metadata kind (symlink/hardlink/fresh inode), so `rebased_from` and `rebased_from_parts`
/// omit unreplayable `VolumeOp::RemoveXattr` ops while `Green::submit` stays unchanged (`A-947`
/// Round-27 `R26-M-S2`, Round-35 `R34-M3`/`R34-M5`).
fn unreplayable_remove_xattr_paths(
  green: &Green,
  actions: &[ReplayAction],
  handed: &BTreeSet<String>,
) -> BTreeSet<String> {
  let stands: BTreeMap<&str, bool> = actions
    .iter()
    .filter_map(|action| match action {
      ReplayAction::Effect(Effect::RemoveXattr(path, _)) => Some(path.as_str()),
      _ => None,
    })
    .map(|path| {
      let head_meta = path.is_empty()
        || green.content.contains_key(path)
        || green.dirs.contains_key(path)
        || green.specials.contains_key(path);
      (path, head_meta)
    })
    .collect();
  if stands.is_empty() {
    return BTreeSet::new();
  }
  let mut track = MetaStandTrack {
    stands,
    copies: CopyPrefixIndex::default(),
    removed_specials: BTreeSet::new(),
  };
  for action in actions {
    track_meta_standing_action(green, action, handed, &mut track);
  }
  track
    .stands
    .into_iter()
    .filter(|&(_, live)| !live)
    .map(|(path, _)| path.to_owned())
    .collect()
}

/// A version's effects in the order a volume with real inodes replays them (A-663; §4.16 "Rebase,
/// the only corrective path"; `A-947` Round 21 `R20-P2`/`R20-P3`, Round 22 `R21-P1`/`R21-P2`/
/// `R21-P3`/`R21-P5`, Round 24 `R23-P1`–`R23-P3`, Round 27 `R26-M1`/`R26-M2`). Pairs regular-file
/// renames with their source removals, breaks any swap cycles cleanly in O(waves × (V + E) log V)
/// while preserving surviving hardlink inode identity, resolves all `Base` hardlinks cycle-free
/// (retargeting onto unbroken renames, untouched aliases, or jointly elected per-inode leaders with
/// follower chaining and exact materialization when no acyclic alias exists), folds post-rename
/// edits from `LinkFromSurvivor` into materialized leaders, and topologically orders every step
/// under POSIX dependencies with a Stage-4 checked-order safety net.
fn in_replay_order(
  green: &Green,
  effects: Vec<Effect>,
  handed: &BTreeSet<String>,
) -> Vec<ReplayAction> {
  let roots: Vec<String> = copy_restate::copy_roots(&effects)
    .into_iter()
    .map(str::to_owned)
    .collect();
  let roots_ref: Vec<&str> = roots.iter().map(String::as_str).collect();
  let mut steps = group_replay_steps(effects, handed, &roots_ref);
  break_rename_cycles(green, &mut steps, handed, &roots_ref);
  let canonical_homes = retarget_base_hardlinks(green, &mut steps, handed, &roots_ref);
  let order = resolve_acyclic_order(green, &mut steps, &canonical_homes, (handed, &roots_ref));
  let folded = fold_materialized_survivor_edits(green, &mut steps, &order, handed);
  let mut slots: Vec<Option<ReplayStep>> = steps.into_iter().map(Some).collect();
  let mut ordered = Vec::with_capacity(slots.len());
  for idx in order {
    if folded.contains(&idx) {
      continue;
    }
    if let Some(step) = slots.get_mut(idx).and_then(Option::take) {
      ordered.push(step.action);
      if let Some(removal) = step.paired_removal {
        ordered.push(ReplayAction::Effect(removal));
      }
    }
  }
  ordered
}

/// The names whose hard links a version's effects remove ([`Effect::RemoveHardlink`]).
fn removed_links(effects: &[Effect]) -> BTreeSet<String> {
  effects
    .iter()
    .filter_map(|effect| match effect {
      Effect::RemoveHardlink(path) => Some(path.clone()),
      _ => None,
    })
    .collect()
}

/// Canonical HEAD homes targeted by any `Base` [`Effect::Hardlink`] (`made == false`) in `actions`
/// (`A-947` Round-37 `R36-P1`: precomputed once per [`PreRemoveXattrs::collect`] so checking each
/// special replacement is O(log H) instead of scanning `actions` quadratically).
fn base_linked_homes<'a>(green: &'a Green, actions: &'a [ReplayAction]) -> BTreeSet<&'a str> {
  actions
    .iter()
    .filter_map(|action| match action {
      ReplayAction::Effect(Effect::Hardlink(_, target, false)) => {
        Some(green.file_named(target.as_str()))
      }
      _ => None,
    })
    .collect()
}

/// Whether `path`'s standing HEAD special inode has any surviving hard link (either an unremoved
/// HEAD link in `green.links_to` or a precomputed `Base` [`Effect::Hardlink`] home in
/// `linked_homes`). Mutating xattrs on `path` before `VolumeOp::Unlink(path)` would wipe those
/// surviving hard links' shared inode on POSIX/APFS (`A-947` Round-35 `R34-M1`, Round-37 `R36-P1`).
fn head_special_inode_is_shared(
  green: &Green,
  path: &str,
  linked_homes: &BTreeSet<&str>,
  removed_links: &BTreeSet<String>,
) -> bool {
  let kept_head_link = green
    .links_to
    .get(path)
    .is_some_and(|links| links.iter().any(|link| !removed_links.contains(link)));
  kept_head_link || linked_homes.contains(path)
}

/// Pre-removal xattr hoisting and post-`Mknod` xattr preservation during rebase restatement
/// (`A-947` Round-34 `R33-M1`, Round-35 `R34-M1`/`R34-M3`/`R34-M5`):
/// - For unshared same-type standing/copied `SpecialNode` replacements, emits `VolumeOp::RemoveXattr`
///   strictly before `VolumeOp::Unlink` (zero APFS `ENOATTR`, never mutating any hardlink-shared
///   inode) and re-emits untouched surviving xattrs after `VolumeOp::Mknod` on in-place
///   `Effect::Special` updates.
/// - For standing or copied directories recreated via `RemoveDir + MakeDir` (directories cannot be
///   hardlinked on POSIX), hoists `VolumeOp::RemoveXattr` strictly before `VolumeOp::Rmdir` so
///   real APFS avoids `ENOATTR` while `compose_directories` recompose -> resubmit parity holds.
#[derive(Default)]
struct PreRemoveXattrs {
  before_unlink: BTreeMap<String, BTreeSet<String>>,
  before_rmdir: BTreeMap<String, BTreeSet<String>>,
  preserved_special: BTreeMap<String, Vec<(String, Vec<u8>)>>,
  hoisted: BTreeMap<String, BTreeSet<String>>,
}

/// One candidate special-node replacement inspected by [`PreRemoveXattrs::record_special_target`].
struct SpecialTarget<'a> {
  path: &'a str,
  kind: crate::special::SpecialKind,
  materialized_xattrs: Option<&'a [(String, Vec<u8>)]>,
}

/// Targets discovered while scanning `actions` for [`PreRemoveXattrs::collect`].
struct PreRemoveTargets<'a> {
  /// Same-type replaced specials: `(can_hoist_pre_unlink, is_in_place_effect)`.
  specials: BTreeMap<&'a str, (bool, bool)>,
  /// Recreated standing/copied directories (`RemoveDir + MakeDir`).
  recreated_dirs: BTreeSet<&'a str>,
  /// Effective copy origin `(src, version)` for targets covered by an earlier `CopyTree`
  /// (uncovered HEAD targets are absent; O(1) per target, zero `Vec` cloning, `A-947` Round-37
  /// `R36-P2`).
  copy_origins: BTreeMap<&'a str, (String, u64)>,
}

/// Explicit `SetXattr` and non-dropped `RemoveXattr` names indexed by path for [`PreRemoveXattrs`].
#[derive(Default)]
struct XattrEffects<'a> {
  sets: BTreeMap<&'a str, BTreeSet<&'a str>>,
  removes: BTreeMap<&'a str, BTreeSet<&'a str>>,
}

impl PreRemoveXattrs {
  /// Scans `actions` once to plan pre-unlink/pre-rmdir `RemoveXattr` hoisting and post-`Mknod`
  /// surviving-xattr preservation.
  fn collect(
    green: &Green,
    actions: &[ReplayAction],
    (removed_links, drop_remove_xattr): (&BTreeSet<String>, &BTreeSet<String>),
  ) -> Self {
    let mut out = Self::default();
    if green.xattrs.is_empty()
      && !actions.iter().any(|action| {
        matches!(
          action,
          ReplayAction::Effect(Effect::CopyTree { .. } | Effect::RemoveXattr(_, _))
        )
      })
    {
      return out;
    }
    let targets = Self::find_targets(green, actions, removed_links, &mut out);
    if targets.specials.is_empty() && targets.recreated_dirs.is_empty() {
      return out;
    }
    let effects = Self::collect_xattr_effects(actions, drop_remove_xattr);
    out.hoist_special_xattrs(green, &targets, &effects);
    out.hoist_dir_xattrs(green, &targets, &effects);
    out
  }

  /// Identifies same-type replaced specials and recreated standing/copied directories in `actions`.
  fn find_targets<'a>(
    green: &Green,
    actions: &'a [ReplayAction],
    removed_links: &BTreeSet<String>,
    out: &mut Self,
  ) -> PreRemoveTargets<'a> {
    let linked_homes = base_linked_homes(green, actions);
    let mut copies = CopyPrefixIndex::default();
    let mut removed_dirs: BTreeSet<&'a str> = BTreeSet::new();
    let mut removed_specials: BTreeSet<&'a str> = BTreeSet::new();
    let mut targets = PreRemoveTargets {
      specials: BTreeMap::new(),
      recreated_dirs: BTreeSet::new(),
      copy_origins: BTreeMap::new(),
    };
    for action in actions {
      match action {
        ReplayAction::Effect(Effect::CopyTree {
          dst, from, version, ..
        }) => copies.push(dst.as_str(), from.as_str(), *version),
        ReplayAction::Effect(Effect::RemoveSpecial(path)) => {
          removed_specials.insert(path.as_str());
        }
        ReplayAction::Effect(Effect::RemoveDir(path)) => {
          removed_dirs.insert(path.as_str());
        }
        ReplayAction::Effect(Effect::MakeDir(path)) if removed_dirs.contains(path.as_str()) => {
          Self::record_dir_target(green, path.as_str(), &copies, &mut targets);
        }
        ReplayAction::Effect(Effect::Special(path, node))
          if !removed_specials.contains(path.as_str()) =>
        {
          out.record_special_target(
            green,
            SpecialTarget {
              path: path.as_str(),
              kind: node.kind,
              materialized_xattrs: None,
            },
            (&copies, &linked_homes, removed_links),
            &mut targets,
          );
        }
        ReplayAction::Materialized(MaterializedEntry {
          path,
          node: MaterializedNode::Special(spec),
          xattrs,
          ..
        }) => {
          out.record_special_target(
            green,
            SpecialTarget {
              path: path.as_str(),
              kind: spec.kind,
              materialized_xattrs: Some(xattrs.as_slice()),
            },
            (&copies, &linked_homes, removed_links),
            &mut targets,
          );
        }
        _ => {}
      }
    }
    targets
  }

  /// Records a recreated standing/copied directory target if `path` stood as a directory before
  /// `MakeDir(path)`.
  fn record_dir_target<'a>(
    green: &Green,
    path: &'a str,
    copies: &CopyPrefixIndex<'a>,
    targets: &mut PreRemoveTargets<'a>,
  ) {
    let origin = copies.source_of(path);
    if standing_dir_at_origin(green, path, origin.as_ref()) {
      targets.recreated_dirs.insert(path);
      if let Some(origin) = origin {
        targets.copy_origins.insert(path, origin);
      }
    }
  }

  /// Records a same-type replaced standing/copied special target (`materialized_xattrs == None`
  /// for in-place `Effect::Special`, `Some(xattrs)` for `MaterializedNode::Special`).
  fn record_special_target<'a>(
    &mut self,
    green: &Green,
    target: SpecialTarget<'a>,
    (copies, linked_homes, removed_links): (
      &CopyPrefixIndex<'a>,
      &BTreeSet<&str>,
      &BTreeSet<String>,
    ),
    targets: &mut PreRemoveTargets<'a>,
  ) {
    let origin = copies.source_of(target.path);
    if !standing_special_at_origin(green, target.path, origin.as_ref())
      .is_some_and(|cur| cur.kind.same_type(target.kind))
    {
      return;
    }
    let unshared = origin.is_some()
      || !head_special_inode_is_shared(green, target.path, linked_homes, removed_links);
    targets.specials.insert(
      target.path,
      (unshared, target.materialized_xattrs.is_none()),
    );
    if let Some(xattrs) = target.materialized_xattrs {
      if unshared {
        let standing = standing_xattrs_at_origin(green, target.path, origin.as_ref());
        self.add_absent_xattrs(&standing, target.path, xattrs);
      }
    } else if let Some(origin) = origin {
      targets.copy_origins.insert(target.path, origin);
    }
  }

  /// Indexes explicit `Effect::SetXattr` and non-dropped `Effect::RemoveXattr` names per path.
  fn collect_xattr_effects<'a>(
    actions: &'a [ReplayAction],
    drop_remove_xattr: &BTreeSet<String>,
  ) -> XattrEffects<'a> {
    let mut effects = XattrEffects::default();
    for action in actions {
      match action {
        ReplayAction::Effect(Effect::SetXattr(path, name, _)) => {
          effects
            .sets
            .entry(path.as_str())
            .or_default()
            .insert(name.as_str());
        }
        ReplayAction::Effect(Effect::RemoveXattr(path, name))
          if !drop_remove_xattr.contains(path) =>
        {
          effects
            .removes
            .entry(path.as_str())
            .or_default()
            .insert(name.as_str());
        }
        _ => {}
      }
    }
    effects
  }

  /// Adds standing xattrs on `path` absent from `keep` to `before_unlink`.
  fn add_absent_xattrs(
    &mut self,
    standing: &[(String, Vec<u8>)],
    path: &str,
    keep: &[(String, Vec<u8>)],
  ) {
    let keep_names: BTreeSet<&str> = keep.iter().map(|(name, _)| name.as_str()).collect();
    for (name, _) in standing {
      if !keep_names.contains(name.as_str()) {
        self
          .before_unlink
          .entry(path.to_owned())
          .or_default()
          .insert(name.clone());
      }
    }
  }

  /// Plans pre-unlink `RemoveXattr` hoisting and post-`Mknod` untouched-xattr preservation for
  /// same-type replaced specials.
  fn hoist_special_xattrs(
    &mut self,
    green: &Green,
    targets: &PreRemoveTargets<'_>,
    effects: &XattrEffects<'_>,
  ) {
    for (&path, &(unshared, in_place_effect)) in &targets.specials {
      for &name in effects.removes.get(path).into_iter().flatten() {
        self
          .hoisted
          .entry(path.to_owned())
          .or_default()
          .insert(name.to_owned());
        if unshared {
          self
            .before_unlink
            .entry(path.to_owned())
            .or_default()
            .insert(name.to_owned());
        }
      }
      if !in_place_effect {
        continue;
      }
      let origin = targets.copy_origins.get(path);
      let preserved: Vec<(String, Vec<u8>)> = standing_xattrs_at_origin(green, path, origin)
        .into_iter()
        .filter(|(name, _)| {
          !effects
            .sets
            .get(path)
            .is_some_and(|s| s.contains(name.as_str()))
            && !effects
              .removes
              .get(path)
              .is_some_and(|r| r.contains(name.as_str()))
        })
        .collect();
      if !preserved.is_empty() {
        self.preserved_special.insert(path.to_owned(), preserved);
      }
    }
  }

  /// Plans pre-rmdir `RemoveXattr` hoisting for recreated standing or copied directories.
  fn hoist_dir_xattrs(
    &mut self,
    green: &Green,
    targets: &PreRemoveTargets<'_>,
    effects: &XattrEffects<'_>,
  ) {
    for &path in &targets.recreated_dirs {
      for &name in effects.removes.get(path).into_iter().flatten() {
        self
          .hoisted
          .entry(path.to_owned())
          .or_default()
          .insert(name.to_owned());
        self
          .before_rmdir
          .entry(path.to_owned())
          .or_default()
          .insert(name.to_owned());
      }
      let origin = targets.copy_origins.get(path);
      for (name, _) in standing_xattrs_at_origin(green, path, origin) {
        if !effects
          .sets
          .get(path)
          .is_some_and(|s| s.contains(name.as_str()))
        {
          self
            .before_rmdir
            .entry(path.to_owned())
            .or_default()
            .insert(name);
        }
      }
    }
  }

  /// Drains and emits any pre-unlink `VolumeOp::RemoveXattr` ops for `path` when `will_unlink`.
  fn emit_before_unlink(
    &mut self,
    path: &str,
    will_unlink: bool,
    journal: &mut Vec<crate::increment::VolumeOp>,
  ) {
    if !will_unlink {
      return;
    }
    if let Some(names) = self.before_unlink.remove(path) {
      for name in names {
        journal.push(crate::increment::VolumeOp::RemoveXattr {
          path: path.to_owned(),
          name,
        });
      }
    }
  }

  /// Drains and emits any pre-rmdir `VolumeOp::RemoveXattr` ops for a recreated directory `path`.
  fn emit_before_rmdir(&mut self, path: &str, journal: &mut Vec<crate::increment::VolumeOp>) {
    if let Some(names) = self.before_rmdir.remove(path) {
      for name in names {
        journal.push(crate::increment::VolumeOp::RemoveXattr {
          path: path.to_owned(),
          name,
        });
      }
    }
  }

  /// Drains and re-emits untouched surviving xattrs after `VolumeOp::Mknod` on an in-place
  /// same-type `Effect::Special` replacement so POSIX/APFS and recompose parity keep them.
  fn emit_preserved_special(&mut self, path: &str, journal: &mut Vec<crate::increment::VolumeOp>) {
    if let Some(attrs) = self.preserved_special.remove(path) {
      for (name, value) in attrs {
        journal.push(crate::increment::VolumeOp::SetXattr {
          path: path.to_owned(),
          name,
          value,
        });
      }
    }
  }

  /// Whether a post-creation `Effect::RemoveXattr(path, name)` should still be emitted.
  fn should_emit_post(&self, path: &str, name: &str, drop_remove_xattr: &BTreeSet<String>) -> bool {
    !drop_remove_xattr.contains(path)
      && !self
        .hoisted
        .get(path)
        .is_some_and(|names| names.contains(name))
  }
}

/// One `VolumeOp::Copy` already restated during rebase: its destination root, source root, and
/// source version (`A-626` part 4, `A-947` Round-35 `R34-M5`).
pub(super) struct RestatedCopy {
  pub(super) dst: String,
  pub(super) from: String,
  pub(super) version: u64,
}

/// Mutable outputs accumulated while restating effects for [`Green::rebased_from`].
#[derive(Default)]
struct RestateWholeOut {
  /// The copies restated so far, each destination with its source and source's version: a file set
  /// beneath one from its source is the work's edit there, restated over what the copy brings
  /// (A-626 part 4, `copy_restate`), and subsequent replacement/absence checks read the copied
  /// tree rather than pre-copy HEAD (`A-947` Round-35 `R34-M5`).
  copies: Vec<RestatedCopy>,
  /// The sources of the renames restated: each one's removal is the rename's, not an unlink of its
  /// own.
  moved_from: BTreeSet<String>,
  /// Paths already vacated earlier in this rebase so a subsequent creation emits `Create` instead
  /// of editing an absent path (`A-947` Round-20 `R19-P2`) and repeated vacates never double-unlink.
  emptied: BTreeSet<String>,
  /// Pre-unlink / pre-rmdir xattr hoisting and post-`Mknod` xattr preservation state.
  pre_remove: PreRemoveXattrs,
  journal: Vec<crate::increment::VolumeOp>,
  changed: BTreeMap<String, Option<Vec<u8>>>,
}

/// Mutable outputs accumulated while restating effects for [`Green::rebased_from_parts`].
#[derive(Default)]
struct RestatePartsOut {
  /// The copies restated so far (`A-626` part 4, `A-947` Round-35 `R34-M5`).
  copies: Vec<RestatedCopy>,
  /// The sources of the renames restated: each one's removal is the rename's, not an unlink of its
  /// own.
  moved_from: BTreeSet<String>,
  /// Paths already vacated earlier in this rebase (`A-947` Round-20 `R19-P2`).
  emptied: BTreeSet<String>,
  /// Pre-unlink / pre-rmdir xattr hoisting and post-`Mknod` xattr preservation state.
  pre_remove: PreRemoveXattrs,
  journal: Vec<crate::increment::VolumeOp>,
  changed: BTreeMap<String, Option<RebasedFile>>,
}

/// Builds O(edit_size) [`RebasedFile::Parts`] directly from `ops` and `post_state` over a head file of `head_len`
/// bytes, matching [`apply_over`]'s clamping rules byte for byte while keeping every added/overwritten run `Own`.
fn parts_from_ops(
  path: &str,
  head_len: u64,
  ops: &[Op],
  post_state: crate::named::Post<'_>,
) -> RebasedFile {
  let mut pieces: Vec<RebasedPiece> =
    Vec::with_capacity(ops.len().saturating_mul(2).saturating_add(1));
  let mut written: Vec<u8> = Vec::new();
  let mut has_base = false;
  let mut total = 0u64;
  let push_base =
    |pieces: &mut Vec<RebasedPiece>, has_base: &mut bool, total: &mut u64, at: u64, len: u64| {
      if len == 0 {
        return;
      }
      *has_base = true;
      *total = total.saturating_add(len);
      if let Some(RebasedPiece::Base {
        at: prev_at,
        len: prev_len,
      }) = pieces.last_mut()
        && prev_at.saturating_add(*prev_len) == at
      {
        *prev_len = prev_len.saturating_add(len);
        return;
      }
      pieces.push(RebasedPiece::Base { at, len });
    };
  let mut pos = 0u64;
  for op in ops {
    if op.at > pos {
      let end = op.at.min(head_len);
      if end > pos {
        push_base(
          &mut pieces,
          &mut has_base,
          &mut total,
          pos,
          end.saturating_sub(pos),
        );
      }
      pos = op.at;
    }
    match op.kind {
      OpKind::Delete => pos = pos.saturating_add(op.len),
      OpKind::Truncate => pos = head_len,
      OpKind::Overwrite | OpKind::Insert | OpKind::Extend => {
        let span = post_state.span(op.src, op.len);
        let span_len = u64::try_from(span.len()).unwrap_or(u64::MAX);
        if span_len > 0 {
          let own_at = u64::try_from(written.len()).unwrap_or(u64::MAX);
          written.extend_from_slice(&span);
          total = total.saturating_add(span_len);
          if let Some(RebasedPiece::Own {
            at: prev_at,
            len: prev_len,
          }) = pieces.last_mut()
            && prev_at.saturating_add(*prev_len) == own_at
          {
            *prev_len = prev_len.saturating_add(span_len);
          } else {
            pieces.push(RebasedPiece::Own {
              at: own_at,
              len: span_len,
            });
          }
        }
        if op.kind == OpKind::Overwrite {
          pos = pos.saturating_add(op.len);
        }
      }
      _ => {}
    }
  }
  if pos < head_len {
    push_base(
      &mut pieces,
      &mut has_base,
      &mut total,
      pos,
      head_len.saturating_sub(pos),
    );
  }
  RebasedFile::Parts {
    origin: has_base.then(|| path.to_owned()),
    pieces,
    written,
    len: total,
  }
}

/// Restates a file's mapped content ops as declared operations, in head coordinates. The ops are one pass over the
/// head's `head_len` bytes ([`apply`]: each at its offset in the head, in order), while a journal is replayed one
/// operation at a time over the file as the operations before it left it. So each op is restated where [`apply`] stands
/// when it reaches it: past the output so far, with the head left from its cursor still after it. Restated at their
/// head offsets as they stand, an insert followed by a delete at the same offset deleted the inserted byte. The
/// post-state offset is re-derived when the rebased journal is next composed, so it is dropped here; an op of another
/// kind restates as nothing.
fn content_volume_ops(path: &str, ops: &[Op], head_len: u64) -> Vec<crate::increment::VolumeOp> {
  use crate::increment::VolumeOp;
  let mut restated = Vec::with_capacity(ops.len());
  // `pos`: the cursor in the head; `out`: the length [`apply`] has written, where the next op stands in the journal.
  let (mut pos, mut out) = (0u64, 0u64);
  for op in ops {
    if op.at > pos {
      out = out.saturating_add(op.at.min(head_len).saturating_sub(pos));
      pos = op.at;
    }
    let path = path.to_owned();
    let (at, len) = (out, op.len);
    match op.kind {
      OpKind::Overwrite => {
        restated.push(VolumeOp::Overwrite { path, at, len });
        out = out.saturating_add(len);
        pos = pos.saturating_add(len);
      }
      OpKind::Insert => {
        restated.push(VolumeOp::Insert { path, at, len });
        out = out.saturating_add(len);
      }
      OpKind::Extend => {
        restated.push(VolumeOp::Extend { path, at, len });
        out = out.saturating_add(len);
      }
      OpKind::Delete => {
        restated.push(VolumeOp::Delete {
          path,
          at,
          len: len.min(head_len.saturating_sub(pos)),
        });
        pos = pos.saturating_add(len);
      }
      // [`apply`] keeps nothing of the head past a truncate: the file is cut where its output stands.
      OpKind::Truncate => {
        restated.push(VolumeOp::Truncate { path, len: out });
        pos = head_len;
      }
      _ => {}
    }
  }
  restated
}

/// Files one per-dimension merge result into the accepted effects or the conflict windows.
fn record(
  effects: &mut Vec<Effect>,
  windows: &mut Vec<ConflictWindow>,
  result: Result<Option<Effect>, ConflictWindow>,
) {
  match result {
    Ok(Some(effect)) => effects.push(effect),
    Ok(None) => {}
    Err(window) => windows.push(window),
  }
}

/// A file's length, as an op's coordinates count it.
fn len_of(bytes: &[u8]) -> u64 {
  u64::try_from(bytes.len()).unwrap_or(u64::MAX)
}

/// An op mapped to the head (`head_len` bytes), in the head's canonical form. A truncate removes the bytes it saw, its
/// span `[at, at + len)`, a run of its base's bytes as the interval algebra composes a removal (`slates_vfs::algebra`),
/// and is judged by its span with the edge rule as every removal is. Where the head grew past that span after the base
/// (an append at the end the work never saw) it no longer runs to the file's end, so it is the delete of its span,
/// which `apply`, the version's delta and every reader of the delta take as exactly those bytes: cut to the head's end,
/// it removed the append (A-612). Any other op, and a truncate that still runs to the end, is unchanged.
fn at_head(op: Op, head_len: u64) -> Op {
  if op.kind == OpKind::Truncate && op.at.saturating_add(op.len) < head_len {
    return Op {
      kind: OpKind::Delete,
      ..op
    };
  }
  op
}

/// An `Insert` op that adds a whole file's bytes at offset zero from post-state offset zero (used
/// for a create or a rename's destination, whose bytes are supplied directly, not by `src`).
fn insert_whole(len: u64) -> Op {
  Op {
    kind: OpKind::Insert,
    flags: 0,
    path: 0,
    at: 0,
    len,
    src: 0,
  }
}

/// `post_state[src .. src + len]`, clamped to bounds.
fn post_slice(post_state: crate::named::Post<'_>, src: u64, len: u64) -> Vec<u8> {
  post_state.span(src, len).into_owned()
}

/// Read an IPC payload exactly. A saturated or truncated range must never become valid metadata.
fn special_payload(
  doc: &OpsDoc,
  post: crate::named::Post<'_>,
  op: &Op,
) -> Result<SpecialNode, crate::ops_doc::DocDecodeError> {
  use crate::ops_doc::DocDecodeError;
  if doc.paths.path(op.path).is_none() {
    return Err(DocDecodeError::BadPath);
  }
  let end = op
    .src
    .checked_add(op.len)
    .ok_or(DocDecodeError::Truncated)?;
  if end > post.len() {
    return Err(DocDecodeError::Truncated);
  }
  SpecialNode::decode(&post.span(op.src, op.len))
}

/// A walk of the nodes beneath a path ([`Green::beneath_cursor`]), kept between steps.
#[derive(Debug, Default)]
pub struct BeneathCursor {
  /// The files' walk.
  files: crate::ptrie::Cursor,
  /// The directories' walk, once the files' has ended.
  dirs: crate::ptrie::Cursor,
  /// Whether the files' walk has ended.
  in_dirs: bool,
}

mod branch;
mod finishing;
mod node_moves;
mod replay_reads;
pub use branch::{Lent, Lineage, LineageGreen, LineageRefused, Release};
pub use replay_reads::ReplayReads;

mod copy;
pub use copy::CopyRefusal;

mod reserving;
pub use reserving::Reserving;

mod deciding;

mod computing;
pub use computing::{Computing, Judging};

mod copy_checkpoint;

mod copy_restate;

#[cfg(test)]
mod apply_tests;
#[cfg(test)]
mod copy_tests;
#[cfg(test)]
mod named_tests;

mod reanchor;
pub use reanchor::{ReanchorRefused, Reanchored};

mod position;
pub use position::PositionRefused;

// A computed verdict's wire form (A-658 part 3a): what a green's holder sends its owner, read back against the increment
// it judged (`Computed::encode`, `Green::computed_from`).
mod computed_wire;

mod stack;
pub use stack::{Landed, RestateRefused, Restated, TreeBase, TreeNode, Upper};

#[cfg(test)]
mod compute_tests;
#[cfg(test)]
mod computed_wire_tests;
#[cfg(test)]
mod held_tests;
#[cfg(test)]
mod history_block_tests;
#[cfg(test)]
mod judge_tests;
#[cfg(test)]
mod node_exclusive_tests;

#[cfg(test)]
mod unseen_bytes_tests;

#[cfg(test)]
mod applying_tests;
#[cfg(test)]
mod fold_tests;
#[cfg(test)]
mod replaced_node_tests;

#[cfg(test)]
mod scan_tests;

#[cfg(test)]
mod node_tests;

#[cfg(test)]
mod restate_tests;

#[cfg(test)]
mod copy_restate_tests;

#[cfg(test)]
mod head_under_tests;

// A held verdict staged a unit a step and published whole (A-752 part 3c).
pub(crate) mod staging;
// Each key's last change, written by a commit aside and moved in at its publish (A-752 part 3c U4).
mod last_changes;
/// A judged verdict's commit, a stage ([`Green::begin_committing`]).
pub use staging::Staging as Committing;
/// A recorded version's apply, a stage ([`Green::begin_applying`]).
pub use staging::Staging as Applying;
pub use staging::{GivenUp, StageTicket, StageWriter, Staging, StagingStep};

#[cfg(test)]
mod head_bound_tests;
#[cfg(test)]
mod standing_tests;

#[cfg(test)]
mod publish_tests;

#[cfg(test)]
mod tests {
  use super::*;

  /// An increment under construction: its ops document and the post-state its content ops add from.
  #[derive(Default)]
  struct Steps {
    doc: OpsDoc,
    post: Vec<u8>,
  }

  impl Steps {
    /// `bytes` inserted into `path` at `at`.
    fn insert(mut self, path: &str, at: u64, bytes: &[u8]) -> Steps {
      let path = self.doc.paths.intern(path);
      let src = self.post.len() as u64;
      self.post.extend_from_slice(bytes);
      self.doc.ops.push(Op {
        kind: OpKind::Insert,
        flags: 0,
        path,
        at,
        len: bytes.len() as u64,
        src,
      });
      self
    }

    /// `bytes` overwriting `path` at `at`.
    fn overwrite(mut self, path: &str, at: u64, bytes: &[u8]) -> Steps {
      let path = self.doc.paths.intern(path);
      let src = self.post.len() as u64;
      self.post.extend_from_slice(bytes);
      self.doc.ops.push(Op {
        kind: OpKind::Overwrite,
        flags: 0,
        path,
        at,
        len: bytes.len() as u64,
        src,
      });
      self
    }

    /// `path` created holding `bytes`.
    fn create(mut self, path: &str, bytes: &[u8]) -> Steps {
      let index = self.doc.paths.intern(path);
      self.doc.ops.push(Op {
        kind: OpKind::Create,
        flags: 0,
        path: index,
        at: 0,
        len: 0,
        src: u64::MAX,
      });
      self.insert(path, 0, bytes)
    }

    /// `from` renamed to `to` (the op is keyed at its destination, its source the `src` path index).
    fn rename(mut self, from: &str, to: &str) -> Steps {
      let to = self.doc.paths.intern(to);
      let from = self.doc.paths.intern(from);
      self.doc.ops.push(Op {
        kind: OpKind::Rename,
        flags: 0,
        path: to,
        at: 0,
        len: 0,
        src: from,
      });
      self
    }

    /// `path` removed.
    fn remove(mut self, path: &str) -> Steps {
      let path = self.doc.paths.intern(path);
      self.doc.ops.push(Op {
        kind: OpKind::Unlink,
        flags: 0,
        path,
        at: 0,
        len: 0,
        src: u64::MAX,
      });
      self
    }

    /// Directory `path` created.
    fn mkdir(mut self, path: &str) -> Steps {
      let path = self.doc.paths.intern(path);
      self.doc.ops.push(Op {
        kind: OpKind::Mkdir,
        flags: 0,
        path,
        at: 0,
        len: 0,
        src: u64::MAX,
      });
      self
    }

    /// Symlink `path` pointing to `target`.
    fn symlink(mut self, path: &str, target: &str) -> Steps {
      let path = self.doc.paths.intern(path);
      let src = self.post.len() as u64;
      self.post.extend_from_slice(target.as_bytes());
      self.doc.ops.push(Op {
        kind: OpKind::Symlink,
        flags: 0,
        path,
        at: 0,
        len: target.len() as u64,
        src,
      });
      self
    }

    /// The increment `id` based on version `base`.
    fn at(self, id: u8, base: u64) -> Increment {
      Increment {
        id: [id; 32],
        base,
        doc: self.doc,
        post_state: self.post,
        evidence: Vec::new(),
        named: Default::default(),
      }
    }
  }

  /// A-547 (GAPS "an edit after a rename is accepted and lost", 2026-11-09; §4.16 "Composition at seal"). Do: make a
  /// green holding files `a` and `b`; submit a work based on that version that renames `a` over `b` and then appends
  /// `XY` at `b`'s end; replay the version's chain entry, encoded and decoded, on a green that holds the version before
  /// it. Expect: the work accepted, and `b` holding `a`'s bytes and the edit, `0123456789XY`, with `a` gone, live and
  /// replayed alike. Before, the verdict copied `a`'s head bytes to `b` and dropped `b`'s own ops, so the submit was
  /// accepted and the edit lost.
  #[test]
  fn an_edit_after_a_rename_over_a_file_is_merged_with_the_renamed_bytes() {
    let first = Steps::default()
      .create("a", b"0123456789")
      .create("b", b"bbbbbbbbbbbbbbbb")
      .at(1, 0);
    let mut green = Green::new();
    let mut replayed = Green::new();
    assert_eq!(green.submit(&first), Outcome::Accepted { version: 1 });
    assert_eq!(replayed.submit(&first), Outcome::Accepted { version: 1 });
    let edited = Steps::default()
      .rename("a", "b")
      .insert("b", 10, b"XY")
      .at(2, 1);
    let (outcome, applied) = green.submit_resolved(&edited);
    assert_eq!(outcome, Outcome::Accepted { version: 2 });
    assert_eq!(
      green.content_bytes("b"),
      Some(b"0123456789XY".as_slice()),
      "the edit after the rename is lost"
    );
    assert_eq!(
      green.content_bytes("a"),
      None,
      "the rename's source is gone"
    );
    let applied = applied.expect("an accepted version's effects");
    let increment_bytes = edited.encode();
    let entry = crate::chain_entry::encode(
      crate::chain_entry::held_for_tests(&increment_bytes),
      &edited,
      &applied,
      None,
      None,
      None,
    );
    let decoded = crate::chain_entry::decode(&entry, &increment_bytes).expect("the entry decodes");
    assert_eq!(
      decoded.applied, applied,
      "the entry carries what the verdict resolved"
    );
    assert_eq!(
      replayed.apply_recorded(&mut decoded.increment.clone(), &decoded.applied),
      2
    );
    assert_eq!(
      replayed.content_bytes("b"),
      Some(b"0123456789XY".as_slice()),
      "the replayed version lost the edit"
    );
  }

  /// Wave 8B oracle: `parts_from_ops` materialized over `head` equals `apply_over` byte for byte across every content
  /// op kind (`Overwrite`, `Insert`, `Delete`, `Extend`, `Truncate`) and boundary clamp, while keeping every written
  /// range `Own` even when the written bytes match `head`.
  #[test]
  fn parts_from_ops_matches_apply_across_edit_kinds_and_keeps_written_bytes_own() {
    let head: Vec<u8> = (0u8..=255).cycle().take(512).collect();
    let head_len = head.len() as u64;
    let matching_tail = &head[100..164];
    let cases: &[(&str, Vec<Op>, Vec<u8>)] = &[
      (
        "overwrite-matching-head",
        vec![Op {
          kind: OpKind::Overwrite,
          flags: 0,
          path: 0,
          at: 100,
          len: matching_tail.len() as u64,
          src: 0,
        }],
        matching_tail.to_vec(),
      ),
      (
        "mixed-insert-overwrite-delete-extend",
        vec![
          Op {
            kind: OpKind::Insert,
            flags: 0,
            path: 0,
            at: 0,
            len: 5,
            src: 0,
          },
          Op {
            kind: OpKind::Overwrite,
            flags: 0,
            path: 0,
            at: 32,
            len: 16,
            src: 5,
          },
          Op {
            kind: OpKind::Delete,
            flags: 0,
            path: 0,
            at: 80,
            len: 40,
            src: u64::MAX,
          },
          Op {
            kind: OpKind::Extend,
            flags: 0,
            path: 0,
            at: head_len,
            len: 12,
            src: 21,
          },
        ],
        b"HEAD!0123456789abcdefTAIL_EXTEND!".to_vec(),
      ),
      (
        "overwrite-then-truncate",
        vec![
          Op {
            kind: OpKind::Overwrite,
            flags: 0,
            path: 0,
            at: 10,
            len: 4,
            src: 0,
          },
          Op {
            kind: OpKind::Truncate,
            flags: 0,
            path: 0,
            at: 20,
            len: 0,
            src: u64::MAX,
          },
        ],
        b"WXYZ".to_vec(),
      ),
      (
        "empty-truncate-all",
        vec![Op {
          kind: OpKind::Truncate,
          flags: 0,
          path: 0,
          at: 0,
          len: 0,
          src: u64::MAX,
        }],
        Vec::new(),
      ),
    ];

    for (name, ops, post) in cases {
      let post_view = crate::named::Post::inline(post);
      let expected = apply_over((&head, head_len), ops, post_view);
      let built = parts_from_ops("f.bin", head_len, ops, post_view);
      let RebasedFile::Parts {
        pieces,
        written,
        len,
        ..
      } = built
      else {
        panic!("case {name}: expected RebasedFile::Parts");
      };
      assert_eq!(len, expected.len() as u64, "case {name}: len mismatch");
      let mut materialized = Vec::with_capacity(expected.len());
      for piece in &pieces {
        match *piece {
          RebasedPiece::Base { at, len } => {
            let start = usize::try_from(at).expect("offset fits usize");
            let end = start + usize::try_from(len).expect("len fits usize");
            materialized.extend_from_slice(&head[start..end]);
          }
          RebasedPiece::Own { at, len } => {
            let start = usize::try_from(at).expect("offset fits usize");
            let end = start + usize::try_from(len).expect("len fits usize");
            materialized.extend_from_slice(&written[start..end]);
          }
        }
      }
      assert_eq!(materialized, expected, "case {name}: bytes mismatch");
      if *name == "overwrite-matching-head" {
        assert_eq!(
          written, matching_tail,
          "matching head bytes written by an op must stay Own"
        );
        assert!(
          pieces.iter().any(
            |p| matches!(p, RebasedPiece::Own { at: 0, len } if *len == matching_tail.len() as u64)
          ),
          "expected Own piece for matching overwrite"
        );
      }
    }
  }

  /// Staging-safe layered overwrite oracle: layered overwrites on a large file preserve historical
  /// reads and lazy BLAKE3 digests, and parent and branch diverge cleanly across all versions after
  /// `branch_at`.
  #[test]
  fn inplace_overwrite_preserves_fork_history_and_digests() {
    let initial: Vec<u8> = (0u8..=255).cycle().take(65_536).collect();
    let mut parent = Green::new();
    let v1 = Steps::default().create("big.bin", &initial).at(1, 0);
    assert_eq!(parent.submit(&v1), Outcome::Accepted { version: 1 });

    // First layered overwrite on the initial 64 KiB file.
    let patch_a = b"PATCH_A_16_BYTES";
    let v2 = Steps::default()
      .overwrite("big.bin", 1024, patch_a)
      .at(2, 1);
    assert_eq!(parent.submit(&v2), Outcome::Accepted { version: 2 });

    let mut expected_v2 = initial.clone();
    expected_v2[1024..1024 + patch_a.len()].copy_from_slice(patch_a);
    assert_eq!(
      parent.content_at_bytes("big.bin", 1).as_deref(),
      Some(initial.as_slice())
    );
    assert_eq!(
      parent.content_at_bytes("big.bin", 2).as_deref(),
      Some(expected_v2.as_slice())
    );
    assert_eq!(
      parent.content_bytes("big.bin"),
      Some(expected_v2.as_slice())
    );

    // Branch at v2 via Lineage: Ptrie root now has holders > 1, so neither parent nor branch may mutate the shared
    // leaf in place.
    let (mut lineage, parent_handle) = Lineage::new(parent);
    let branch_handle = lineage.branch(parent_handle, 2).expect("branch at v2");

    let patch_parent = b"PARENT_DIVERGED!";
    let v3_parent = Steps::default()
      .overwrite("big.bin", 4096, patch_parent)
      .at(3, 2);
    assert_eq!(
      lineage
        .with(parent_handle, |g| g.submit(&v3_parent))
        .expect("submit parent"),
      Outcome::Accepted { version: 3 }
    );

    let patch_branch = b"BRANCH_DIVERGED!";
    let v1_branch = Steps::default()
      .overwrite("big.bin", 4096, patch_branch)
      .at(4, 0);
    assert_eq!(
      lineage
        .with(branch_handle, |g| g.submit(&v1_branch))
        .expect("submit branch"),
      Outcome::Accepted { version: 1 }
    );

    let mut expected_parent = expected_v2.clone();
    expected_parent[4096..4096 + patch_parent.len()].copy_from_slice(patch_parent);
    let mut expected_branch = expected_v2.clone();
    expected_branch[4096..4096 + patch_branch.len()].copy_from_slice(patch_branch);

    let expected_parent_hash = *blake3::hash(&expected_parent).as_bytes();
    let expected_branch_hash = *blake3::hash(&expected_branch).as_bytes();

    lineage
      .with(parent_handle, |parent| {
        assert_eq!(
          parent.content_at_bytes("big.bin", 1).as_deref(),
          Some(initial.as_slice())
        );
        assert_eq!(
          parent.content_at_bytes("big.bin", 2).as_deref(),
          Some(expected_v2.as_slice())
        );
        assert_eq!(
          parent.content_bytes("big.bin"),
          Some(expected_parent.as_slice())
        );
        assert_eq!(
          parent.content.digest_of("big.bin"),
          Some((expected_parent.len() as u64, expected_parent_hash))
        );
      })
      .expect("read parent");

    lineage
      .with(branch_handle, |branch| {
        assert_eq!(
          branch.content_at_bytes("big.bin", 0).as_deref(),
          Some(expected_v2.as_slice())
        );
        assert_eq!(
          branch.content_bytes("big.bin"),
          Some(expected_branch.as_slice())
        );
        assert_eq!(
          branch.content.digest_of("big.bin"),
          Some((expected_branch.len() as u64, expected_branch_hash))
        );
      })
      .expect("read branch");
  }

  /// Wave 8.2A exact encoding length: `OpsDoc::encoded_len` and `Increment::encoded_len` must equal the exact
  /// byte length produced by `encode()` across empty, multi-op, evidence-carrying, and named-run increments.
  #[test]
  fn increment_encoded_len_matches_encode_bytes() {
    let empty = Increment {
      id: [1u8; 32],
      base: 0,
      doc: OpsDoc::default(),
      post_state: Vec::new(),
      evidence: Vec::new(),
      named: crate::named::Named::default(),
    };
    assert_eq!(empty.doc.encoded_len(), empty.doc.encode().len());
    assert_eq!(empty.encoded_len(), empty.encode().len());

    let mut rich = Steps::default()
      .create("dir/alpha.txt", b"hello world")
      .overwrite("dir/beta.rs", 12, b"patch")
      .at(7, 42);
    rich.evidence.push([9u8; 32]);
    rich.evidence.push([11u8; 32]);
    let _ = rich.push_named(crate::named::NamedRun {
      identity: crate::named::Identity {
        hash: [5u8; 32],
        len: 4096,
      },
      offset: 0,
      len: 4096,
    });
    assert_eq!(rich.doc.encoded_len(), rich.doc.encode().len());
    assert_eq!(rich.encoded_len(), rich.encode().len());
  }

  /// Checks one generated pure-overwrite history against `crate::map::map_range` across all bases, ranges, and points.
  fn assert_overwrite_case_matches_oracle(seed: &mut u64) {
    use crate::map::{Mapped, map_range};
    let mut next = || {
      *seed = seed
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
      *seed
    };
    let mut pd = PathDeltas::default();
    let mut raw: Vec<Vec<Op>> = Vec::new();
    for version in 1u64..=32 {
      let count = usize::try_from(next() % 3).unwrap_or(1) + 1;
      let mut ops = Vec::with_capacity(count);
      let mut cursor = 0u64;
      for _ in 0..count {
        let at = cursor.saturating_add(next() % 16);
        let len = (next() % 20) + 1;
        if next() % 2 == 0 {
          ops.push(Op {
            kind: OpKind::Overwrite,
            flags: 0,
            path: 0,
            at,
            len,
            src: 0,
          });
        } else {
          // SDK same-length replacement pair: Delete(at, len) + Insert(at, len).
          ops.push(Op {
            kind: OpKind::Delete,
            flags: 0,
            path: 0,
            at,
            len,
            src: u64::MAX,
          });
          ops.push(Op {
            kind: OpKind::Insert,
            flags: 0,
            path: 0,
            at,
            len,
            src: 0,
          });
        }
        cursor = at.saturating_add(len);
      }
      raw.push(ops.clone());
      pd.record(version, ops);
    }
    assert_eq!(pd.last_shift, 0);
    for base in 0u64..=32 {
      let slice: Vec<&[Op]> = raw[usize::try_from(base).unwrap_or(0)..]
        .iter()
        .map(Vec::as_slice)
        .collect();
      for start in 0u64..96 {
        for len in [0u64, 1, 2, 5, 13, 32] {
          let range = Range::new(start, len);
          let oracle = matches!(map_range(&slice, range), Mapped::Overlaps);
          assert_eq!(
            pd.overlaps_since(base, range),
            oracle,
            "mismatch at base={base} range={range:?}"
          );
        }
      }
    }
  }

  /// Wave 8.2A oracle: `PathDeltas::overlaps_since` must match `crate::map::map_range` across every generated
  /// history of overwrites (including overlapping, adjacent, nested, identical-start, and split spans) and
  /// across every non-empty range and zero-length point query at every base version, and must activate on real
  /// `Green::submit` overwrites (non-vacuity `overwrite_index_hits`).
  #[test]
  fn overwrite_index_matches_map_range_oracle() {
    let mut seed = 0x51a7_e582_a001_u64;
    for _ in 0..64 {
      assert_overwrite_case_matches_oracle(&mut seed);
    }

    // Non-vacuity on Green::submit with lagging pure overwrites.
    let mut green = Green::new();
    let base_v1 = Steps::default().create("hot.bin", &[b'A'; 256]).at(1, 0);
    assert_eq!(green.submit(&base_v1), Outcome::Accepted { version: 1 });
    for step in 0..16u64 {
      let inc = Steps::default()
        .overwrite("hot.bin", step * 8, &[b'B'; 8])
        .at(u8::try_from(step + 2).unwrap_or(255), step + 1);
      assert_eq!(green.submit(&inc), Outcome::Accepted { version: step + 2 });
    }
    let before_hits = green.overwrite_index_hits();
    let lagging_disjoint = Steps::default()
      .overwrite("hot.bin", 200, &[b'C'; 8])
      .at(99, 1);
    assert_eq!(
      green.submit(&lagging_disjoint),
      Outcome::Accepted { version: 18 }
    );
    assert!(
      green.overwrite_index_hits() > before_hits,
      "overwrite_index_hits must advance on pure-overwrite lagging submit"
    );
    let lagging_conflict = Steps::default()
      .overwrite("hot.bin", 16, &[b'Z'; 8])
      .at(100, 1);
    assert!(matches!(
      green.submit(&lagging_conflict),
      Outcome::Conflict { .. }
    ));
  }

  /// Step 4 oracle: cooperative [`IncrementEncoder`] produces byte-for-byte identical encodings to
  /// [`Increment::encode`] at every slice size (including 1 byte/turn), and
  /// [`Green::judge_computed_taking`] + [`Green::make_step`] + [`Judged::restore_buffers_into`] +
  /// [`Green::commit_judged_for`] matches [`Green::submit`] without cloning `post_state`.
  #[test]
  fn sliced_increment_encoder_and_taking_commit_match_serial_oracle() {
    let mut base_green = Green::new();
    let v1 = Steps::default().create("a.bin", b"hello world!").at(1, 0);
    assert_eq!(base_green.submit(&v1), Outcome::Accepted { version: 1 });

    let mut inc = Steps::default()
      .create("big.bin", &vec![b'Q'; 4096])
      .overwrite("a.bin", 6, b"slates")
      .at(2, 1);
    inc.evidence = vec![[0xAA; 32], [0xBB; 32]];
    assert_increment_encoder_matches_serial(&inc);

    let mut serial_green = Green::new();
    assert_eq!(serial_green.submit(&v1), Outcome::Accepted { version: 1 });
    assert_eq!(serial_green.submit(&inc), Outcome::Accepted { version: 2 });

    assert_taking_commit_matches_serial(&mut base_green, &mut serial_green, &inc);
  }

  fn assert_taking_commit_matches_serial(
    base_green: &mut Green,
    serial_green: &mut Green,
    inc: &Increment,
  ) {
    let computed = base_green.compute(inc).expect("compute");
    let mut inc_taking = inc.clone();
    let Judgment::Accepted(mut judged) = base_green
      .judge_computed_taking(&mut inc_taking, computed)
      .expect("judge_computed_taking")
    else {
      panic!("expected Accepted");
    };
    assert!(
      inc_taking.post_state.is_empty(),
      "judge_computed_taking must move post_state instead of cloning"
    );
    let make_turns = drive_make_step(base_green, &mut judged, 256);
    assert!(make_turns > 1, "make_step must slice across turns");
    judged.restore_buffers_into(&mut inc_taking);
    assert_eq!(inc_taking.post_state, inc.post_state);
    let (version, _) = base_green
      .commit_judged_for(judged, &inc_taking)
      .expect("commit_judged_for");
    assert_eq!(version, 2);
    assert_eq!(
      base_green.content_at("big.bin", 2),
      serial_green.content_at("big.bin", 2)
    );
    assert_eq!(
      base_green.content_at("a.bin", 2),
      serial_green.content_at("a.bin", 2)
    );
    assert_eq!(base_green.head_identity(), serial_green.head_identity());
  }

  fn assert_increment_encoder_matches_serial(inc: &Increment) {
    let expected_bytes = inc.encode();
    for slice in [1u64, 7, 63, 256, 8192] {
      let mut enc = inc.begin_encode();
      let mut steps = 0usize;
      while !enc.step(inc, slice) {
        steps += 1;
        assert!(steps < 20_000, "encoder must terminate for slice={slice}");
      }
      assert_eq!(
        enc.finish(),
        expected_bytes,
        "IncrementEncoder must match Increment::encode byte-for-byte at slice={slice}"
      );
    }
  }

  fn drive_make_step(green: &Green, judged: &mut Judged, slice: u64) -> usize {
    let mut turns = 0usize;
    loop {
      let made = green.make_step(judged, slice).expect("make_step");
      turns += 1;
      if made.done {
        return turns;
      }
    }
  }

  /// Step 4 checkpoint encoder oracle: cooperative [`CheckpointEncoder`] produces bytes identical
  /// to [`Green::checkpoint`] + [`crate::checkpoint::Checkpoint::into_encoded`] across creates,
  /// edits, removals, directories, symlinks, and head checks at every slice size down to 1 B/turn.
  #[test]
  fn sliced_checkpoint_encoder_matches_checkpoint_into_encoded() {
    let mut green = Green::new();
    let v1 = Steps::default().create("a.bin", b"hello world!").at(1, 0);
    let v2 = Steps::default()
      .create("big.bin", &vec![b'Q'; 4096])
      .overwrite("a.bin", 6, b"slates")
      .at(2, 1);
    let v3 = Steps::default()
      .create("removed.bin", b"ephemeral")
      .mkdir("sub")
      .symlink("sub/link", "../a.bin")
      .at(3, 2);
    let v4 = Steps::default().remove("removed.bin").at(4, 3);
    for (inc, expected) in [(&v1, 1), (&v2, 2), (&v3, 3), (&v4, 4)] {
      assert_eq!(green.submit(inc), Outcome::Accepted { version: expected });
    }
    let head_check = Some((green.head(), green.head_identity()));
    let mut expected_cp = green.checkpoint(4).expect("checkpoint at 4");
    expected_cp.head_check = head_check;
    let expected_bytes = expected_cp.into_encoded();
    for slice in [1u64, 7, 128, 4096, 65536] {
      let mut enc = green
        .begin_checkpoint_encode(4, head_check)
        .expect("begin_checkpoint_encode");
      let mut steps = 0usize;
      while !enc.step(&green, slice).expect("step") {
        steps += 1;
        assert!(
          steps < 50_000,
          "checkpoint encoder must terminate for slice={slice}"
        );
      }
      assert_eq!(
        enc.finish(),
        expected_bytes,
        "CheckpointEncoder must match Checkpoint::into_encoded byte-for-byte at slice={slice}"
      );
    }
  }
}

#[cfg(test)]
mod kind_replace_tests {
  use super::*;

  #[derive(Default)]
  struct Ops {
    doc: OpsDoc,
    post: Vec<u8>,
  }

  impl Ops {
    fn create(mut self, path: &str, bytes: &[u8]) -> Self {
      let index = self.doc.paths.intern(path);
      self.doc.ops.push(Op {
        kind: OpKind::Create,
        flags: 0,
        path: index,
        at: 0,
        len: 0,
        src: u64::MAX,
      });
      if !bytes.is_empty() {
        let src = self.post.len() as u64;
        self.post.extend_from_slice(bytes);
        self.doc.ops.push(Op {
          kind: OpKind::Insert,
          flags: 0,
          path: index,
          at: 0,
          len: bytes.len() as u64,
          src,
        });
      }
      self
    }

    fn overwrite(mut self, path: &str, at: u64, bytes: &[u8]) -> Self {
      let index = self.doc.paths.intern(path);
      let src = self.post.len() as u64;
      self.post.extend_from_slice(bytes);
      self.doc.ops.push(Op {
        kind: OpKind::Overwrite,
        flags: 0,
        path: index,
        at,
        len: bytes.len() as u64,
        src,
      });
      self
    }

    fn unlink(mut self, path: &str) -> Self {
      let index = self.doc.paths.intern(path);
      self.doc.ops.push(Op {
        kind: OpKind::Unlink,
        flags: 0,
        path: index,
        at: 0,
        len: 0,
        src: u64::MAX,
      });
      self
    }

    fn mkdir(mut self, path: &str) -> Self {
      let index = self.doc.paths.intern(path);
      self.doc.ops.push(Op {
        kind: OpKind::Mkdir,
        flags: 0,
        path: index,
        at: 0,
        len: 0,
        src: u64::MAX,
      });
      self
    }

    fn rmdir(mut self, path: &str) -> Self {
      let index = self.doc.paths.intern(path);
      self.doc.ops.push(Op {
        kind: OpKind::Rmdir,
        flags: 0,
        path: index,
        at: 0,
        len: 0,
        src: u64::MAX,
      });
      self
    }

    fn mode(mut self, path: &str, mode: u32) -> Self {
      let index = self.doc.paths.intern(path);
      self.doc.ops.push(Op {
        kind: OpKind::SetMode,
        flags: 0,
        path: index,
        at: 0,
        len: u64::from(mode),
        src: u64::MAX,
      });
      self
    }

    fn xattr(mut self, path: &str, name: &str, value: &[u8]) -> Self {
      let path = self.doc.paths.intern(path);
      let attr = self.doc.paths.intern(name);
      let src = self.post.len() as u64;
      self.post.extend_from_slice(value);
      self.doc.ops.push(Op {
        kind: OpKind::SetXattr,
        flags: 0,
        path,
        at: attr,
        len: value.len() as u64,
        src,
      });
      self
    }

    fn copy(mut self, src: &str, dst: &str, version: u64) -> Self {
      let dst = self.doc.paths.intern(dst);
      let src = self.doc.paths.intern(src);
      self.doc.ops.push(Op {
        kind: OpKind::Copy,
        flags: 0,
        path: dst,
        at: version,
        len: 0,
        src,
      });
      self
    }

    fn symlink(mut self, path: &str, target: &str) -> Self {
      let path = self.doc.paths.intern(path);
      let target = self.doc.paths.intern(target);
      self.doc.ops.push(Op {
        kind: OpKind::Symlink,
        flags: 0,
        path,
        at: 0,
        len: 0,
        src: target,
      });
      self
    }

    fn rename(mut self, src: &str, dst: &str) -> Self {
      let dst = self.doc.paths.intern(dst);
      let src = self.doc.paths.intern(src);
      self.doc.ops.push(Op {
        kind: OpKind::Rename,
        flags: 0,
        path: dst,
        at: 0,
        len: 0,
        src,
      });
      self
    }

    fn link(mut self, path: &str, target: &str) -> Self {
      let path = self.doc.paths.intern(path);
      let target = self.doc.paths.intern(target);
      let node = self.doc.nodes.intern(crate::ops_doc::NodeRef {
        path: target,
        origin: crate::ops_doc::NodeOrigin::Base,
      });
      self.doc.ops.push(Op {
        kind: OpKind::Link,
        flags: 0,
        path,
        at: 0,
        len: 0,
        src: node,
      });
      self
    }

    fn fifo(mut self, path: &str) -> Self {
      let path = self.doc.paths.intern(path);
      let encoded = SpecialNode {
        kind: crate::special::SpecialKind::Fifo,
        uid: 0,
        gid: 0,
        atime: 0,
        mtime: 0,
        ctime: 0,
        btime: 0,
      }
      .encode();
      let src = self.post.len() as u64;
      self.post.extend_from_slice(&encoded);
      self.doc.ops.push(Op {
        kind: OpKind::Mknod,
        flags: 0,
        path,
        at: 0,
        len: encoded.len() as u64,
        src,
      });
      self
    }

    fn at(self, id: u8, base: u64) -> Increment {
      Increment {
        id: [id; 32],
        base,
        doc: self.doc,
        post_state: self.post,
        evidence: Vec::new(),
        named: Default::default(),
      }
    }
  }

  fn assert_kind_replace_head_target(green: &Green) {
    assert_eq!(green.content_bytes("target"), Some(b"newfile".as_slice()));
    assert!(!green.dirs.contains_key("target"));
    assert_eq!(green.content_bytes("target/child"), None);
    assert_eq!(green.modes.get("target"), None);
    assert_eq!(green.xattrs.get("target", "user.old"), None);
    assert_eq!(
      green.xattrs.get("target", "user.fresh").map(Vec::as_slice),
      Some(b"fval".as_slice())
    );
  }

  fn assert_kind_replace_head_swap(green: &Green) {
    assert!(green.dirs.contains_key("swap"));
    assert_eq!(green.content_bytes("swap"), None);
    assert_eq!(
      green.content_bytes("swap/sub"),
      Some(b"childbytes".as_slice())
    );
    assert_eq!(green.modes.get("swap"), None);
    assert_eq!(green.xattrs.get("swap", "user.old"), None);
    assert_eq!(
      green.xattrs.get("swap", "user.fresh").map(Vec::as_slice),
      Some(b"dval".as_slice())
    );
  }

  fn assert_kind_replace_v1_target(green: &Green) {
    assert!(green.dir_at("target", 1));
    assert_eq!(green.content_at("target", 1), None);
    assert_eq!(green.mode_at("target", 1), Some(0o755));
    assert_eq!(
      green.xattr_at("target", "user.old", 1).as_deref(),
      Some(b"dirval".as_slice())
    );
  }

  fn assert_kind_replace_v1_swap(green: &Green) {
    assert!(!green.dir_at("swap", 1));
    assert_eq!(
      green.content_at("swap", 1),
      Some(ContentAt::Bytes(std::borrow::Cow::Borrowed(b"oldbytes")))
    );
    assert_eq!(green.mode_at("swap", 1), Some(0o755));
    assert_eq!(
      green.xattr_at("swap", "user.old", 1).as_deref(),
      Some(b"fileval".as_slice())
    );
  }

  fn replay_chain_entry(
    replayed: &mut Green,
    inc: &Increment,
    applied: &[crate::chain_entry::Applied],
    expected_version: u64,
  ) {
    let inc_bytes = inc.encode();
    let entry = crate::chain_entry::encode(
      crate::chain_entry::held_for_tests(&inc_bytes),
      inc,
      applied,
      None,
      None,
      None,
    );
    let decoded = crate::chain_entry::decode(&entry, &inc_bytes).expect("decode chain entry");
    let mut replay_inc = decoded.increment;
    assert_eq!(
      replayed.apply_recorded(&mut replay_inc, &decoded.applied),
      expected_version
    );
  }

  fn assert_kind_replace_replay(
    replayed: &mut Green,
    green: &mut Green,
    v2: &Increment,
    applied: &[crate::chain_entry::Applied],
  ) {
    replay_chain_entry(replayed, v2, applied, 2);
    assert_eq!(replayed.head_identity(), green.head_identity());
    assert_eq!(replayed.modes.get("target"), None);
    assert_eq!(replayed.xattrs.get("target", "user.old"), None);
    assert_eq!(replayed.modes.get("swap"), None);
    assert_eq!(replayed.xattrs.get("swap", "user.old"), None);
  }

  fn assert_kind_replace_checkpoint(green: &Green, expected_identity: [u8; 32]) {
    let checkpoint = green.checkpoint(2).expect("checkpoint at 2");
    let mut restored = Green::restore(crate::origin::Origin::default(), &checkpoint);
    assert_eq!(restored.head_identity(), expected_identity);
    assert_eq!(
      restored.content_bytes("target"),
      Some(b"newfile".as_slice())
    );
    assert!(restored.dirs.contains_key("swap"));
    assert_eq!(restored.xattrs.get("target", "user.old"), None);
    assert_eq!(restored.xattrs.get("swap", "user.old"), None);
  }

  fn assert_kind_replace_fold(green: &mut Green, expected_identity: [u8; 32]) {
    green.fold_history_before(2);
    assert_eq!(green.head_identity(), expected_identity);
    assert_eq!(green.content_bytes("target"), Some(b"newfile".as_slice()));
    assert!(green.dirs.contains_key("swap"));
  }

  /// SVN-3 / Invariant 2 & 3a: Do replace a non-empty directory (`target`) with a file and a
  /// file (`swap`) with a directory + child in one increment; verify old modes and xattrs do NOT
  /// leak, v1 historical reads stay intact, chain replay matches `head_identity()`, and
  /// checkpoint + fold preserve v2 cleanly.
  #[test]
  fn kind_replace_dir_to_file_and_file_to_dir_drop_old_metadata_and_replay_identically() {
    let v1 = Ops::default()
      .mkdir("target")
      .mode("target", 0o755)
      .xattr("target", "user.old", b"dirval")
      .create("target/child", b"inner")
      .create("swap", b"oldbytes")
      .mode("swap", 0o755)
      .xattr("swap", "user.old", b"fileval")
      .at(1, 0);
    let mut green = Green::new();
    let mut replayed = Green::new();
    assert_eq!(green.submit(&v1), Outcome::Accepted { version: 1 });
    assert_eq!(replayed.submit(&v1), Outcome::Accepted { version: 1 });

    let v2 = Ops::default()
      .unlink("target/child")
      .rmdir("target")
      .create("target", b"newfile")
      .xattr("target", "user.fresh", b"fval")
      .unlink("swap")
      .mkdir("swap")
      .xattr("swap", "user.fresh", b"dval")
      .create("swap/sub", b"childbytes")
      .at(2, 1);
    let (outcome, applied) = green.submit_resolved(&v2);
    assert_eq!(outcome, Outcome::Accepted { version: 2 });
    let applied = applied.expect("accepted version effects");

    assert_kind_replace_head_target(&green);
    assert_kind_replace_head_swap(&green);
    assert_kind_replace_v1_target(&green);
    assert_kind_replace_v1_swap(&green);
    assert_kind_replace_replay(&mut replayed, &mut green, &v2, &applied);

    let expected_identity = green.head_identity();
    assert_kind_replace_checkpoint(&green, expected_identity);
    assert_kind_replace_fold(&mut green, expected_identity);
  }

  fn assert_copied_tree_kind_replace_sub(green: &Green) {
    assert_eq!(green.content_bytes("dst/sub"), Some(b"replaced".as_slice()));
    assert!(!green.dirs.contains_key("dst/sub"));
    assert_eq!(green.xattrs.get("dst/sub", "user.old"), None);
    assert_eq!(
      green.xattrs.get("dst/sub", "user.new").map(Vec::as_slice),
      Some(b"ok".as_slice())
    );
  }

  fn assert_copied_tree_kind_replace_item(green: &Green) {
    assert!(green.dirs.contains_key("dst/item"));
    assert_eq!(green.content_bytes("dst/item"), None);
    assert_eq!(green.content_bytes("dst/item/k"), Some(b"kid".as_slice()));
    assert_eq!(green.xattrs.get("dst/item", "user.old"), None);
  }

  /// SVN-3 / Invariant 2 & 3a (copied tree): Do copy `src` -> `dst` and replace `dst/sub`
  /// (dir -> file) and `dst/item` (file -> dir + child) in the same increment; expect acceptance,
  /// zero leaked xattrs, and bit-exact chain replay.
  #[test]
  fn kind_replace_inside_copied_tree_in_same_increment_and_replay() {
    let v1 = Ops::default()
      .mkdir("src")
      .mkdir("src/sub")
      .xattr("src/sub", "user.old", b"1")
      .create("src/sub/a", b"inner")
      .create("src/item", b"orig")
      .xattr("src/item", "user.old", b"2")
      .at(1, 0);
    let mut green = Green::new();
    let mut replayed = Green::new();
    assert_eq!(green.submit(&v1), Outcome::Accepted { version: 1 });
    assert_eq!(replayed.submit(&v1), Outcome::Accepted { version: 1 });

    let v2 = Ops::default()
      .copy("src", "dst", 1)
      .unlink("dst/sub/a")
      .rmdir("dst/sub")
      .create("dst/sub", b"replaced")
      .xattr("dst/sub", "user.new", b"ok")
      .unlink("dst/item")
      .mkdir("dst/item")
      .create("dst/item/k", b"kid")
      .at(2, 1);
    let (outcome, applied) = green.submit_resolved(&v2);
    assert_eq!(outcome, Outcome::Accepted { version: 2 });
    let applied = applied.expect("accepted copied-tree kind replace");
    assert_copied_tree_kind_replace_sub(&green);
    assert_copied_tree_kind_replace_item(&green);

    replay_chain_entry(&mut replayed, &v2, &applied, 2);
    assert_eq!(replayed.head_identity(), green.head_identity());
  }

  fn assert_conflict_class(
    outcome: &Outcome,
    path: &str,
    class: MergeConflictClass,
    message: &str,
  ) {
    assert!(
      matches!(
        outcome,
        Outcome::Conflict { windows }
          if windows.iter().any(|window| window.path == path && window.class == class)
      ),
      "{message}"
    );
  }

  fn seeded_kind_replace_green(seed: &Increment) -> Green {
    let mut green = Green::new();
    assert_eq!(green.submit(seed), Outcome::Accepted { version: 1 });
    green
  }

  fn assert_concurrent_replace_delete_modify(
    seed: &Increment,
    concurrent: &Increment,
    replace: &Increment,
    path: &str,
    message: &str,
  ) {
    let mut green = seeded_kind_replace_green(seed);
    assert_eq!(green.submit(concurrent), Outcome::Accepted { version: 2 });
    assert_conflict_class(
      &green.submit(replace),
      path,
      MergeConflictClass::DeleteModify,
      message,
    );
  }

  /// SVN-3 / Invariant 1 & 3b-c: Verify concurrent `DeleteModify` and non-removing `TypeChanged`
  /// remain strictly enforced.
  #[test]
  fn kind_replace_preserves_concurrent_delete_modify_and_type_changed() {
    let seed = Ops::default()
      .mkdir("dir")
      .create("dir/a", b"a")
      .create("file", b"orig")
      .at(1, 0);

    let concurrent_edit = Ops::default().overwrite("file", 0, b"edit").at(2, 1);
    let replace_file = Ops::default().unlink("file").mkdir("file").at(3, 1);
    assert_concurrent_replace_delete_modify(
      &seed,
      &concurrent_edit,
      &replace_file,
      "file",
      "concurrent file edit must trigger DeleteModify",
    );

    let concurrent_child = Ops::default().create("dir/late", b"late").at(2, 1);
    let replace_dir = Ops::default()
      .unlink("dir/a")
      .rmdir("dir")
      .create("dir", b"nowfile")
      .at(3, 1);
    assert_concurrent_replace_delete_modify(
      &seed,
      &concurrent_child,
      &replace_dir,
      "dir",
      "concurrent child in replaced dir must trigger DeleteModify",
    );

    let concurrent_xattr = Ops::default().xattr("dir", "user.k", b"v").at(2, 1);
    let replace_dir_meta = Ops::default()
      .unlink("dir/a")
      .rmdir("dir")
      .create("dir", b"nowfile")
      .at(3, 1);
    assert_concurrent_replace_delete_modify(
      &seed,
      &concurrent_xattr,
      &replace_dir_meta,
      "dir",
      "concurrent dir xattr change must trigger DeleteModify",
    );

    let mut g4 = seeded_kind_replace_green(&seed);
    let bare_create = Ops::default().create("dir", b"clash").at(2, 1);
    assert_conflict_class(
      &g4.submit(&bare_create),
      "dir",
      MergeConflictClass::TypeChanged,
      "Create over dir without rmdir must trigger TypeChanged",
    );

    let bare_mkdir = Ops::default().mkdir("file").at(3, 1);
    assert_conflict_class(
      &g4.submit(&bare_mkdir),
      "file",
      MergeConflictClass::TypeChanged,
      "Mkdir over file without unlink must trigger TypeChanged",
    );
  }

  fn assert_non_dir_initial_state(green: &Green) {
    assert!(green.special("fifo").is_some());
    assert_eq!(green.mode("fifo"), Some(0o640));
    assert_eq!(green.xattr("fifo", "user.old"), Some(b"special".as_slice()));
    assert_eq!(
      green.symlinks.get("link").map(String::as_str),
      Some("target.txt")
    );
  }

  fn assert_fifo_replaced_with_regular_file(green: &Green) {
    assert!(green.special("fifo").is_none());
    assert_eq!(
      green.content_bytes("fifo"),
      Some(b"now-regular\n".as_slice())
    );
    assert_eq!(green.mode("fifo"), None, "old special mode must drop");
    assert_eq!(
      green.xattr("fifo", "user.old"),
      None,
      "old special xattr must drop"
    );
    assert_eq!(green.xattr("fifo", "user.file"), Some(b"fresh".as_slice()));
  }

  fn assert_symlink_replaced_with_regular_file(green: &Green) {
    assert_eq!(green.symlinks.get("link"), None);
    assert_eq!(
      green.content_bytes("link"),
      Some(b"from-symlink\n".as_slice())
    );
    assert_eq!(
      green.xattr("link", "user.file"),
      Some(b"link-now-file".as_slice())
    );
  }

  fn assert_cross_kind_effect_classification() {
    // Cross-kind transitions, directory replacement (`RemoveDir + MakeDir`), and fresh file
    // recreation (`RemoveContent + SetContent(_, Created)`) are flagged (`R28-M1`); same-kind
    // file-over-file renames (`RemoveContent + SetContent(_, Copied)`, `A-618`) are not.
    let effects = [
      Effect::RemoveSymlink("sym".to_owned()),
      Effect::SetContent(
        "sym".to_owned(),
        None,
        Vec::new(),
        ContentSource::Created(Vec::new()),
      ),
      Effect::RemoveHardlink("hl".to_owned()),
      Effect::SetContent(
        "hl".to_owned(),
        None,
        Vec::new(),
        ContentSource::Created(Vec::new()),
      ),
      Effect::RemoveDir("dir".to_owned()),
      Effect::MakeDir("dir".to_owned()),
      Effect::RemoveContent("fresh".to_owned()),
      Effect::SetContent(
        "fresh".to_owned(),
        None,
        Vec::new(),
        ContentSource::Created(Vec::new()),
      ),
      Effect::RemoveContent("renamed".to_owned()),
      Effect::SetContent(
        "renamed".to_owned(),
        None,
        Vec::new(),
        ContentSource::Copied("src".to_owned(), Vec::new()),
      ),
    ];
    let replaced = kind_replaced_paths(&effects);
    assert!(replaced.contains("sym"));
    assert!(replaced.contains("hl"));
    assert!(replaced.contains("dir"));
    assert!(replaced.contains("fresh"));
    assert!(!replaced.contains("renamed"));
  }

  /// Do replace non-directory nodes of different kinds (a FIFO special node carrying mode + xattr,
  /// and a symlink) with regular files in one increment, and replay on a second `Green`. Expect:
  /// v2 accepts both replacements, the special node's old mode and xattr are dropped while new
  /// file bytes and xattrs stand, the symlink becomes a regular file, `kind_replaced_paths` flags
  /// all cross-kind transitions (including symlink/hardlink/special <-> file) while preserving
  /// same-kind file replacement, and replay reaches the identical head identity.
  #[test]
  fn non_dir_kind_replacement_to_regular_file_drops_stale_metadata_and_replays() {
    let v1 = Ops::default()
      .fifo("fifo")
      .mode("fifo", 0o640)
      .xattr("fifo", "user.old", b"special")
      .symlink("link", "target.txt")
      .at(1, 0);
    let mut green = Green::new();
    let mut replayed = Green::new();
    assert_eq!(green.submit(&v1), Outcome::Accepted { version: 1 });
    assert_eq!(replayed.submit(&v1), Outcome::Accepted { version: 1 });
    assert_non_dir_initial_state(&green);

    let v2 = Ops::default()
      .unlink("fifo")
      .create("fifo", b"now-regular\n")
      .xattr("fifo", "user.file", b"fresh")
      .unlink("link")
      .create("link", b"from-symlink\n")
      .xattr("link", "user.file", b"link-now-file")
      .at(2, 1);
    let (outcome, applied) = green.submit_resolved(&v2);
    assert_eq!(outcome, Outcome::Accepted { version: 2 });
    let applied = applied.expect("accepted non-dir kind replace");
    assert_fifo_replaced_with_regular_file(&green);
    assert_symlink_replaced_with_regular_file(&green);
    assert_cross_kind_effect_classification();

    replay_chain_entry(&mut replayed, &v2, &applied, 2);
    assert_eq!(replayed.head_identity(), green.head_identity());
  }

  fn assert_non_empty_rmdir_mkdir_conflicts(green: &mut Green) {
    let v3 = Ops::default().create("d/child", b"keep").at(3, 2);
    assert_eq!(green.submit(&v3), Outcome::Accepted { version: 3 });
    let non_empty = Ops::default().rmdir("d").mkdir("d").at(4, 3);
    assert!(
      matches!(
        green.submit(&non_empty),
        Outcome::Conflict { ref windows, .. }
          if windows.iter().any(|w| w.path == "d" && w.class == MergeConflictClass::DeleteModify)
      ),
      "non-empty rmdir+mkdir must still conflict DeleteModify"
    );
    assert!(green.is_dir("d"));
  }

  /// Round-10 Item 1 (Case C non-copied `rmdir(d) + mkdir(d)`): Do create directory `d`, then
  /// submit `rmdir("d") + mkdir("d")` in one increment and replay on a second `Green`; also verify
  /// a non-empty `d/child` still conflicts with `DeleteModify`. Expect: empty `rmdir+mkdir`
  /// accepts, preserves directory `d` with `head_identity == head_identity_from_scratch`, replays
  /// identically, and non-empty `rmdir+mkdir` conflicts without deleting `d`.
  #[test]
  fn round10_item1_rmdir_then_mkdir_preserves_directory_and_replays() {
    let v1 = Ops::default().mkdir("d").at(1, 0);
    let mut green = Green::new();
    let mut replayed = Green::new();
    assert_eq!(green.submit(&v1), Outcome::Accepted { version: 1 });
    assert_eq!(replayed.submit(&v1), Outcome::Accepted { version: 1 });

    let v2 = Ops::default().rmdir("d").mkdir("d").at(2, 1);
    let (outcome, applied) = green.submit_resolved(&v2);
    assert_eq!(outcome, Outcome::Accepted { version: 2 });
    let applied = applied.expect("accepted rmdir+mkdir effects");
    assert!(green.is_dir("d"), "rmdir+mkdir must preserve directory d");
    assert_eq!(green.head_identity(), green.head_identity_from_scratch());

    replay_chain_entry(&mut replayed, &v2, &applied, 2);
    assert!(
      replayed.is_dir("d"),
      "replayed rmdir+mkdir must preserve directory d"
    );
    assert_eq!(replayed.head_identity(), green.head_identity());
    assert_non_empty_rmdir_mkdir_conflicts(&mut green);
  }

  /// Asserts that `path` remains a directory whose stale mode and `user.old` xattr dropped while
  /// its fresh `user.new` xattr stands.
  fn assert_fresh_dir_metadata(green: &Green, path: &str) {
    assert!(green.is_dir(path), "{path} must remain a directory");
    assert_eq!(green.mode(path), None, "old dir mode must drop");
    assert_eq!(
      green.xattr(path, "user.old"),
      None,
      "old dir xattr must drop"
    );
    assert_eq!(
      green.xattr(path, "user.new"),
      Some(b"fresh".as_slice()),
      "fresh dir xattr must stand"
    );
  }

  /// Round-11 Item 8 (Case M2a non-copied `rmdir(d) + mkdir(d)` drops stale directory metadata):
  /// Do create directory `d` with mode `0o750` and xattr `user.old`, then submit
  /// `rmdir("d") + mkdir("d")` with fresh xattr `user.new`, and replay on a replica. Expect:
  /// `d` remains a directory, old mode and xattr are dropped, fresh xattr stands, and replay
  /// matches head identity.
  #[test]
  fn round11_item8_rmdir_mkdir_drops_stale_dir_metadata_and_replays() {
    let v1 = Ops::default()
      .mkdir("d")
      .mode("d", 0o750)
      .xattr("d", "user.old", b"stale")
      .at(1, 0);
    let mut green = Green::new();
    let mut replayed = Green::new();
    assert_eq!(green.submit(&v1), Outcome::Accepted { version: 1 });
    assert_eq!(replayed.submit(&v1), Outcome::Accepted { version: 1 });

    let v2 = Ops::default()
      .rmdir("d")
      .mkdir("d")
      .xattr("d", "user.new", b"fresh")
      .at(2, 1);
    let (outcome, applied) = green.submit_resolved(&v2);
    assert_eq!(outcome, Outcome::Accepted { version: 2 });
    let applied = applied.expect("accepted rmdir+mkdir");
    assert_fresh_dir_metadata(&green, "d");
    assert_eq!(green.head_identity(), green.head_identity_from_scratch());

    replay_chain_entry(&mut replayed, &v2, &applied, 2);
    assert_fresh_dir_metadata(&replayed, "d");
    assert_eq!(replayed.head_identity(), green.head_identity());
  }

  fn assert_non_copied_rmdir_refused(seed: &Increment, bad: &Increment, label: &str) {
    let mut green = seeded_kind_replace_green(seed);
    assert_conflict_class(
      &green.submit(bad),
      "d",
      MergeConflictClass::DeleteModify,
      label,
    );
    assert_eq!(green.head(), 1, "{label}: head must not advance");
    assert!(green.is_dir("d"), "{label}: d must stay a directory");
    assert!(
      green.content_bytes("d").is_none(),
      "{label}: d must not become a file"
    );
  }

  /// Round-13 `R12-B1` (non-copied `Rmdir + Create` wrong-kind child removal and new descendants):
  /// Do submit (1) `unlink("d/sub") + rmdir("d") + create("d")` over a child directory `d/sub`,
  /// (2) `rmdir("d") + create("d")` paired with each descendant addition kind (`create`, `mkdir`,
  /// `symlink`, `fifo`, `rename`, `link`, `copy`) strictly beneath `d`, plus positive controls
  /// (`rmdir("d/sub") + rmdir("d") + create("d")` and `rmdir("d") + mkdir("d") + create("d/child")`).
  /// Expect: all unsafe cases refuse `DeleteModify` on `"d"` with zero tree corruption, while
  /// both positive controls accept with matching `head_identity_from_scratch()`.
  #[test]
  fn round13_r12_b1_non_copied_rmdir_refuses_wrong_kind_unlink_and_new_descendants() {
    let sub_seed = Ops::default().mkdir("d").mkdir("d/sub").at(1, 0);
    let wrong_unlink = Ops::default()
      .unlink("d/sub")
      .rmdir("d")
      .create("d", b"now_file")
      .at(2, 1);
    assert_non_copied_rmdir_refused(
      &sub_seed,
      &wrong_unlink,
      "unlink on child dir must not clear d/sub for rmdir(d)",
    );

    let mut ok_sub = seeded_kind_replace_green(&sub_seed);
    let right_rmdir = Ops::default()
      .rmdir("d/sub")
      .rmdir("d")
      .create("d", b"now_file")
      .at(2, 1);
    assert_eq!(
      ok_sub.submit(&right_rmdir),
      Outcome::Accepted { version: 2 }
    );
    assert_eq!(ok_sub.content_bytes("d"), Some(&b"now_file"[..]));
    assert!(!ok_sub.is_dir("d") && !ok_sub.is_dir("d/sub"));
    assert_eq!(ok_sub.head_identity(), ok_sub.head_identity_from_scratch());

    let dir_seed = Ops::default()
      .mkdir("d")
      .create("src", b"copied")
      .create("anchor", b"anchor")
      .at(1, 0);
    let child_cases = [
      (
        "create child",
        Ops::default()
          .rmdir("d")
          .create("d", b"f")
          .create("d/child", b"c")
          .at(2, 1),
      ),
      (
        "mkdir child",
        Ops::default()
          .rmdir("d")
          .create("d", b"f")
          .mkdir("d/child")
          .at(2, 1),
      ),
      (
        "symlink child",
        Ops::default()
          .rmdir("d")
          .create("d", b"f")
          .symlink("d/child", "t")
          .at(2, 1),
      ),
      (
        "special child",
        Ops::default()
          .rmdir("d")
          .create("d", b"f")
          .fifo("d/child")
          .at(2, 1),
      ),
      (
        "rename child",
        Ops::default()
          .rmdir("d")
          .create("d", b"f")
          .rename("src", "d/child")
          .at(2, 1),
      ),
      (
        "hardlink child",
        Ops::default()
          .rmdir("d")
          .create("d", b"f")
          .link("d/child", "anchor")
          .at(2, 1),
      ),
      (
        "copy child",
        Ops::default()
          .rmdir("d")
          .create("d", b"f")
          .copy("src", "d/child", 1)
          .at(2, 1),
      ),
    ];
    for (label, bad) in child_cases {
      assert_non_copied_rmdir_refused(&dir_seed, &bad, label);
    }

    let mut recreated = seeded_kind_replace_green(&dir_seed);
    let valid_recreate = Ops::default()
      .rmdir("d")
      .mkdir("d")
      .create("d/child", b"fresh")
      .at(2, 1);
    assert_eq!(
      recreated.submit(&valid_recreate),
      Outcome::Accepted { version: 2 }
    );
    assert!(recreated.is_dir("d"));
    assert_eq!(recreated.content_bytes("d/child"), Some(&b"fresh"[..]));
    assert_eq!(
      recreated.head_identity(),
      recreated.head_identity_from_scratch()
    );
  }

  fn assert_dual_creation_refused(seed: &Increment, bad: &Increment, path: &str, label: &str) {
    let mut green = seeded_kind_replace_green(seed);
    assert_conflict_class(
      &green.submit(bad),
      path,
      MergeConflictClass::TypeChanged,
      label,
    );
    assert_eq!(green.head(), 1, "{label}: head must not advance");
    assert!(
      !(green.content_bytes(path).is_some() && green.is_dir(path)),
      "{label}: {path} must not be both file and dir"
    );
  }

  /// Round-13 `R12-B2` (non-copied multi-kind creation exclusion): Do submit conflicting creation
  /// kinds on the same path — `rmdir+mkdir+create` on a dir (Case 4a), `unlink+mkdir+create` on a
  /// symlink (Case 4c), `unlink+mkdir+overwrite` on a file, and fresh multi-kind pairs (`create+
  /// mkdir`, `create+symlink`, `mkdir+symlink`, `create+rename`). Expect: every case refuses with
  /// `MergeConflictClass::TypeChanged` without creating dual-kind state.
  #[test]
  fn round13_r12_b2_non_copied_conflicting_creation_kinds_refused() {
    let seed = Ops::default()
      .mkdir("d")
      .symlink("s", "target")
      .create("f", b"orig")
      .create("src", b"src")
      .at(1, 0);
    let cases = [
      (
        "d",
        "Case 4a: rmdir + mkdir + create",
        Ops::default()
          .rmdir("d")
          .mkdir("d")
          .create("d", b"dual")
          .at(2, 1),
      ),
      (
        "s",
        "Case 4c: symlink unlink + mkdir + create",
        Ops::default()
          .unlink("s")
          .mkdir("s")
          .create("s", b"dual")
          .at(2, 1),
      ),
      (
        "f",
        "file unlink + mkdir + overwrite",
        Ops::default()
          .unlink("f")
          .mkdir("f")
          .overwrite("f", 0, b"edit")
          .at(2, 1),
      ),
      (
        "x",
        "fresh create + mkdir",
        Ops::default().create("x", b"a").mkdir("x").at(2, 1),
      ),
      (
        "x",
        "fresh create + symlink",
        Ops::default().create("x", b"a").symlink("x", "t").at(2, 1),
      ),
      (
        "x",
        "fresh mkdir + symlink",
        Ops::default().mkdir("x").symlink("x", "t").at(2, 1),
      ),
      (
        "x",
        "fresh create + rename",
        Ops::default().create("x", b"a").rename("src", "x").at(2, 1),
      ),
      (
        "x",
        "fresh create + hardlink",
        Ops::default().create("x", b"a").link("x", "src").at(2, 1),
      ),
    ];
    for (path, label, bad) in cases {
      assert_dual_creation_refused(&seed, &bad, path, label);
    }
  }

  /// Asserts that `bad` is refused with `DeleteModify` on `"d"` without advancing `green` past
  /// `expected_head` and keeping `"d"` as a directory.
  fn assert_no_op_rename_rmdir_refused(
    green: &mut Green,
    bad: &Increment,
    expected_head: u64,
    label: &str,
  ) {
    assert_conflict_class(
      &green.submit(bad),
      "d",
      MergeConflictClass::DeleteModify,
      label,
    );
    assert_eq!(green.head(), expected_head, "{label}: head must not move");
    assert!(green.is_dir("d"), "{label}: d must stay a directory");
    assert!(
      green.content_bytes("d").is_none(),
      "{label}: d must not become a file"
    );
  }

  /// Verifies Cases 1, 2, and 4 of `R13-B1`: same-file hardlink rename no-ops (`d/f -> hl`,
  /// `d/hl -> anchor`, and two distinct hardlinks `d/hl -> ext` to `anchor`) must not count as
  /// removing children beneath `rmdir("d")`.
  fn assert_same_file_hardlink_rename_rmdir_cases() {
    // Case 1: rename("d/f", "hl") where hl -> d/f
    let mut g1 = Green::new();
    let v1 = Ops::default().mkdir("d").create("d/f", b"secret").at(1, 0);
    assert_eq!(g1.submit(&v1), Outcome::Accepted { version: 1 });
    let v2 = Ops::default().link("hl", "d/f").at(2, 1);
    assert_eq!(g1.submit(&v2), Outcome::Accepted { version: 2 });
    let bad1 = Ops::default()
      .rename("d/f", "hl")
      .rmdir("d")
      .create("d", b"now_file")
      .at(3, 2);
    assert_no_op_rename_rmdir_refused(&mut g1, &bad1, 2, "Case 1: file -> own hardlink");
    assert_eq!(g1.content_bytes("d/f"), Some(&b"secret"[..]));

    // Case 2: rename("d/hl", "anchor") where d/hl -> anchor
    let mut g2 = Green::new();
    let s1 = Ops::default().mkdir("d").create("anchor", b"a").at(1, 0);
    assert_eq!(g2.submit(&s1), Outcome::Accepted { version: 1 });
    let s2 = Ops::default().link("d/hl", "anchor").at(2, 1);
    assert_eq!(g2.submit(&s2), Outcome::Accepted { version: 2 });
    let bad2 = Ops::default()
      .rename("d/hl", "anchor")
      .rmdir("d")
      .create("d", b"now_file")
      .at(3, 2);
    assert_no_op_rename_rmdir_refused(&mut g2, &bad2, 2, "Case 2: hardlink -> its home");
    assert_eq!(
      g2.hardlinks().find(|(p, _)| p == "d/hl").map(|(_, t)| t),
      Some("anchor")
    );

    // Case 4: rename("d/hl", "ext") where both d/hl -> anchor and ext -> anchor
    let s3 = Ops::default().link("ext", "anchor").at(3, 2);
    assert_eq!(g2.submit(&s3), Outcome::Accepted { version: 3 });
    let bad4 = Ops::default()
      .rename("d/hl", "ext")
      .rmdir("d")
      .create("d", b"now_file")
      .at(4, 3);
    assert_no_op_rename_rmdir_refused(&mut g2, &bad4, 3, "Case 4: hardlink -> sibling hardlink");
  }

  /// Submits `inc` on `green` and replays its applied entry onto `replayed`, asserting acceptance
  /// at `version`.
  fn submit_and_replay(green: &mut Green, replayed: &mut Green, inc: &Increment, version: u64) {
    let (out, applied) = green.submit_resolved(inc);
    assert_eq!(out, Outcome::Accepted { version });
    replay_chain_entry(replayed, inc, &applied.unwrap(), version);
  }

  /// Verifies Case 3 (self-rename no-op preserving directory xattrs).
  fn assert_self_rename_rmdir_case() {
    let mut g3 = Green::new();
    let v1 = Ops::default()
      .mkdir("d")
      .xattr("d", "user.old", b"keep")
      .create("d/f", b"secret")
      .at(1, 0);
    assert_eq!(g3.submit(&v1), Outcome::Accepted { version: 1 });
    let bad3 = Ops::default()
      .rename("d/f", "d/f")
      .rmdir("d")
      .mkdir("d")
      .at(2, 1);
    assert_no_op_rename_rmdir_refused(&mut g3, &bad3, 1, "Case 3: self-rename no-op");
    assert_eq!(g3.xattr("d", "user.old"), Some(&b"keep"[..]));
    assert_eq!(g3.content_bytes("d/f"), Some(&b"secret"[..]));
  }

  /// Verifies sibling `replaced_by_rename` when a replaced hardlink is also the source of a no-op
  /// rename, and the positive control (real rename out of `d` + `rmdir` + `create`, with replay).
  fn assert_no_op_rename_sibling_and_positive_control() {
    let mut sib = Green::new();
    let mut sib_replay = Green::new();
    let sv1 = Ops::default()
      .create("anchor", b"a")
      .create("other", b"o")
      .at(1, 0);
    submit_and_replay(&mut sib, &mut sib_replay, &sv1, 1);
    let sv2 = Ops::default().link("b", "anchor").at(2, 1);
    submit_and_replay(&mut sib, &mut sib_replay, &sv2, 2);
    let sv3 = Ops::default()
      .rename("b", "anchor")
      .rename("other", "b")
      .at(3, 2);
    submit_and_replay(&mut sib, &mut sib_replay, &sv3, 3);
    assert_eq!(sib.content_bytes("b"), Some(&b"o"[..]));
    assert!(
      sib.hardlinks().all(|(p, _)| p != "b"),
      "b must not remain in hardlinks after replacement"
    );
    assert_eq!(sib.head_identity(), sib.head_identity_from_scratch());
    assert_eq!(sib_replay.head_identity(), sib.head_identity());

    let mut ctrl = Green::new();
    let mut ctrl_replay = Green::new();
    let cv1 = Ops::default().mkdir("d").create("d/f", b"moved").at(1, 0);
    submit_and_replay(&mut ctrl, &mut ctrl_replay, &cv1, 1);
    let cv2 = Ops::default()
      .rename("d/f", "out")
      .rmdir("d")
      .create("d", b"now_file")
      .at(2, 1);
    submit_and_replay(&mut ctrl, &mut ctrl_replay, &cv2, 2);
    assert_eq!(ctrl.content_bytes("d"), Some(&b"now_file"[..]));
    assert_eq!(ctrl.content_bytes("out"), Some(&b"moved"[..]));
    assert!(!ctrl.is_dir("d") && ctrl.content_bytes("d/f").is_none());
    assert_eq!(ctrl.head_identity(), ctrl.head_identity_from_scratch());
    assert_eq!(ctrl_replay.head_identity(), ctrl.head_identity());
  }

  /// Round-14 `R13-B1` (POSIX no-op renames must not clear `rmdir` children or suppress
  /// `replaced_by_rename`): Do submit same-file hardlink renames (`d/f -> hl`, `d/hl -> anchor`,
  /// `d/hl -> ext`), self-rename (`d/f -> d/f`), sibling no-op rename + replacement onto `b`, and a
  /// real rename control. Expect: every no-op rename + `rmdir` refuses `DeleteModify` on `"d"`, the
  /// replaced hardlink loses its hardlink entry cleanly, and the positive control accepts and replays
  /// byte-identically.
  #[test]
  fn round14_r13_b1_no_op_same_file_and_self_rename_never_clears_rmdir_children() {
    assert_same_file_hardlink_rename_rmdir_cases();
    assert_self_rename_rmdir_case();
    assert_no_op_rename_sibling_and_positive_control();
  }
}
