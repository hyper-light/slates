//! A file revision taken a window a step, its text never whole (goal 93, C1 (2); main's order of 2026-11-24 16:10:
//! the push intake keeping no whole text; r618: a long revision rebuilt into one buffer, its pending steps half the 57k
//! intake's time).
//!
//! **How.** Each step makes the text's next window ([`delta::Patching`]) from the revision's delta over its base, read
//! in ranges ([`delta::BaseRead`]): the null base; a revision the fork holds, its metadata block framed before its bytes
//! read through the content store's windows ([`ContentStore::run_at`]), the push's own earlier revisions among them,
//! kept by then; or, where a landed base's windows were let go, its text asked of the node's changeset store between
//! steps and brought back into the content store ([`super::super::held::bring_back_file`]), the answer let go in that
//! same step. The window made is hashed into the node's check and the text's identity, its metadata block read off its
//! front, and its bytes put through the store's streamed put. The base's identity is the text kept last's where it is
//! that one, else hashed a window a step. The last step checks the node and keeps the row: its block, its bytes' object
//! and its length, no text.
//!
//! **Bounded.** A step holds the window it makes and the window of the base it hashes: two windows, whatever the file
//! (`Intaken::most_text_held`). What it keeps between steps is fixed in size, and the metadata block (7.2's copy
//! metadata), charged to the push's admission. It replaces the push's cache of its own texts, the chain rebuild from
//! its own deltas and the text kept last for files ((b1), (b2)): every base a delta names is read from the fork's rows.

use std::ops::Range;

use slates_vcs::{ContentId, ContentStore, Writing};

use super::{Frame, Refused, Spares, Stage, Stepped, StoreAsk, Taker, log_of, to_u64};
use crate::delta::{self, BaseRead, Filled, Patching};
use crate::filerev::MARKER;
use crate::framing::Source;
use crate::index::Log;
use crate::node;
use crate::push::verify::Unverified;
use crate::{Admission, NULL_NODE, Node};

/// A file delta's base as a [`Patched`] reads it.
pub(super) enum FileBase {
  /// The null base: no bytes.
  Null,
  /// A revision the fork holds: its framing (the markers around its metadata block, and the block) and its bytes'
  /// object, read a window at a time.
  Stored {
    /// Its node.
    node: Node,
    /// `\1\n`, its block and `\1\n`, where it has a block; empty where it has none.
    framing: Vec<u8>,
    /// Its bytes' object.
    bytes: ContentId,
    /// Their length.
    bytes_len: u64,
    /// Whether every window of its block and bytes is held, so it reads as it is: false where its landing let a window
    /// go, so its framing (read through windows that stop at one let go) may be short and its bytes' length long by
    /// as much. Read only once brought back and made again ([`Taker::base_brought_back`]; main's 57k push hang,
    /// docs/bugs/2026-11-27-a-file-base-framed-without-its-let-go-block-was-asked-again-without-end.md).
    whole: bool,
  },
}

impl FileBase {
  /// The base `node` of file `path` as the fork holds it, marked not whole where a window of its block or bytes was let
  /// go ([`FileBase::Stored::whole`]); none where the fork holds no such revision.
  fn stored(taker: &Taker, store: &ContentStore, path: &[u8], node: Node) -> Option<FileBase> {
    if node == NULL_NODE {
      return Some(FileBase::Null);
    }
    let log = Log::File(path);
    let rev = taker.fork.rev(store, log, &node)?;
    let row = taker.fork.revision(store, log, rev)?;
    let mut block_missed = false;
    let framing = match row.block {
      Some(block) => {
        let mut framing = MARKER.to_vec();
        for window in store.windows(&block) {
          match window {
            Ok(window) => framing.extend_from_slice(&window),
            Err(_) => block_missed = true,
          }
        }
        framing.extend_from_slice(MARKER);
        framing
      }
      None => Vec::new(),
    };
    // The block whole where the framing read is its markers and every byte of it; the bytes whole where none of their
    // windows is away. A block read short leaves the bytes' length long by as much, which no read of them meets.
    let block_whole = row.block.is_none_or(|block| {
      store.len_of(&block).is_some_and(|len| {
        let marker = to_u64(MARKER.len());
        to_u64(framing.len()) == len.saturating_add(marker).saturating_add(marker)
      })
    });
    let bytes_len = row.len.checked_sub(to_u64(framing.len()))?;
    let whole = block_whole && !block_missed && store.holds_whole(&row.bytes);
    Some(FileBase::Stored {
      node,
      framing,
      bytes: row.bytes,
      bytes_len,
      whole,
    })
  }

