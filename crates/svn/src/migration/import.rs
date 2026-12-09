//! The import (A-628): a dump stream, read as its bytes arrive through A-593's reader, made into the repository's
//! revisions as `svnadmin load` makes them through `load-fs-vtable.c`, each record applied to a [`Transaction`] as FSFS
//! applies the call it makes:
//! - a revision record begins a transaction on the youngest revision (`new_revision_record`) and is committed when the
//!   next revision record or the stream's end comes (`close_revision`), with exactly the stream's revision properties;
//!   revision 0's properties are set into a repository that holds no revision but 0, as `close_revision` sets them;
//! - a UUID record names a repository that holds no revision but 0 (`uuid_record`);
//! - a node record's path is read through `svn_relpath_canonicalize` (`make_node_baton`); `change` makes no call of
//!   its own, `delete` deletes, `add` makes a node or copies (`maybe_add_with_history`), `replace` deletes then adds;
//! - a whole property section removes every property the node has, then sets each it lists (`remove_node_props`,
//!   `set_node_property`), a format-3 section deletes and sets what it names, and FSFS records a property change when a
//!   call was made (`tree.c` `fs_change_node_prop`); a text section sets the text whole or applies its delta to the
//!   node's text (`set_fulltext`, `apply_textdelta`), which FSFS records as a text change.
//!
//! Where `svnadmin load` renumbers or rewrites, the import keeps: a revision is the number the stream gives it, so a
//! stream continues the repository's history or is refused ([`MigrationRefusal::OutOfSequence`]); a UUID record naming
//! another repository than a non-empty one is refused ([`MigrationRefusal::ForeignRepository`]) rather than ignored;
//! properties are kept byte for byte, where `svnadmin load` validates `svn:` properties and rewrites `svn:mergeinfo`
//! into its canonical form by default, so the history is the one its source served. Every checksum the stream carries
//! is checked: a whole text's by the reader, a delta's base and result and a copy source's text here, SHA-1 as well as
//! MD5. Everything the import holds is charged to the repository's room as it arrives.
//!
//! **Texts it holds none of** (goal 93, P7 finding (2); main 01a20182's order of 2026-11-22 05:28). Each text goes into
//! its caller's sink ([`TextSink`], the seam a client's commit's drive writes through) a piece at a time as it is read
//! or a window at a time as its delta is applied: staged with its header's length where it has one, named (BLAKE3) and
//! its MD5 and SHA-1 checked as its bytes pass, sealed at its end, and named stored by its length in the revision it
//! makes. So the import never holds a text whole: a daemon's sink is the shard's content store, records standing alone
//! keep theirs in memory ([`super::Standalone`]). A delta whose base the same revision made reads it back from the sink.
//! The caller owns what the sink staged and sealed: a revision's sealed texts are its own once it commits, and every
//! staged and sealed text of an import refused part-way is the caller's to give back. Before, each whole text was read
//! into a buffer of its header's length and carried in its revision to the landing, which put it into the content store:
//! 26.2 MB of the system heap's churn for 26.2 MB of text, held until the revision landed.
//!
//! **Committed by its caller's step** (A-652 part 3). What the import changes in the repository it hands its caller as
//! a record of the commit step's (`crate::commit::record`), one at a time, and reads on only once the caller committed it
//! ([`Importing::Commit`]): a revision as made, the UUID, revision 0's properties. A caller that holds the records alone
//! commits each through [`Repository::commit_record`]; the server's owner commits each through its own step, which logs
//! the record before it applies it, so an imported revision is a commit like a client's (§4.17.4 item 3.5).

use super::MigrationRefusal;
use super::paths::{ROOT, absolute, canonical_relpath};
use super::records::{CloseStep, Closing, Facts, Properties, Repository, Transaction, node};
use crate::commit::drive::{StagedText, TextRefused, TextSink};
use crate::commit::record::Record;
use crate::dump::{
  Admission, CopyFrom, Digest, Digests, DumpError, Event, Md5, NodeAction, NodeHeader, Property,
  PropertySection, Read, Reader, RevisionHeader, Sha1, TextSection, Uuid, check_text,
};
use crate::index::{
  ContentIdentity, CopySource, NodeKind, PropertyList, Revision, Text, is_canonical,
};
use crate::svndiff::{SvndiffError, Window, apply};

/// What one call of [`Importer::import`] made of its buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Importing {
  /// The buffer ends inside the stream: the caller drops the first `consumed` bytes, then calls again with at least
  /// `needed` bytes from the new start, or with the stream's last bytes and `ended` set.
  NeedMore {
    /// The bytes, from the start of the buffer, the import is done with.
    consumed: usize,
    /// How many bytes from the new start it needs at least, never more than the admission.
    needed: usize,
  },
  /// A change made for the caller's step (the module documentation): the caller commits `record` to the repository,
  /// then drops the first `consumed` bytes and calls again. A revision, made on the youngest revision; the UUID; or
  /// revision 0's properties.
  Commit {
    /// The bytes, from the start of the buffer, the import is done with.
    consumed: usize,
    /// The record to commit.
    record: Box<Record>,
  },
  /// A delta text opened on a base the repository names but keeps elsewhere (C2 stage B part 2 (b): a text stored on a
  /// node's changeset store, which the records name by identity and length alone): the caller hands its bytes whole to
  /// [`Importer::supply_base`], then drops the first `consumed` bytes and calls again.
  Base {
    /// The bytes, from the start of the buffer, the import is done with.
    consumed: usize,
    /// The base text's identity.
    text: ContentIdentity,
  },
  /// The stream ended, and every record it made was handed to the caller.
  Done,
}

/// What the import does before it reads on, once its caller committed the record it handed over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pending {
  /// Begins the revision whose record closed the one committed: its number, and whether a property section follows.
  Begin {
    /// The revision's number.
    number: Revision,
    /// Whether its record carries a property section.
    properties: bool,
  },
  /// Ends: the stream's end closed the revision committed.
  End,
}

/// An import of one dump stream into one repository (the module documentation).
#[derive(Clone, Debug)]
pub struct Importer {
  /// The dump's reader.
  reader: Reader,
  /// The revision being read.
  revision: Option<OpenRevision>,
  /// The node record being read.
  node: Option<OpenNode>,
  /// The property section being read.
  properties: Option<OpenProperties>,
  /// The text being read.
  text: Option<OpenText>,
  /// The bytes held outside the repository and its transaction: the open revision's properties, section and text.
  in_flight: u64,
  /// The stream's refusal, once there is one: every later call answers it.
  refused: Option<MigrationRefusal>,
  /// What to do before reading on, once the caller committed the record handed over.
  pending: Option<Pending>,
  /// The revision whose record the import read last: the one it is reading, or about to begin, and still the one it
  /// refused there once refused.
  loading: Option<Revision>,
  /// Whether the stream has ended and every record it made been handed over.
  done: bool,
  /// The base of the delta text just opened, which the repository keeps elsewhere: asked of the caller before the import
  /// reads on ([`Importing::Base`]).
  wanted_base: Option<ContentIdentity>,
  /// Whether the stream may still name revisions the repository holds: true until the first revision it makes, so a
  /// stream resumes a cut-short import only from its start, never by revisions out of order.
  resumable: bool,
  /// The revision being closed a unit at a time, its slice spent at the last call (A-920 7b): stepped before anything
  /// else at the next; its record handed over once closed, and what [`Importer::pending`] holds done after.
  closing: Option<Box<Closing>>,
  /// A text section opened by [`Importer::apply_framed_event`] with deferred verification, awaiting
  /// [`Importer::admit_verified_text`].
  pending_text: Option<PendingText>,
}

/// Declared checksum and length expectations for an open deferred text awaiting
/// [`Importer::admit_verified_text`].
#[derive(Clone, Copy, Debug)]
struct PendingText {
  expected: (Option<Md5>, Option<Sha1>),
  /// Whole-text header length (`None` for deltas); enforced on admission.
  expected_length: Option<u64>,
}

/// How [`Importer::apply_framed_event_inner`] handles an [`Event::Node`] text section.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TextMode {
  /// Stream pieces or svndiff windows directly into the caller's [`TextSink`].
  Streaming,
  /// Validate node headers/base checksums only and await [`Importer::admit_verified_text`].
  Deferred,
}

/// A revision being read: its number, its properties and its transaction (none for revision 0).
#[derive(Clone, Debug)]
struct OpenRevision {
  /// Its number, as the stream gives it.
  number: Revision,
  /// Its properties as read.
  properties: Properties,
  /// Its transaction; revision 0 makes none (`new_revision_record`).
  transaction: Option<Transaction>,
  /// Whether the repository holds it already: an import resumed after a refusal (C2 stage C) reads it through without
  /// making anything, its revision properties held to the repository's.
  skipped: bool,
}

/// A node record being read: the path its sections change.
#[derive(Clone, Debug)]
struct OpenNode {
  /// Its absolute path.
  path: String,
}

/// Whose property section is being read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Owner {
  /// The revision record's.
  Revision,
  /// The node record's.
  Node,
}

/// A property section being read.
#[derive(Clone, Debug)]
struct OpenProperties {
  /// Whose section it is.
  owner: Owner,
  /// The list it makes: the node's own when the section is a change to it, else what it sets.
  list: Properties,
  /// The property calls it makes: one per property removed by a whole section, one per entry.
  calls: u64,
  /// The bytes its entries were charged.
  charged: u64,
}

/// How a text section carries its text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TextForm {
  /// Whole, in pieces.
  Whole,
  /// As svndiff windows against a base: the node's text, by identity, or the empty text when it has none.
  Delta {
    /// The base's identity.
    base: Option<ContentIdentity>,
  },
}

/// A text being read: its bytes in the caller's sink as they are made, never here (module docs, "Texts").
#[derive(Clone, Debug)]
struct OpenText {
  /// How the section carries it.
  form: TextForm,
  /// The digests its header names for the result.
  expected: (Option<Md5>, Option<Sha1>),
  /// The text in the caller's sink.
  staged: StagedText,
  /// A whole text's length, its section header's: a piece past it is refused `Corrupt`. None for a delta's result.
  length: Option<u64>,
  /// The bytes made so far.
  size: u64,
  /// The BLAKE3 of the bytes made so far: the text's identity at its end.
  namer: blake3::Hasher,
  /// The MD5 and SHA-1 of the bytes made so far, checked against the header's at its end.
  digests: Digests,
  /// A delta's base the import holds whole for its windows: one the caller supplied ([`Importing::Base`]), or one the
  /// same revision made, read back from the sink; none where the transaction or the repository holds the base, read
  /// from there a window at a time.
  base: Option<Vec<u8>>,
  /// The window being applied: its target bytes, put into the sink and cleared before the next.
  window: Vec<u8>,
}

impl Importer {
  /// An import that has read nothing, its reader within `admission`.
  pub fn new(admission: Admission) -> Self {
    Self {
      reader: Reader::new(admission),
      revision: None,
      node: None,
      properties: None,
      text: None,
      in_flight: 0,
      refused: None,
      pending: None,
      loading: None,
      done: false,
      wanted_base: None,
      resumable: true,
      closing: None,
      pending_text: None,
    }
  }

  /// Canonicalizes a dump's relative `Node-path` or `Node-copyfrom-path` into the index's absolute
  /// path form, returning `None` when the path is not valid UTF-8 or not canonical in FSFS.
  pub fn canonicalize_path(path: &[u8]) -> Option<String> {
    node_path(path).ok()
  }

  /// Whether the open revision is one the repository already holds (resuming a cut-short import).
  pub fn is_skipping(&self) -> bool {
    self.revision.as_ref().is_some_and(|open| open.skipped)
  }

  /// Latches `refusal` as the terminal stream refusal (matching [`Importer::import_within`]'s
  /// failure state) and returns it.
  pub fn record_refusal(&mut self, refusal: MigrationRefusal) -> MigrationRefusal {
    self.refused = Some(refusal.clone());
    self.revision = None;
    self.pending_text = None;
    refusal
  }

  /// Takes any pending delta base identity asked by a fallback non-deferred node.
  pub fn take_wanted_base(&mut self) -> Option<ContentIdentity> {
    self.wanted_base.take()
  }

  /// Steps an in-progress sliced revision close (`A-920 7b`), returning `Some(Importing::Commit)`
  /// once closed, `Some(Importing::NeedMore { consumed: 0, needed: 0 })` when `spent` fires mid-close,
  /// or `None` when no close is in progress.
  ///
  /// # Errors
  /// Any refusal from the index or latched earlier.
  pub fn step_closing(
    &mut self,
    repository: &Repository,
    spent: &mut dyn FnMut() -> bool,
  ) -> Result<Option<Importing>, MigrationRefusal> {
    if let Some(refusal) = &self.refused {
      return Err(refusal.clone());
    }
    let Some(closing) = self.closing.take() else {
      return Ok(None);
    };
    let stepped = self.close_some(repository, *closing, spent);
    self.latch(stepped).map(Some)
  }

  /// Runs any pending revision begin or stream end queued after the caller committed the previous
  /// record; returns `Ok(true)` when the stream is finished.
  ///
  /// # Errors
  /// Any refusal from beginning the next revision or latched earlier.
  pub fn advance_pending(&mut self, repository: &mut Repository) -> Result<bool, MigrationRefusal> {
    if let Some(refusal) = &self.refused {
      return Err(refusal.clone());
    }
    if self.done {
      return Ok(true);
    }
    let result = match self.pending.take() {
      Some(Pending::Begin { number, properties }) => self
        .begin_revision(repository, number, properties)
        .map(|()| false),
      Some(Pending::End) => {
        self.done = true;
        Ok(true)
      }
      None => Ok(false),
    };
    self.latch(result)
  }

  /// Applies one pre-framed dump [`Event`] from a caller-driven [`Reader::with_deferred_digests`],
  /// streaming any [`Event::Node`] text section directly into `texts`.
  ///
  /// # Errors
  /// Any refusal of [`MigrationRefusal`] for the event, latched on `self`.
  pub fn apply_framed_event(
    &mut self,
    (repository, texts): (&mut Repository, &dyn TextSink),
    event: Event<'_>,
    spent: &mut dyn FnMut() -> bool,
  ) -> Result<Option<Box<Record>>, MigrationRefusal> {
    self.apply_framed_event_inner((repository, texts), event, TextMode::Streaming, spent)
  }

  /// Applies one pre-framed dump [`Event`] whose [`Event::Node`] text section was verified off-shard:
  /// validates node action, kind, and delta-base checksums without staging into `texts` and opens
  /// the node for [`Importer::admit_verified_text`].
  ///
  /// # Errors
  /// Any refusal of [`MigrationRefusal`] for the event, latched on `self`.
  pub fn apply_framed_event_deferred(
    &mut self,
    (repository, texts): (&mut Repository, &dyn TextSink),
    event: Event<'_>,
    spent: &mut dyn FnMut() -> bool,
  ) -> Result<Option<Box<Record>>, MigrationRefusal> {
    self.apply_framed_event_inner((repository, texts), event, TextMode::Deferred, spent)
  }