  /// Its length.
  fn len(&self) -> u64 {
    match self {
      FileBase::Null => 0,
      FileBase::Stored {
        framing, bytes_len, ..
      } => to_u64(framing.len()).saturating_add(*bytes_len),
    }
  }

  /// Its node.
  fn node(&self) -> Node {
    match self {
      FileBase::Null => NULL_NODE,
      FileBase::Stored { node, .. } => *node,
    }
  }
}

/// A [`FileBase`] read through `store` ([`BaseRead`]).
struct Reader<'b> {
  /// The base.
  base: &'b FileBase,
  /// The content store holding its windows.
  store: &'b ContentStore,
}

impl BaseRead for Reader<'_> {
  fn len(&self) -> u64 {
    self.base.len()
  }

  fn read_into(&mut self, at: u64, n: usize, out: &mut Vec<u8>) -> Option<()> {
    let FileBase::Stored {
      framing,
      bytes,
      bytes_len,
      ..
    } = self.base
    else {
      return (n == 0).then_some(());
    };
    let before = out.len();
    let end = at.checked_add(to_u64(n))?;
    let framed = to_u64(framing.len());
    let mut at = at;
    if at < framed {
      let to = end.min(framed);
      out.extend_from_slice(framing.get(usize::try_from(at).ok()?..usize::try_from(to).ok()?)?);
      at = to;
    }
    while at < end {
      let offset = at.saturating_sub(framed);
      let Some(run) = self.store.run_at(bytes, *bytes_len, offset) else {
        out.truncate(before);
        return None;
      };
      let take = usize::try_from(end.saturating_sub(at)).ok()?.min(run.len());
      if take == 0 {
        out.truncate(before);
        return None;
      }
      out.extend_from_slice(run.get(..take)?);
      at = at.saturating_add(to_u64(take));
    }
    Some(())
  }
}

/// Where a file revision's text stands, read off its front as it is made: its metadata block, if any, then its bytes.
enum Framing {
  /// Its first bytes, too few yet to tell whether a block begins it.
  Undecided(Vec<u8>),
  /// Its block being read: `\1\n` and the block's bytes so far.
  Block(Vec<u8>),
  /// Its bytes, its framing read: `\1\n`, the block and `\1\n`, or nothing.
  Bytes(Vec<u8>),
}

/// A file revision being taken a window a step (module docs).
pub(super) struct Patched {
  /// Its file's path.
  path: Vec<u8>,
  /// Its node, first and second parents and link.
  meta: (Node, Node, Node, Node),
  /// Its group's revisions in the changegroup, and its place there: its delta read again each step.
  revisions: Range<usize>,
  /// Its place in its group.
  at: usize,
  /// Where its delta lies in the payload, past a whole's hunk.
  place: Range<u64>,
  /// Its base.
  base: FileBase,
  /// Its base's identity, once known; none for the null base.
  base_identity: Option<[u8; 32]>,
  /// Its base's identity being hashed, and how far.
  base_hash: Option<(blake3::Hasher, u64)>,
  /// The delta applied so far.
  patching: Patching,
  /// Whether its text is made to its end.
  made: bool,
  /// Its node's check.
  checking: node::Checking,
  /// Full-text BLAKE3 hasher, populated only when the revision has a `\x01\n` metadata block;
  /// metadata-free revisions reuse `ContentStore`'s `Writing` identity directly with zero double-hash.
  identity: Option<blake3::Hasher>,
  /// Its framing, read so far.
  framing: Framing,
  /// Its bytes being kept.
  writing: Option<Writing>,
  /// The stage after it.
  after: Stage,
  /// A landed base's bytes and block brought back for it ([`Taker::base_brought_back`]): let go again once it ends.
  brought: Vec<ContentId>,
  /// The times its base was asked of the store: once where its windows were let go, once more at most where they
  /// went again after it was brought back (main's once rule of 2026-11-27); a third is refused.
  asks: u32,
  /// Whether a later revision past the next one in this file group rests on this revision.
  based_later: bool,
  /// Whether this revision is the final consumer of `self.base` in this file group.
  last_on_base: bool,
  /// Whether this revision is the last in its file group.
  is_last_in_group: bool,
}