  /// Shared implementation for [`Self::apply_framed_event`] and
  /// [`Self::apply_framed_event_deferred`].
  fn apply_framed_event_inner(
    &mut self,
    (repository, texts): (&mut Repository, &dyn TextSink),
    event: Event<'_>,
    mode: TextMode,
    spent: &mut dyn FnMut() -> bool,
  ) -> Result<Option<Box<Record>>, MigrationRefusal> {
    if let Some(refusal) = &self.refused {
      return Err(refusal.clone());
    }
    if self.done {
      return Ok(None);
    }
    if self.pending.is_some() || self.closing.is_some() {
      return Err(self.record_refusal(MigrationRefusal::Corrupt));
    }
    let result = match event {
      Event::Node(header) if mode == TextMode::Deferred => {
        self.apply_deferred_node(repository, &header)
      }
      other => self.take((repository, texts), other, spent),
    };
    self.latch(result).map(|record| record.map(Box::new))
  }

  /// Applies a deferred [`Event::Node`], refusing open property sections even on skipped revisions.
  fn apply_deferred_node(
    &mut self,
    repository: &mut Repository,
    header: &NodeHeader,
  ) -> Result<Option<Record>, MigrationRefusal> {
    if self.is_skipping() {
      return if self.properties.is_some() {
        Err(MigrationRefusal::Corrupt)
      } else {
        Ok(None)
      };
    }
    self.node_record_deferred(repository, header).map(|()| None)
  }

  /// Admits a pre-verified text `(identity, md5, sha1, size)` (already stored in the caller's
  /// content store) onto the open deferred node, checking `size` and `(md5, sha1)` against the node
  /// header's declared length and `Text-content-md5` / `Text-content-sha1` expectations before
  /// setting the node text.
  ///
  /// # Errors
  /// [`MigrationRefusal::ChecksumMismatch`] if the verified digests differ from the header's
  /// declared expectations, or [`MigrationRefusal::Corrupt`] if no deferred text section is open or
  /// the whole-text length disagrees with the header.
  pub fn admit_verified_text(
    &mut self,
    repository: &Repository,
    (identity, md5, sha1, size): (ContentIdentity, Md5, Sha1, u64),
  ) -> Result<(), MigrationRefusal> {
    if let Some(refusal) = &self.refused {
      return Err(refusal.clone());
    }
    let result = self.admit_verified_inner(repository, (identity, md5, sha1, size));
    self.latch(result)
  }

  /// Inner helper for [`Importer::admit_verified_text`].
  fn admit_verified_inner(
    &mut self,
    repository: &Repository,
    (identity, md5, sha1, size): (ContentIdentity, Md5, Sha1, u64),
  ) -> Result<(), MigrationRefusal> {
    if self.properties.is_some() {
      return Err(MigrationRefusal::Corrupt);
    }
    let pending = self.pending_text.take().ok_or(MigrationRefusal::Corrupt)?;
    if pending.expected_length.is_some_and(|len| size != len) {
      return Err(MigrationRefusal::Corrupt);
    }
    let node = self.node.as_ref().ok_or(MigrationRefusal::Corrupt)?;
    check_digests(
      pending.expected.0,
      pending.expected.1,
      (md5, sha1),
      |expected, actual| MigrationRefusal::ChecksumMismatch {
        path: node.path.clone(),
        expected,
        actual,
      },
    )?;
    let transaction = self
      .revision
      .as_mut()
      .and_then(|revision| revision.transaction.as_mut())
      .ok_or(MigrationRefusal::Corrupt)?;
    let text = Text {
      identity,
      md5,
      sha1,
      size,
    };
    transaction.set_text(repository, &node.path, text)
  }

  /// Finishes a caller-framed stream at EOF, closing any open revision cooperatively under `spent`.
  ///
  /// # Errors
  /// Any refusal from closing the final revision or latched earlier.
  pub fn finish_framed_stream(
    &mut self,
    repository: &Repository,
    spent: &mut dyn FnMut() -> bool,
  ) -> Result<Importing, MigrationRefusal> {
    if let Some(refusal) = &self.refused {
      return Err(refusal.clone());
    }
    if self.done {
      return Ok(Importing::Done);
    }
    if self.pending.is_some() || self.closing.is_some() {
      return Err(self.record_refusal(MigrationRefusal::Corrupt));
    }
    let result = self.close_at_end(repository, 0, spent);
    self.latch(result)
  }

  /// Latches `Err` onto `self.refused` and clears open revision state.
  fn latch<T>(&mut self, result: Result<T, MigrationRefusal>) -> Result<T, MigrationRefusal> {
    if let Err(refusal) = &result {
      self.refused = Some(refusal.clone());
      self.revision = None;
      self.pending_text = None;
    }
    result
  }

  /// Handles stream EOF (`Read::End`) with `offset` bytes consumed.
  fn close_at_end(
    &mut self,
    repository: &Repository,
    offset: usize,
    spent: &mut dyn FnMut() -> bool,
  ) -> Result<Importing, MigrationRefusal> {
    let closed = self.close_revision(repository, spent)?;
    if closed.is_some() || self.closing.is_some() {
      self.pending = Some(Pending::End);
    }
    if let Some(record) = closed {
      return Ok(commit(offset, record));
    }
    if self.closing.is_some() {
      return Ok(Importing::NeedMore {
        consumed: offset,
        needed: 0,
      });
    }
    self.done = true;
    Ok(Importing::Done)
  }

  /// Whether a revision is being closed a unit at a time ([`Importer::import_within`] stopped in its close, A-920 7b).
  pub fn closing(&self) -> bool {
    self.closing.is_some()
  }

  /// Hands the import the base `bytes` of the open delta text it asked for ([`Importing::Base`]), charged as the text's
  /// own bytes are.
  ///
  /// # Errors
  /// [`MigrationRefusal::Corrupt`] where no open text asked for `text`, or `bytes` are not its identity's; the room's
  /// refusal past it.
  pub fn supply_base(
    &mut self,
    repository: &Repository,
    text: &ContentIdentity,
    bytes: Vec<u8>,
  ) -> Result<(), MigrationRefusal> {
    let asked = matches!(
      self.text.as_ref().map(|open| open.form),
      Some(TextForm::Delta { base: Some(base) }) if base == *text
    );
    if !asked || *blake3::hash(&bytes).as_bytes() != *text {
      return Err(MigrationRefusal::Corrupt);
    }
    self.charge(repository, bytes.len())?;
    let open = self.text.as_mut().ok_or(MigrationRefusal::Corrupt)?;
    open.base = Some(bytes);
    Ok(())
  }

  /// The bytes the import holds outside the repository: the open revision's properties, section and text, and what its
  /// transaction holds that the repository does not. What a caller charges between its calls.
  pub fn holding(&self) -> u64 {
    let pending = self
      .revision
      .as_ref()
      .and_then(|revision| revision.transaction.as_ref())
      .map_or(0, Transaction::pending_bytes);
    self.in_flight.saturating_add(pending)
  }

  /// The revision the import is reading, or is about to begin, and once refused the one it refused there: what a
  /// refusal names. None before the stream's first revision record.
  pub fn loading(&self) -> Option<Revision> {
    self.loading
  }

  /// Reads on from the start of `buffer` (the bytes the last call did not consume, then any received since) against
  /// `repository`, handing over each record it makes ([`Importing::Commit`]: a revision once the next one or the
  /// stream's end comes), each text it reads or makes put into `texts` as its bytes pass (module docs, "Texts");
  /// `ended` says `buffer` holds the stream's last bytes.
  ///
  /// # Errors
  /// Every refusal of [`MigrationRefusal`] the stream meets. The records committed before it stay; the revision being
  /// read is dropped whole; every later call answers the same refusal.
  pub fn import(
    &mut self,
    repository: &mut Repository,
    texts: &dyn TextSink,
    buffer: &[u8],
    ended: bool,
  ) -> Result<Importing, MigrationRefusal> {
    self.import_within((repository, texts), (buffer, ended), &mut || false)
  }

  /// [`Importer::import`], stopping after any whole event once `spent` says the caller's slice is spent, at least one
  /// event a call (A-920 7a: a call took every event of its buffer, a copy slice of 68 KB, 3.9-5.3 ms debug, since a
  /// dump's parse costs far more than its bytes' copy): then it answers [`Importing::NeedMore`] with the bytes done
  /// with and none more needed, so the caller drops them and calls again with what remains.
  ///
  /// # Errors
  /// As [`Importer::import`].
  pub fn import_within(
    &mut self,
    (repository, texts): (&mut Repository, &dyn TextSink),
    (buffer, ended): (&[u8], bool),
    spent: &mut dyn FnMut() -> bool,
  ) -> Result<Importing, MigrationRefusal> {
    if let Some(refusal) = &self.refused {
      return Err(refusal.clone());
    }
    if self.done {
      return Ok(Importing::Done);
    }
    let result = self.run((repository, texts), (buffer, ended), spent);
    if let Err(refusal) = &result {
      self.refused = Some(refusal.clone());
      self.revision = None;
    }
    result
  }

  /// Does what was pending once the caller committed, then takes events until a record is made, more bytes are needed
  /// or the stream ends.
  fn run(
    &mut self,
    (repository, texts): (&mut Repository, &dyn TextSink),
    (buffer, ended): (&[u8], bool),
    spent: &mut dyn FnMut() -> bool,
  ) -> Result<Importing, MigrationRefusal> {
    if let Some(closing) = self.closing.take() {
      return self.close_some(repository, *closing, spent);
    }
    match self.pending.take() {
      Some(Pending::Begin { number, properties }) => {
        self.begin_revision(repository, number, properties)?;
      }
      Some(Pending::End) => {
        self.done = true;
        return Ok(Importing::Done);
      }
      None => {}
    }
    let mut offset = 0usize;
    loop {
      let rest = buffer.get(offset..).unwrap_or_default();
      match self
        .reader
        .read(rest, ended)
        .map_err(MigrationRefusal::Stream)?
      {
        Read::Event { event, consumed } => {
          let made = self.take((repository, texts), event, spent)?;
          offset = offset
            .checked_add(consumed)
            .ok_or(MigrationRefusal::Corrupt)?;
          if let Some(record) = made {
            return Ok(commit(offset, record));
          }
          // A revision's close stopped with the slice spent: stepped on at the next call (A-920 7b).
          if self.closing.is_some() {
            return Ok(Importing::NeedMore {
              consumed: offset,
              needed: 0,
            });
          }
          if let Some(text) = self.wanted_base.take() {
            return Ok(Importing::Base {
              consumed: offset,
              text,
            });
          }
          // The caller's slice spent after a whole event: what is done with dropped, the rest read at the next call.
          if spent() {
            return Ok(Importing::NeedMore {
              consumed: offset,
              needed: 0,
            });
          }
        }
        Read::NeedMore { consumed, needed } => {
          let consumed = offset
            .checked_add(consumed)
            .ok_or(MigrationRefusal::Corrupt)?;
          return Ok(Importing::NeedMore { consumed, needed });
        }
        Read::End => return self.close_at_end(repository, offset, spent),
      }
    }
  }

  /// Applies one event: the record it makes for the caller to commit, if it makes one.
  fn take(
    &mut self,
    (repository, texts): (&mut Repository, &dyn TextSink),
    event: Event<'_>,
    spent: &mut dyn FnMut() -> bool,
  ) -> Result<Option<Record>, MigrationRefusal> {
    let unmade = |done: Result<(), MigrationRefusal>| done.map(|()| None);
    // A revision the repository holds already is read through: its nodes, their sections and texts make nothing.
    let skipping = self.revision.as_ref().is_some_and(|open| open.skipped);
    if skipping {
      match event {
        Event::Node(_) | Event::Text(_) | Event::Window(_) | Event::TextEnd | Event::Delta(_) => {
          return Ok(None);
        }
        Event::Property(_) | Event::PropertiesEnd if self.properties.is_none() => return Ok(None),
        _ => {}
      }
    }
    match event {
      Event::Format(_) | Event::Delta(_) => Ok(None),
      Event::Uuid(uuid) => uuid_record(repository, uuid),
      Event::Revision(header) => self.revision_record(repository, &header, spent),
      Event::Node(header) => unmade(self.node_record((repository, texts), &header)),
      Event::Property(property) => unmade(self.property(repository, property)),
      Event::PropertiesEnd => unmade(self.properties_end(repository)),
      Event::Text(bytes) => unmade(self.text_piece(texts, bytes)),
      Event::Window(window) => unmade(self.window((repository, texts), &window)),
      Event::TextEnd => unmade(self.text_end((repository, texts))),
    }
  }

  /// A revision record: the open revision closed and handed over, this one begun once the caller committed it;
  /// begun now when none was open.
  fn revision_record(
    &mut self,
    repository: &mut Repository,
    header: &RevisionHeader,
    spent: &mut dyn FnMut() -> bool,
  ) -> Result<Option<Record>, MigrationRefusal> {
    let properties = header.properties.is_some();
    let closed = self.close_revision(repository, spent)?;
    self.loading = Some(header.number);
    if closed.is_some() || self.closing.is_some() {
      self.pending = Some(Pending::Begin {
        number: header.number,
        properties,
      });
      return Ok(closed);
    }
    self.begin_revision(repository, header.number, properties)?;
    Ok(None)
  }

  /// Begins revision `number` if it continues the history, a transaction on the youngest revision for any but
  /// revision 0, and opens its property section when `properties` says it has one.
  fn begin_revision(
    &mut self,
    repository: &mut Repository,
    number: Revision,
    properties: bool,
  ) -> Result<(), MigrationRefusal> {
    let youngest = repository.youngest();
    let expected = youngest.checked_add(1).ok_or(MigrationRefusal::Corrupt)?;
    let continues = number == expected || (number == 0 && youngest == 0);
    // A revision the repository holds already: the stream resumes an import a refusal cut short (C2 stage C, a batch
    // is atomic), read through as long as each such revision's properties are the repository's.
    let skipped = !continues && number <= youngest && self.resumable;
    if !continues && !skipped {
      return Err(MigrationRefusal::OutOfSequence {
        expected,
        found: number,
      });
    }
    let transaction = if number == 0 || skipped {
      None
    } else {
      Some(repository.begin()?)
    };
    self.revision = Some(OpenRevision {
      number,
      properties: Properties::new(),
      transaction,
      skipped,
    });
    if properties {
      self.properties = Some(OpenProperties {
        owner: Owner::Revision,
        list: Properties::new(),
        calls: 0,
        charged: 0,
      });
    }
    Ok(())
  }