impl Taker {
  /// Begins taking file revision `revision` of `path` at `at` of `revisions` a window a step ([`Patched`]), its base read
  /// from the fork; passed over (true) where the push brought it or the fork holds it. Refused where its flags or parents
  /// are unknown, or its base is none the fork holds.
  pub(super) fn begin_patched(
    &mut self,
    (path, revision, place): (&[u8], &crate::changegroup::Revision<'_>, Range<u64>),
    (revisions, at, after): (&Range<usize>, usize, Stage),
    (based_later, last_on_base, is_last_in_group): (bool, bool, bool),
    (store, admission): (&ContentStore, &mut Admission),
  ) -> Result<bool, Refused> {
    let log = Log::File(path);
    if self.already_brought(log, revision.node, store, admission)? {
      return Ok(true);
    }
    self.check_known(log, revision, store)?;
    let base = FileBase::stored(self, store, path, revision.base).ok_or_else(|| {
      Unverified::UnknownDeltaBase {
        log: log_of(log),
        node: revision.node,
        base: revision.base,
      }
    })?;
    let base_identity = match (&base, &self.last_identity) {
      (FileBase::Null, _) => None,
      (_, Some((node, identity))) if *node == revision.base => Some(*identity),
      _ => None,
    };
    let base_hash = (!matches!(base, FileBase::Null) && base_identity.is_none())
      .then(|| (blake3::Hasher::new(), 0u64));
    // A whole is kept as its raw text (the store's contract, A-767 C1): its place past the one hunk it arrived in.
    let place = if revision.base == NULL_NODE {
      let start = delta::whole_text_start(revision.data).ok_or_else(|| Unverified::NotWhole {
        log: log_of(log),
        node: revision.node,
      })?;
      place.start.saturating_add(to_u64(start))..place.end
    } else {
      place
    };
    let len = delta::patched_len(base.len(), revision.data).map_err(|fault| Unverified::Delta {
      log: log_of(log),
      node: revision.node,
      fault,
    })?;
    if len > to_u64(store.window()) {
      self.intaken.spread = self.intaken.spread.saturating_add(1);
    }
    admission.charge(to_u64(path.len()))?;
    self.patched = Some(Patched {
      path: path.to_vec(),
      meta: (revision.node, revision.p1, revision.p2, revision.link),
      revisions: revisions.clone(),
      at,
      place,
      base,
      base_identity,
      base_hash,
      patching: Patching::default(),
      made: false,
      checking: node::Checking::new(&revision.node, &revision.p1, &revision.p2),
      identity: None,
      framing: Framing::Undecided(Vec::new()),
      writing: None,
      after,
      brought: Vec::new(),
      asks: 0,
      based_later,
      last_on_base,
      is_last_in_group,
    });
    Ok(false)
  }

  /// One step of the file revision being taken ([`Patched`]): its delta read again from `payload`, then its base's next
  /// window hashed where its identity is owed and its text's next window made and taken; after its last, its node
  /// checked and its row kept, and the stage moved on.
  pub(super) fn advance_patched<S: Source + ?Sized>(
    &mut self,
    (frame, payload): (&Frame, &S),
    store: &mut ContentStore,
    admission: &mut Admission,
  ) -> Result<Stepped, Refused> {
    let Some(patched) = self.patched.as_ref() else {
      return Ok(Stepped::More);
    };
    let (revisions, at) = (patched.revisions.clone(), patched.at);
    let revision = match frame.placed(payload, &revisions, at) {
      Ok(Some((revision, _))) => revision,
      Ok(None) => {
        return Err(
          Unverified::UnknownDeltaBase {
            log: log_of(Log::File(&patched.path)),
            node: patched.meta.0,
            base: patched.base.node(),
          }
          .into(),
        );
      }
      Err(wanted) => return Ok(Stepped::Wanted(wanted.range)),
    };
    if let Some(stepped) = self.base_brought_back(store)? {
      return Ok(stepped);
    }
    // A base whose windows were let go before any of it is read: restore directly from in-RAM
    // `last`/`cache` if resident (zero `Stepped::Store` readback), else ask the store first.
    if let Some(FileBase::Stored {
      node, whole: false, ..
    }) = self.patched.as_ref().map(|patched| &patched.base)
    {
      let node = *node;
      if !self.restore_base_from_ram_cache(node, store)? {
        return self.ask_base(node, admission);
      }
    }
    let window = store.window();
    let mut made = self.spares.take();
    made.clear();
    let mut hashed = self.spares.take();
    hashed.clear();
    let filled = self.patched_fill(revision.data, store, window, (&mut made, &mut hashed));
    let held = to_u64(made.len()).saturating_add(to_u64(hashed.len()));
    self.intaken.most_text_held = self.intaken.most_text_held.max(held);
    self.intaken.longest_step_bytes = self.intaken.longest_step_bytes.max(to_u64(made.len()));
    self.spares.give(hashed);
    let taken = self.patched_take(&made, store, admission);
    self.spares.give(made);
    taken?;
    match filled? {
      Some(Unread { node }) => self.ask_base(node, admission),
      None => self.patched_finish(store, admission),
    }
  }

  /// The base's next window hashed into its identity where it is owed, and the text's next window made into `made`.
  /// The base's node where its windows were let go, so it is asked of the store; refused as the delta is.
  fn patched_fill(
    &mut self,
    delta: &[u8],
    store: &ContentStore,
    window: usize,
    (made, hashed): (&mut Vec<u8>, &mut Vec<u8>),
  ) -> Result<Option<Unread>, Refused> {
    let Some(patched) = self.patched.as_mut() else {
      return Ok(None);
    };
    let base_len = patched.base.len();
    let mut reader = Reader {
      base: &patched.base,
      store,
    };
    if let Some((hasher, at)) = patched.base_hash.as_mut() {
      let n = usize::try_from(base_len.saturating_sub(*at))
        .unwrap_or(usize::MAX)
        .min(window);
      if reader.read_into(*at, n, hashed).is_none() {
        return Ok(Some(Unread {
          node: patched.base.node(),
        }));
      }
      hasher.update(hashed);
      *at = at.saturating_add(to_u64(n));
      if *at >= base_len {
        patched.base_identity = Some(*hasher.finalize().as_bytes());
        patched.base_hash = None;
      }
    }
    if !patched.made {
      let filled = patched
        .patching
        .fill((delta, &mut reader), window, made)
        .map_err(|fault| Unverified::Delta {
          log: log_of(Log::File(&patched.path)),
          node: patched.meta.0,
          fault,
        })?;
      match filled {
        Filled::More => {}
        Filled::Done => patched.made = true,
        Filled::Unread { .. } => {
          return Ok(Some(Unread {
            node: patched.base.node(),
          }));
        }
      }
    }
    Ok(None)
  }

  /// Takes `made`, the text's next bytes: hashed into the node's check and the identity, its framing read off its front,
  /// its bytes put through the store's streamed put; the block charged to `admission`.
  fn patched_take(
    &mut self,
    made: &[u8],
    store: &mut ContentStore,
    admission: &mut Admission,
  ) -> Result<(), Refused> {
    let Some(patched) = self.patched.as_mut() else {
      return Ok(());
    };
    patched.checking.update(made);
    let mut rest = made;
    loop {
      match &mut patched.framing {
        Framing::Undecided(head) => {
          let need = MARKER.len().saturating_sub(head.len());
          let (taken, after) = rest.split_at(need.min(rest.len()));
          head.extend_from_slice(taken);
          rest = after;
          if head.len() < MARKER.len() {
            return Ok(());
          }
          let head = core::mem::take(head);
          if head == MARKER {
            admission.charge(to_u64(head.len()))?;
            let mut hasher = blake3::Hasher::new();
            hasher.update(&head);
            patched.identity = Some(hasher);
            patched.framing = Framing::Block(head);
          } else {
            patched.framing = Framing::Bytes(Vec::new());
            put_bytes((&mut patched.writing, &mut self.spares), store, &head)?;
          }
        }
        Framing::Block(block) => {
          if let Some(hasher) = patched.identity.as_mut() {
            hasher.update(rest);
          }
          let searched_from = block.len().saturating_sub(1).max(MARKER.len());
          admission.charge(to_u64(rest.len()))?;
          block.extend_from_slice(rest);
          let found = block
            .get(searched_from..)
            .and_then(|tail| tail.windows(MARKER.len()).position(|bytes| bytes == MARKER));
          let Some(found) = found else {
            return Ok(());
          };
          let end = searched_from
            .saturating_add(found)
            .saturating_add(MARKER.len());
          let bytes = block.split_off(end);
          crate::filerev::split(block).map_err(|fault| Unverified::FileRevision {
            path: patched.path.clone(),
            node: patched.meta.0,
            fault,
          })?;
          let framing = core::mem::take(block);
          patched.framing = Framing::Bytes(framing);
          put_bytes((&mut patched.writing, &mut self.spares), store, &bytes)?;
          return Ok(());
        }
        Framing::Bytes(_) => {
          if let Some(hasher) = patched.identity.as_mut() {
            hasher.update(rest);
          }
          put_bytes((&mut patched.writing, &mut self.spares), store, rest)?;
          return Ok(());
        }
      }
    }
  }

  /// Restores a let-go file base directly into `store` from in-RAM `last`/`cache` when resident,
  /// avoiding `Stepped::Store` and `slates-store` `TextCache` population.
  fn restore_base_from_ram_cache(
    &mut self,
    base: Node,
    store: &mut ContentStore,
  ) -> Result<bool, Refused> {
    let Some(cached_len) = self.cached_base_text(&base).map(<[u8]>::len) else {
      return Ok(false);
    };
    let Some(path) = self.patched.as_ref().map(|patched| patched.path.clone()) else {
      return Ok(false);
    };
    let mut text = Vec::new();
    let _ = text.try_reserve_exact(cached_len);
    if let Some(bytes) = self.cached_base_text(&base) {
      text.extend_from_slice(bytes);
    } else {
      return Ok(false);
    }
    crate::push::held::bring_back_file((&self.fork, store), (&path, &base), &text)
      .map_err(|refused| Refused::Unindexed(super::Unindexed::from(refused)))?;
    let log = Log::File(&path);
    let row = self
      .fork
      .rev(store, log, &base)
      .and_then(|rev| self.fork.revision(store, log, rev));
    if let (Some(row), Some(patched)) = (row, self.patched.as_mut()) {
      patched.brought.push(row.bytes);
      patched.brought.extend(row.block);
    }
    let rebuilt = FileBase::stored(self, store, &path, base);
    if let (Some(rebuilt), Some(patched)) = (rebuilt, self.patched.as_mut()) {
      patched.base = rebuilt;
    }
    Ok(true)
  }

  /// Where the base was asked of the store and given: its text brought back into the content store, so its windows read
  /// again, and the answer let go; the step that asked otherwise waits (none where nothing was asked).
  fn base_brought_back(&mut self, store: &mut ContentStore) -> Result<Option<Stepped>, Refused> {
    let Some(patched) = self.patched.as_ref() else {
      return Ok(None);
    };
    let base = patched.base.node();
    let Some(asked) = self.asked.take() else {
      return Ok(None);
    };
    if asked.node != base || asked.path != patched.path {
      self.asked = Some(asked);
      return Ok(None);
    }
    if let Some(refused) = asked.refused {
      return Err(refused);
    }
    let Some(text) = asked.text else {
      self.asked = Some(asked);
      return Ok(Some(Stepped::Store));
    };
    self.intaken.base_store_reads = self.intaken.base_store_reads.saturating_add(1);
    self.intaken.most_text_held = self.intaken.most_text_held.max(to_u64(text.len()));
    let path = patched.path.clone();
    crate::push::held::bring_back_file((&self.fork, store), (&path, &base), &text)
      .map_err(|refused| Refused::Unindexed(super::Unindexed::from(refused)))?;
    self.spares.give(text);
    // Landed, its objects go again once this revision ends: a base brought back for one revision is no push's to keep.
    let log = Log::File(&path);
    let row = self
      .fork
      .rev(store, log, &base)
      .and_then(|rev| self.fork.revision(store, log, rev));
    if let (Some(row), Some(patched)) = (row, self.patched.as_mut()) {
      patched.brought.push(row.bytes);
      patched.brought.extend(row.block);
    }
    // Made again from the fork, its windows held now: the base taken at its revision's begin may have been framed
    // through windows that stopped at one let go, and reading it as it was failed at every step.
    let rebuilt = FileBase::stored(self, store, &path, base);
    if let (Some(rebuilt), Some(patched)) = (rebuilt, self.patched.as_mut()) {
      patched.base = rebuilt;
    }
    Ok(None)
  }

  /// Asks the store for base `node`'s text, its windows let go: the step taken again once it is given. Asked once, and
  /// once more at most where its windows went again after it was brought back (counted); a third ask is refused
  /// `UnknownDeltaBase`, since an ask made again without bound is the shape of the 57k push's hang.
  fn ask_base(&mut self, node: Node, admission: &Admission) -> Result<Stepped, Refused> {
    let Some(patched) = self.patched.as_mut() else {
      return Ok(Stepped::More);
    };
    patched.asks = patched.asks.saturating_add(1);
    if patched.asks > 2 {
      return Err(
        Unverified::UnknownDeltaBase {
          log: log_of(Log::File(&patched.path)),
          node: patched.meta.0,
          base: node,
        }
        .into(),
      );
    }
    if patched.asks > 1 {
      self.intaken.base_store_reasked = self.intaken.base_store_reasked.saturating_add(1);
    }
    let path = patched.path.clone();
    self.asked = Some(StoreAsk {
      want: Some(crate::render::Want::Rows {
        logs: vec![(path.clone(), vec![node])],
      }),
      path,
      node,
      most: admission.left(),
      text: None,
      refused: None,
    });
    Ok(Stepped::Store)
  }

  /// After the text's last window and the base's identity: its node checked, its bytes finished, and its row kept, the
  /// stage moved on; else another step.
  fn patched_finish(
    &mut self,
    store: &mut ContentStore,
    admission: &mut Admission,
  ) -> Result<Stepped, Refused> {
    let done = self
      .patched
      .as_ref()
      .is_some_and(|patched| patched.made && patched.base_hash.is_none());
    if !done {
      return Ok(Stepped::More);
    }
    let Some(patched) = self.patched.take() else {
      return Ok(Stepped::More);
    };
    let Patched {
      path,
      meta: (node, p1, p2, link),
      place,
      base,
      base_identity,
      patching,
      checking,
      identity,
      framing,
      writing,
      after,
      brought,
      based_later,
      last_on_base,
      is_last_in_group,
      ..
    } = patched;
    let base_node = base.node();
    let kept = self.patched_kept(
      (path, (node, p1, p2, link), place),
      (
        base_identity,
        patching,
        checking,
        identity,
        framing,
        writing,
      ),
      (store, admission),
    );
    let_go_brought(store, &brought);
    kept?;
    self.note_active_file_base(
      base_node,
      node,
      (based_later, last_on_base, is_last_in_group),
    );
    if last_on_base {
      self.cache.release(&base_node, &mut self.spares);
    }
    self.stage = after;
    Ok(Stepped::More)
  }

  /// [`Taker::patched_finish`]'s keep: its node checked, its bytes finished, its row kept.
  fn patched_kept(
    &mut self,
    (path, (node, p1, p2, link), place): (Vec<u8>, (Node, Node, Node, Node), Range<u64>),
    (base_identity, patching, checking, identity, framing, writing): Ending,
    (store, admission): (&mut ContentStore, &mut Admission),
  ) -> Result<(), Refused> {
    let log = Log::File(&path);
    // Taken out of the intake, the writer's windows are this step's to give back on any refusal.
    let give_back = |store: &mut ContentStore, writing: Option<Writing>| {
      if let Some(writing) = writing {
        store.abandon_object(writing);
      }
    };
    if let Err(fault) = checking.finish() {
      give_back(store, writing);
      return Err(
        Unverified::Node {
          log: log_of(log),
          node,
          fault,
        }
        .into(),
      );
    }
    let text = match framing {
      // A text shorter than a marker: its few bytes are the text, kept as a short one is.
      Framing::Undecided(head) => head,
      Framing::Block(_) => {
        give_back(store, writing);
        return Err(
          Unverified::FileRevision {
            path: path.clone(),
            node,
            fault: crate::filerev::Refusal::Unclosed,
          }
          .into(),
        );
      }
      Framing::Bytes(framing) => framing,
    };
    let kept = match writing {
      Some(mut writing) => match store.finish_object(&mut writing) {
        Ok(kept) => {
          self.spares.give(writing.take_buffer());
          Some(kept)
        }
        Err(refused) => {
          store.abandon_object(writing);
          return Err(Refused::Unindexed(super::Unindexed::from(refused)));
        }
      },
      None => None,
    };
    let revision = crate::changegroup::Revision {
      node,
      p1,
      p2,
      base: NULL_NODE,
      link,
      flags: 0,
      info: None,
      protocol_flags: 0,
      data: &[],
      sidedata: None,
    };
    let identity = match (identity, kept) {
      (Some(hasher), _) => *hasher.finalize().as_bytes(),
      (None, Some(kept)) => kept.0,
      (None, None) => *blake3::hash(&text).as_bytes(),
    };
    self.keep_taken(
      log,
      &revision,
      (text, base_identity, place),
      super::Streamed {
        kept,
        identity: Some(identity),
        len: Some(patching.made()),
        ..super::Streamed::default()
      },
      (store, admission),
    )
  }
}

/// What a file revision's last step keeps it by: its base's identity, the delta applied, its node's check, its identity's
/// hash, its framing and its bytes' object being put.
type Ending = (
  Option<[u8; 32]>,
  Patching,
  node::Checking,
  Option<blake3::Hasher>,
  Framing,
  Option<Writing>,
);

/// Lets go again the objects of a landed base brought back for one revision ([`Patched::brought`]).
fn let_go_brought(store: &mut ContentStore, brought: &[ContentId]) {
  for object in brought {
    store.let_go_object(object);
  }
}

/// A base whose windows were let go, by its node: asked of the store.
struct Unread {
  /// The base's node.
  node: Node,
}

/// Puts `bytes`, a file revision's bytes, through the store's streamed put, its object begun at the first over a buffer
/// the push let go ([`Spares`], given back once the object is kept: [`Taker::patched_kept`]). Until 2026-11-25 each
/// object began its window's buffer empty and grew it by doubling to the file's length, a file's text and more a
/// revision (bisected to 4885954fa: 14,007 B to 184,743 B a revision of a 160 KiB file; main's 57k push, 4.12 GB in
/// `put_window` under this put).
fn put_bytes(
  (writing, spares): (&mut Option<Writing>, &mut Spares),
  store: &mut ContentStore,
  bytes: &[u8],
) -> Result<(), Refused> {
  if bytes.is_empty() {
    return Ok(());
  }
  let writing = writing.get_or_insert_with(|| store.begin_object_reusing(None, spares.take()));
  store
    .put_window(writing, bytes)
    .map_err(|refused| Refused::Unindexed(super::Unindexed::from(refused)))
}

/// Gives back what a file revision being taken holds: its bytes' object being put.
pub(super) fn give_back(store: &mut ContentStore, patched: Patched) {
  if let Some(writing) = patched.writing {
    store.abandon_object(writing);
  }
  let_go_brought(store, &patched.brought);
}