  /// Whether a property, streaming-text, or deferred-text section is still open on the current node.
  const fn has_open_section(&self) -> bool {
    self.pending_text.is_some() || self.properties.is_some() || self.text.is_some()
  }

  /// Closes the open revision: its record for the caller to commit, a revision made on the youngest revision or
  /// revision 0's properties.
  fn close_revision(
    &mut self,
    repository: &Repository,
    spent: &mut dyn FnMut() -> bool,
  ) -> Result<Option<Record>, MigrationRefusal> {
    if self.has_open_section() {
      return Err(MigrationRefusal::Corrupt);
    }
    self.node = None;
    let Some(open) = self.revision.take() else {
      return Ok(None);
    };
    self.in_flight = 0;
    if open.skipped {
      // Held already: the same revision as the repository's, by its properties, or a stream that does not resume it.
      if repository.revision_properties(open.number) != Some(&open.properties) {
        return Err(MigrationRefusal::OutOfSequence {
          expected: repository.youngest().saturating_add(1),
          found: open.number,
        });
      }
      self.resumable = open.number < repository.youngest();
      return Ok(None);
    }
    self.resumable = false;
    match open.transaction {
      None => Ok(Some(Record::RevisionProperties {
        revision: open.number,
        properties: open.properties,
      })),
      Some(transaction) => {
        let closing = repository.close_begin(transaction, open.properties);
        match repository.close_step(closing, spent)? {
          CloseStep::Closed(revision) => Ok(Some(Record::Revision(*revision))),
          CloseStep::More(more) => {
            self.closing = Some(more);
            Ok(None)
          }
        }
      }
    }
  }

  /// A step of the revision `closing` (A-920 7b), a unit at least, until `spent`: its record handed over once closed,
  /// what [`Importer::pending`] holds done at the next call; otherwise the call ends with none of the buffer done with
  /// and none more needed.
  fn close_some(
    &mut self,
    repository: &Repository,
    closing: Closing,
    spent: &mut dyn FnMut() -> bool,
  ) -> Result<Importing, MigrationRefusal> {
    match repository.close_step(closing, spent)? {
      CloseStep::Closed(revision) => Ok(commit(0, Record::Revision(*revision))),
      CloseStep::More(more) => {
        self.closing = Some(more);
        Ok(Importing::NeedMore {
          consumed: 0,
          needed: 0,
        })
      }
    }
  }

  /// A node record: its action applied to the transaction, and its sections opened.
  fn node_record(
    &mut self,
    (repository, texts): (&mut Repository, &dyn TextSink),
    header: &NodeHeader,
  ) -> Result<(), MigrationRefusal> {
    let Some((path, facts)) = self.open_node_action(repository, header)? else {
      return Ok(());
    };
    if let Some(section) = header.text {
      self.open_streaming_text((repository, texts), (&path, facts, section))?;
    }
    self.node = Some(OpenNode { path });
    Ok(())
  }

  /// A node record whose text section was pre-framed for deferred parallel verification: applies
  /// the node action, opens its property section, verifies node kind and delta-base checksums, and
  /// queues [`PendingText`] for [`Importer::admit_verified_text`].
  fn node_record_deferred(
    &mut self,
    repository: &mut Repository,
    header: &NodeHeader,
  ) -> Result<(), MigrationRefusal> {
    let Some((path, facts)) = self.open_node_action(repository, header)? else {
      return Ok(());
    };
    if let Some(section) = header.text {
      check_text_form(&path, facts, section)?;
      self.pending_text = Some(PendingText {
        expected: (section.md5, section.sha1),
        expected_length: section.delta.is_none().then_some(section.length),
      });
    }
    self.node = Some(OpenNode { path });
    Ok(())
  }

  /// Shared node opening for [`Self::node_record`] and [`Self::node_record_deferred`]: verifies no
  /// previous section remains open, applies the node action, and opens its property section when
  /// present.
  fn open_node_action(
    &mut self,
    repository: &Repository,
    header: &NodeHeader,
  ) -> Result<Option<(String, Facts)>, MigrationRefusal> {
    if self.has_open_section() {
      return Err(MigrationRefusal::Corrupt);
    }
    self.node = None;
    let path = node_path(&header.path)?;
    let transaction = self
      .revision
      .as_mut()
      .and_then(|open| open.transaction.as_mut())
      .ok_or(MigrationRefusal::Corrupt)?;
    let Some(facts) = apply_action(repository, transaction, &path, header)? else {
      return Ok(None);
    };
    if let Some(section) = header.properties {
      self.properties = Some(open_node_properties(
        repository,
        transaction,
        facts,
        section,
      )?);
    }
    Ok(Some((path, facts)))
  }

  /// Opens a streaming text section on `texts` for [`Self::node_record`].
  fn open_streaming_text(
    &mut self,
    (repository, texts): (&Repository, &dyn TextSink),
    (path, facts, section): (&str, Facts, TextSection),
  ) -> Result<(), MigrationRefusal> {
    // A whole text staged with its header's length, so the sink sizes what holds it once.
    let length = section.delta.is_none().then_some(section.length);
    let staged = texts
      .stage(length)
      .map_err(|refused| text_refused(refused, length.unwrap_or(0)))?;
    let mut open = open_text(path, facts, section, (staged, length))?;
    let transaction = self
      .revision
      .as_ref()
      .and_then(|rev| rev.transaction.as_ref())
      .ok_or(MigrationRefusal::Corrupt)?;
    if let TextForm::Delta {
      base: Some(identity),
    } = open.form
      && transaction.content(repository, &identity).is_none()
    {
      // A base the same revision made is read back from the sink, held whole for its windows and charged as a
      // supplied base is; one the records name but keep elsewhere is asked of the caller before a window reads it.
      if let Some(made) = texts.sealed(&identity) {
        let made = made.into_owned();
        self.charge(repository, made.len())?;
        open.base = Some(made);
      } else if repository.stored_len(&identity).is_some() {
        self.wanted_base = Some(identity);
      }
    }
    self.text = Some(open);
    Ok(())
  }

  /// One entry of the open property section.
  fn property(
    &mut self,
    repository: &Repository,
    property: Property<'_>,
  ) -> Result<(), MigrationRefusal> {
    let bytes = match property {
      Property::Set { name, value } => name.len().saturating_add(value.len()),
      Property::Delete { name } => name.len(),
    };
    let charged = self.charge(repository, bytes)?;
    let open = self.properties.as_mut().ok_or(MigrationRefusal::Corrupt)?;
    match property {
      Property::Set { name, value } => {
        open.list.insert(name.to_vec(), value.to_vec());
      }
      Property::Delete { name } => {
        open.list.remove(name);
      }
    }
    open.calls = open.calls.saturating_add(1);
    open.charged = open.charged.saturating_add(charged);
    Ok(())
  }

  /// The end of the open property section: the revision's properties kept, or the node's list set when the section
  /// made a call.
  fn properties_end(&mut self, repository: &Repository) -> Result<(), MigrationRefusal> {
    let open = self.properties.take().ok_or(MigrationRefusal::Corrupt)?;
    let revision = self.revision.as_mut().ok_or(MigrationRefusal::Corrupt)?;
    if open.owner == Owner::Revision {
      revision.properties = open.list;
      return Ok(());
    }
    let node = self.node.as_ref().ok_or(MigrationRefusal::Corrupt)?;
    let transaction = revision
      .transaction
      .as_mut()
      .ok_or(MigrationRefusal::Corrupt)?;
    if open.calls > 0 {
      transaction.set_properties(repository, &node.path, &open.list)?;
    }
    self.in_flight = self.in_flight.saturating_sub(open.charged);
    Ok(())
  }

  /// A piece of a whole text, named and digested as it passes and put into the sink (module docs, "Texts"); a piece past
  /// the header's length is refused `Corrupt`.
  fn text_piece(&mut self, texts: &dyn TextSink, bytes: &[u8]) -> Result<(), MigrationRefusal> {
    let open = self.text.as_mut().ok_or(MigrationRefusal::Corrupt)?;
    let after = u64::try_from(bytes.len())
      .ok()
      .and_then(|len| open.size.checked_add(len))
      .ok_or(MigrationRefusal::Corrupt)?;
    if open.length.is_some_and(|length| after > length) {
      return Err(MigrationRefusal::Corrupt);
    }
    open.made(texts, bytes, after)
  }

  /// One window of a text delta, applied to the base's bytes in its source view, its target put into the sink.
  fn window(
    &mut self,
    (repository, texts): (&Repository, &dyn TextSink),
    window: &Window,
  ) -> Result<(), MigrationRefusal> {
    let open = self.text.as_mut().ok_or(MigrationRefusal::Corrupt)?;
    let transaction = self
      .revision
      .as_ref()
      .and_then(|revision| revision.transaction.as_ref())
      .ok_or(MigrationRefusal::Corrupt)?;
    let base: std::borrow::Cow<'_, [u8]> = match (open.form, open.base.as_deref()) {
      (TextForm::Delta { base: Some(_) }, Some(supplied)) => std::borrow::Cow::Borrowed(supplied),
      (
        TextForm::Delta {
          base: Some(identity),
        },
        None,
      ) => transaction
        .content(repository, &identity)
        .ok_or(MigrationRefusal::Corrupt)?,
      (TextForm::Delta { base: None }, _) => std::borrow::Cow::Borrowed(&[]),
      (TextForm::Whole, _) => return Err(MigrationRefusal::Corrupt),
    };
    let view = source_view(&base, window.source_offset, window.source_len)
      .ok_or(MigrationRefusal::Delta(SvndiffError::SourceShort))?;
    open.window.clear();
    apply(window, view, &mut open.window).map_err(MigrationRefusal::Delta)?;
    let target = std::mem::take(&mut open.window);
    let after = u64::try_from(target.len())
      .ok()
      .and_then(|len| open.size.checked_add(len))
      .ok_or(MigrationRefusal::Corrupt)?;
    let made = open.made(texts, &target, after);
    open.window = target;
    made
  }

  /// The end of a text: its digests checked against its header's, the text sealed in the sink under its identity and
  /// set on the node, named stored by its length.
  fn text_end(
    &mut self,
    (repository, texts): (&Repository, &dyn TextSink),
  ) -> Result<(), MigrationRefusal> {
    let open = self.text.take().ok_or(MigrationRefusal::Corrupt)?;
    let node = self.node.as_ref().ok_or(MigrationRefusal::Corrupt)?;
    let digests = open.digests.finish().map_err(MigrationRefusal::Stream)?;
    let (md5, sha1) = open.expected;
    check_digests(md5, sha1, digests, |expected, actual| {
      MigrationRefusal::ChecksumMismatch {
        path: node.path.clone(),
        expected,
        actual,
      }
    })?;
    let identity = *open.namer.finalize().as_bytes();
    texts
      .seal(open.staged, identity)
      .map_err(|refused| text_refused(refused, open.size))?;
    let transaction = self
      .revision
      .as_mut()
      .and_then(|revision| revision.transaction.as_mut())
      .ok_or(MigrationRefusal::Corrupt)?;
    let (md5, sha1) = digests;
    let text = Text {
      identity,
      md5,
      sha1,
      size: open.size,
    };
    transaction.set_text(repository, &node.path, text)
  }

  /// Charges `bytes` more to the repository's room, refused when the repository, its transaction and what the import
  /// holds would pass it; answers the bytes charged.
  fn charge(&mut self, repository: &Repository, bytes: usize) -> Result<u64, MigrationRefusal> {
    let bytes = u64::try_from(bytes).map_err(|_| MigrationRefusal::Corrupt)?;
    let in_flight = self
      .in_flight
      .checked_add(bytes)
      .ok_or(MigrationRefusal::Corrupt)?;
    let pending = self
      .revision
      .as_ref()
      .and_then(|revision| revision.transaction.as_ref())
      .map_or(0, Transaction::pending_bytes);
    let needed = repository
      .held()
      .checked_add(pending)
      .and_then(|held| held.checked_add(in_flight))
      .ok_or(MigrationRefusal::Corrupt)?;
    let room = repository.room().bytes;
    if needed > room {
      return Err(MigrationRefusal::Room { needed, room });
    }
    self.in_flight = in_flight;
    Ok(bytes)
  }
}

/// A UUID record: the repository named by it when it holds no revision but 0 (`uuid_record`), the record handed over
/// where the name changes; refused when it names another repository than one that holds history.
fn uuid_record(repository: &Repository, uuid: Uuid) -> Result<Option<Record>, MigrationRefusal> {
  if repository.uuid() == uuid {
    return Ok(None);
  }
  if repository.youngest() == 0 {
    return Ok(Some(Record::Uuid(uuid)));
  }
  Err(MigrationRefusal::ForeignRepository {
    repository: repository.uuid(),
    stream: uuid,
  })
}

/// The answer that hands `record` over, the first `consumed` bytes done with.
fn commit(consumed: usize, record: Record) -> Importing {
  Importing::Commit {
    consumed,
    record: Box::new(record),
  }
}

/// Applies a node record's action to the transaction and answers the node the record leaves at its path, or none
/// for a deletion.
fn apply_action(
  repository: &Repository,
  transaction: &mut Transaction,
  path: &str,
  header: &NodeHeader,
) -> Result<Option<Facts>, MigrationRefusal> {
  match header.action {
    NodeAction::Change => {
      let facts = present(repository, transaction, path)?;
      check_kind(header.kind, facts.kind, path)?;
      transaction.modify(path, facts);
      Ok(Some(facts))
    }
    NodeAction::Delete => {
      let facts = deletable(repository, transaction, path)?;
      check_kind(header.kind, facts.kind, path)?;
      transaction.delete(path, facts);
      Ok(None)
    }
    NodeAction::Add => add(repository, transaction, path, header).map(Some),
    NodeAction::Replace => {
      let facts = deletable(repository, transaction, path)?;
      transaction.delete(path, facts);
      add(repository, transaction, path, header).map(Some)
    }
  }
}

/// The node at `path` in the transaction, refused where the path is absent.
fn present(
  repository: &Repository,
  transaction: &Transaction,
  path: &str,
) -> Result<Facts, MigrationRefusal> {
  transaction
    .lookup(repository, path)?
    .ok_or_else(|| MigrationRefusal::NotFound {
      revision: None,
      path: path.to_owned(),
    })
}

/// The node at `path`, which a deletion or a replacement removes: refused at the root or where the path is absent.
fn deletable(
  repository: &Repository,
  transaction: &Transaction,
  path: &str,
) -> Result<Facts, MigrationRefusal> {
  if path == ROOT {
    return Err(MigrationRefusal::RootChange);
  }
  present(repository, transaction, path)
}

/// An addition: a new node of the record's kind or a copy, at an absent path whose directory stands.
fn add(
  repository: &Repository,
  transaction: &mut Transaction,
  path: &str,
  header: &NodeHeader,
) -> Result<Facts, MigrationRefusal> {
  if path == ROOT {
    return Err(MigrationRefusal::RootChange);
  }
  let kind = header.kind.ok_or(MigrationRefusal::Corrupt)?;
  let directory = parent(path);
  if present(repository, transaction, directory)?.kind != NodeKind::Directory {
    return Err(MigrationRefusal::NotDirectory {
      path: directory.to_owned(),
    });
  }
  if transaction.lookup(repository, path)?.is_some() {
    return Err(MigrationRefusal::AlreadyExists {
      path: path.to_owned(),
    });
  }
  let source = match &header.copy_from {
    Some(copy) => Some(copy_source(repository, transaction, path, kind, copy)?),
    None => None,
  };
  transaction.add(path, kind, source);
  present(repository, transaction, path)
}

/// A copy's source: in a revision before the transaction's, present there, of the record's kind, its text the one
/// the record's checksums name (`maybe_add_with_history`).
fn copy_source(
  repository: &Repository,
  transaction: &Transaction,
  path: &str,
  kind: NodeKind,
  copy: &CopyFrom,
) -> Result<(CopySource, Facts), MigrationRefusal> {
  let source = node_path(&copy.path)?;
  if copy.revision > transaction.base() {
    return Err(MigrationRefusal::CopyFromFuture {
      revision: copy.revision,
    });
  }
  let facts =
    node(repository, &source, copy.revision)?.ok_or_else(|| MigrationRefusal::NotFound {
      revision: Some(copy.revision),
      path: source.clone(),
    })?;
  check_kind(Some(kind), facts.kind, path)?;
  check_digests(
    copy.md5,
    copy.sha1,
    text_digests(facts.text)?,
    |expected, actual| MigrationRefusal::CopySourceChecksumMismatch {
      path: path.to_owned(),
      expected,
      actual,
    },
  )?;
  let source = CopySource {
    path: source,
    revision: copy.revision,
  };
  Ok((source, facts))
}

/// Opens a node's property section from its existing property list `facts`.
fn open_node_properties(
  repository: &Repository,
  transaction: &Transaction,
  facts: Facts,
  section: PropertySection,
) -> Result<OpenProperties, MigrationRefusal> {
  let before = list_of(repository, transaction, facts)?;
  let (list, calls) = if section.delta {
    (before, 0)
  } else {
    let count = u64::try_from(before.len()).map_err(|_| MigrationRefusal::Corrupt)?;
    (Properties::new(), count)
  };
  Ok(OpenProperties {
    owner: Owner::Node,
    list,
    calls,
    charged: 0,
  })
}

/// Validates that `section` may open on `facts` (must be a file, and for a delta its base digests
/// must match `facts.text`) and answers its [`TextForm`].
fn check_text_form(
  path: &str,
  facts: Facts,
  section: TextSection,
) -> Result<TextForm, MigrationRefusal> {
  if facts.kind != NodeKind::File {
    return Err(MigrationRefusal::KindMismatch {
      path: path.to_owned(),
    });
  }
  match section.delta {
    Some(base) => {
      check_digests(
        base.md5,
        base.sha1,
        text_digests(facts.text)?,
        |expected, actual| MigrationRefusal::BaseChecksumMismatch {
          path: path.to_owned(),
          expected,
          actual,
        },
      )?;
      Ok(TextForm::Delta {
        base: facts.text.map(|text| text.identity),
      })
    }
    None => Ok(TextForm::Whole),
  }
}

/// The text a record's text section opens on the node `facts`: refused on a directory, and for a delta, refused
/// unless its base is the text its header's checksums name.
fn open_text(
  path: &str,
  facts: Facts,
  section: TextSection,
  (staged, length): (StagedText, Option<u64>),
) -> Result<OpenText, MigrationRefusal> {
  let form = check_text_form(path, facts, section)?;
  Ok(OpenText {
    form,
    expected: (section.md5, section.sha1),
    staged,
    length,
    size: 0,
    namer: blake3::Hasher::new(),
    digests: Digests::new().map_err(MigrationRefusal::Stream)?,
    base: None,
    window: Vec::new(),
  })
}

impl OpenText {
  /// Takes `bytes`, the text's next bytes made: named and digested, put into `texts`, the text then `after` bytes long.
  fn made(
    &mut self,
    texts: &dyn TextSink,
    bytes: &[u8],
    after: u64,
  ) -> Result<(), MigrationRefusal> {
    self.namer.update(bytes);
    self
      .digests
      .update(bytes)
      .map_err(MigrationRefusal::Stream)?;
    texts
      .append(self.staged, bytes)
      .map_err(|refused| text_refused(refused, after))?;
    self.size = after;
    Ok(())
  }
}

/// The import's refusal for a sink's refusal of a text that would be `needed` bytes long: past the shard's room, the
/// room's; any other, `Corrupt` (a text the sink does not know, or holds at its most).
fn text_refused(refused: TextRefused, needed: u64) -> MigrationRefusal {
  match refused {
    TextRefused::Room { available } => MigrationRefusal::Room {
      needed,
      room: available,
    },
    TextRefused::Held | TextRefused::Unknown => MigrationRefusal::Corrupt,
  }
}

/// The properties of the node `facts`, as the transaction holds them.
fn list_of(
  repository: &Repository,
  transaction: &Transaction,
  facts: Facts,
) -> Result<Properties, MigrationRefusal> {
  match facts.properties {
    PropertyList::Empty => Ok(Properties::new()),
    PropertyList::Held { identity, .. } => transaction
      .content(repository, &identity)
      .and_then(|bytes| super::properties::decode(&bytes))
      .ok_or(MigrationRefusal::Corrupt),
  }
}

/// Refuses a record whose stated kind is not the node's.
fn check_kind(
  stated: Option<NodeKind>,
  actual: NodeKind,
  path: &str,
) -> Result<(), MigrationRefusal> {
  match stated {
    Some(kind) if kind != actual => Err(MigrationRefusal::KindMismatch {
      path: path.to_owned(),
    }),
    _ => Ok(()),
  }
}

/// Checks `actual` against the digests a header names (all zeros naming none, as `svn_checksum_parse_hex` reads them);
/// a mismatch is refused as `mismatch` makes it of the digest expected and the one found.
fn check_digests(
  md5: Option<Md5>,
  sha1: Option<Sha1>,
  actual: (Md5, Sha1),
  mismatch: impl FnOnce(Digest, Digest) -> MigrationRefusal,
) -> Result<(), MigrationRefusal> {
  check_text(md5, sha1, actual).map_err(|refusal| match refusal {
    DumpError::ChecksumMismatch { expected, actual } => mismatch(expected, actual),
    other => MigrationRefusal::Stream(other),
  })
}

/// The digests of a node's text: its own, or the empty text's when it has none.
fn text_digests(text: Option<Text>) -> Result<(Md5, Sha1), MigrationRefusal> {
  match text {
    Some(text) => Ok((text.md5, text.sha1)),
    None => digests_of(&[]),
  }
}

/// The MD5 and SHA-1 of `bytes`.
fn digests_of(bytes: &[u8]) -> Result<(Md5, Sha1), MigrationRefusal> {
  let mut digests = Digests::new().map_err(MigrationRefusal::Stream)?;
  digests.update(bytes).map_err(MigrationRefusal::Stream)?;
  digests.finish().map_err(MigrationRefusal::Stream)
}

/// The absolute path a dump's path names, read as `svnadmin load` reads it: refused unless it is UTF-8 and every name
/// in it is one FSFS stores.
fn node_path(path: &[u8]) -> Result<String, MigrationRefusal> {
  let refuse = || MigrationRefusal::PathSyntax {
    path: path.to_vec(),
  };
  let relpath = String::from_utf8(canonical_relpath(path)).map_err(|_| refuse())?;
  let absolute = absolute(&relpath);
  if !is_canonical(&absolute) {
    return Err(refuse());
  }
  Ok(absolute)
}

/// The directory an absolute path other than the root stands in.
fn parent(path: &str) -> &str {
  match path.rfind('/') {
    Some(0) | None => ROOT,
    Some(end) => path.get(..end).unwrap_or(ROOT),
  }
}

/// The bytes `[offset, offset + length)` of `base`, if all of them are there.
fn source_view(base: &[u8], offset: u64, length: u64) -> Option<&[u8]> {
  let start = usize::try_from(offset).ok()?;
  let end = start.checked_add(usize::try_from(length).ok()?)?;
  base.get(start..end)
}

#[cfg(test)]
mod verified_admission_tests {
  use super::*;
  use crate::commit::drive::HeldTexts;
  use crate::migration::Room;

  /// Shape: generous admission and room for unit tests.
  const TEST_ADMISSION: Admission = Admission {
    buffer_bytes: 1 << 20,
  };
  /// Shape: generous repository room for unit tests.
  const TEST_ROOM: Room = Room {
    entries: 1024,
    bytes: 16 << 20,
  };
  /// Shape: test repository UUID in RFC 4122 form.
  const TEST_UUID: &[u8] = b"00000000-0000-4000-8000-00000000d101";
  /// Shape: test revision 0 date.
  const TEST_DATE: &[u8] = b"2026-12-09T00:00:00.000000Z";

  fn empty_repo() -> Repository {
    let uuid = Uuid::parse(TEST_UUID).expect("valid uuid");
    Repository::new(uuid, TEST_DATE, TEST_ROOM).expect("new repo")
  }

  /// Opens revision 1 and one deferred file node on a fresh repository.
  fn open_deferred_file(
    sink: &HeldTexts,
    (md5, sha1, size): (Md5, Sha1, u64),
  ) -> (Repository, Importer) {
    let mut repo = empty_repo();
    let mut importer = Importer::new(TEST_ADMISSION);
    let rev = RevisionHeader {
      number: 1,
      properties: None,
    };
    assert_eq!(
      importer.apply_framed_event((&mut repo, sink), Event::Revision(rev), &mut || false),
      Ok(None)
    );
    let node = NodeHeader {
      path: b"file.txt".to_vec(),
      kind: Some(NodeKind::File),
      action: NodeAction::Add,
      copy_from: None,
      properties: None,
      text: Some(TextSection {
        delta: None,
        md5: Some(md5),
        sha1: Some(sha1),
        length: size,
      }),
    };
    assert_eq!(
      importer.apply_framed_event_deferred((&mut repo, sink), Event::Node(node), &mut || false),
      Ok(None)
    );
    (repo, importer)
  }

  /// W13.2-D1: Do: open a file node via `apply_framed_event_deferred` and admit its pre-verified
  /// `(ContentIdentity, Md5, Sha1, u64)` via `admit_verified_text`; repeat with a mismatched digest
  /// and a mismatched whole-text length. Expect: valid inputs commit cleanly with exact `Text`
  /// metadata, mismatched digests refuse `ChecksumMismatch`, and mismatched whole-text length
  /// refuses `Corrupt`.
  #[test]
  fn admit_verified_text_commits_valid_and_refuses_mismatch() {
    let payload = b"pre-verified content";
    let (md5, sha1) = digests_of(payload).expect("digests");
    let identity = *blake3::hash(payload).as_bytes();
    let size = u64::try_from(payload.len()).expect("size");
    let sink = HeldTexts::default();

    let (repo, mut importer) = open_deferred_file(&sink, (md5, sha1, size));
    importer
      .admit_verified_text(&repo, (identity, md5, sha1, size))
      .expect("admit valid text");
    let finished = importer
      .finish_framed_stream(&repo, &mut || false)
      .expect("finish");
    let Importing::Commit { record, .. } = finished else {
      panic!("expected revision commit, got {finished:?}");
    };
    let Record::Revision(revision) = *record else {
      panic!("expected revision record");
    };
    assert_eq!(revision.record.changes.len(), 1);
    let text = revision.record.changes[0].text.expect("text metadata");
    assert_eq!(
      (text.identity, text.md5, text.sha1, text.size),
      (identity, md5, sha1, size)
    );

    let (bad_repo, mut bad_importer) = open_deferred_file(&sink, (md5, sha1, size));
    let mut wrong_md5 = md5;
    wrong_md5[0] ^= 0xff;
    let err = bad_importer
      .admit_verified_text(&bad_repo, (identity, wrong_md5, sha1, size))
      .unwrap_err();
    assert!(matches!(
      err,
      MigrationRefusal::ChecksumMismatch {
        expected: Digest::Md5(_),
        actual: Digest::Md5(_),
        ..
      }
    ));

    let (len_repo, mut len_importer) = open_deferred_file(&sink, (md5, sha1, size));
    assert_eq!(
      len_importer.admit_verified_text(&len_repo, (identity, md5, sha1, size + 1)),
      Err(MigrationRefusal::Corrupt)
    );
  }

  /// W13.2-D1: Do: send a second `Event::Node` while a property section is still open, and send an
  /// event while a committed revision's `Pending::Begin` has not been advanced. Expect: both refuse
  /// `MigrationRefusal::Corrupt` without advancing corrupt state.
  #[test]
  fn apply_framed_event_guards_open_properties_and_pending_revision() {
    let sink = HeldTexts::default();
    let mut repo = empty_repo();
    let mut importer = Importer::new(TEST_ADMISSION);
    let rev1 = RevisionHeader {
      number: 1,
      properties: Some(10),
    };
    assert_eq!(
      importer.apply_framed_event((&mut repo, &sink), Event::Revision(rev1), &mut || false),
      Ok(None)
    );
    let node = NodeHeader {
      path: b"dir".to_vec(),
      kind: Some(NodeKind::Directory),
      action: NodeAction::Add,
      copy_from: None,
      properties: None,
      text: None,
    };
    assert_eq!(
      importer.apply_framed_event_deferred(
        (&mut repo, &sink),
        Event::Node(node.clone()),
        &mut || false
      ),
      Err(MigrationRefusal::Corrupt)
    );

    // Unadvanced `Pending::Begin` after revision commit refuses subsequent framed events.
    let mut repo2 = empty_repo();
    let mut importer2 = Importer::new(TEST_ADMISSION);
    let r1 = RevisionHeader {
      number: 1,
      properties: None,
    };
    let r2 = RevisionHeader {
      number: 2,
      properties: None,
    };
    assert_eq!(
      importer2.apply_framed_event((&mut repo2, &sink), Event::Revision(r1), &mut || false),
      Ok(None)
    );
    assert!(
      importer2
        .apply_framed_event((&mut repo2, &sink), Event::Revision(r2), &mut || false)
        .expect("rev1 commit")
        .is_some()
    );
    assert_eq!(
      importer2.apply_framed_event_deferred((&mut repo2, &sink), Event::Node(node), &mut || false),
      Err(MigrationRefusal::Corrupt)
    );
  }
}
