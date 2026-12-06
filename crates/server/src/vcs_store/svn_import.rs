//! A Subversion dump imported into its repository on the repository's owner shard (A-652 part 3; §4.17.4 piece 6 and
//! item 3.5; §4.15; §4.3; A-628, A-655).
//!
//! **What it does.** A Subversion repository `CreateRepository` made holds revision 0 and its creation's record. An
//! import gives it the history a stock `svnadmin dump` wrote (format 2 or 3): the dump's file is read from the host as a
//! base is, read-only (§4.15), and `slates-svn`'s import (`Importer`, A-628) reads it as `svnadmin load` does, handing
//! over each record it makes. Each revision is landed as a client's commit lands one (`repository::svn_commit::
//! land_revision`: checked, landed whole on the node's changeset store, then the green's next version and a reference
//! to the changeset one entry of the register, then applied; C2); the UUID and revision 0's properties through the
//! landing for a record that moves no version (`svn_commit::land_record`). A record handed over ends its turn and lands
//! before the import reads on ([`land_owed`]). So every imported revision is durable as it lands and a recovery reaches it, and a refusal
//! keeps the revisions before it, as `svnadmin load` keeps them. The history keeps the stream's revision numbers: a dump
//! continues the repository's history (revision 0 into one that holds no revision but 0, else the revision after its
//! youngest), so a dump made in parts loads part after part.
//!
//! **Turns.** An import runs on the owner shard a turn at a time ([`turn`], [`run`]): within a turn it reads the file a
//! slice at a time (the machine's copy slice, `DaemonConfig::copy_slice_bytes`, or what the reader asks for when that is
//! more), hands each to the import and commits what it hands back, until the turn's time is spent
//! (`DaemonConfig::copy_slice_ns`), at least one unit; a yield follows, so the shard serves its inbox between turns. A
//! revision's step is one unit, as a client's commit is (the step is not sliced, A-655 part 2b's).
//!
//! **Bounds.** The reader holds at most its admission: one client region's bytes, what one request of the
//! version-control edge may hold, as a Mercurial import's room is (`hg_import::room_of`); a line, a property entry or an
//! svndiff window past it refuses the dump. The records are lent every byte the shard could admit for each call
//! (`lend_svn`), so a revision's texts may be as large as the shard can hold; what the import holds between its turns
//! (its read buffer, the open revision's properties, its transaction's new property lists) is charged to the shard's
//! budget as retention at the end of each turn, trued up, and given back when it ends. Its texts it never holds: each is
//! put into the shard's content store a piece at a time as the dump is read, charged there as it is kept ([`texts`];
//! goal 93, P7 finding (2)), and handed to its revision's landing. One import a repository at a time.
//!
//! **Cancellation.** The import lives in the shard's map keyed by its repository, and the task that runs it holds the key
//! alone, so a task dropped between turns leaks nothing; freeing the repository gives the import back ([`abandon`]).
//!
//! **Across a restart.** A restart ends an import between its records: the revisions committed are the log's and are
//! recovered; the import is not, and a request sent again begins a new one, which refuses a stream that starts before
//! the revision after the youngest (`E160006`), so a dump of the revisions after it is what loads next.

use slates_db::catalog::{Principal, RepositoryId};
use slates_svn::commit::record::Record;
use slates_svn::dump::Admission;
use slates_svn::migration::{Importer, Importing as Imported, MigrationRefusal};
use slates_vfs::host::{HostDir, HostError, HostFile, HostFs};

use super::hg_import::room_of;
use crate::repository::svn_commit::staging::{Flush, Staging};
use crate::repository::svn_commit::{self, Uncommitted};
use crate::state::ShardState;

// Its import helpers serve the export's tests too (`crate::repository::svn_export`, A-652 part 3).
#[cfg(test)]
pub(crate) mod tests;
pub(crate) mod texts;

/// Counter: an import started, its file open. Format: a counter name in the status report.
pub(crate) const STARTED: &str = "vcs_store.svn_import.started";
/// Counter: a turn of an import; more turns than imports shows the imports ran a turn at a time. Format: a counter name.
pub(crate) const TURNS: &str = "vcs_store.svn_import.turns";
/// Counter: a revision an import committed through the owner's step. Format: a counter name.
pub(crate) const REVISIONS: &str = "vcs_store.svn_import.revisions";
/// Counter: an import that read its stream to the end, every record committed. Format: a counter name.
pub(crate) const DONE: &str = "vcs_store.svn_import.done";
/// Counter: an import refused midway, what it held given back and the revisions before kept. Format: a counter name.
pub(crate) const REFUSED: &str = "vcs_store.svn_import.refused";
/// Counter: an import given back before its end: its repository freed. Format: a counter name.
pub(crate) const ABANDONED: &str = "vcs_store.svn_import.abandoned";
/// Counter: the nanoseconds an import spent in its turns ([`turn`]), the shard's clock: its own work, against the waits
/// below (goal 93: which side a slower import's time went to). Format: a counter name.
pub(crate) const TURN_NS: &str = "vcs_store.svn_import.turn_ns";
/// Counter: the nanoseconds an import waited for what its turns handed over to land ([`land_owed`]), the node's
/// changeset store's flush among it. Format: a counter name.
pub(crate) const LAND_WAIT_NS: &str = "vcs_store.svn_import.land_wait_ns";
/// Counter: the nanoseconds an import waited to be polled again after yielding between its turns ([`run`]): the shard's
/// other work. Format: a counter name.
pub(crate) const YIELD_WAIT_NS: &str = "vcs_store.svn_import.yield_wait_ns";

/// A repository's import under way, kept in the shard's map between its turns (the module doc).
pub(crate) struct Importing {
  /// The import.
  importer: Importer,
  /// The host the dump is read through: the import's own, closed when the import ends.
  host: Box<dyn HostFs>,
  /// The directory holding the dump, on the host.
  directory: HostDir,
  /// The dump's file, on the host.
  file: HostFile,
  /// The bytes of the file read so far.
  read: u64,
  /// Whether the file was read to its end.
  ended: bool,
  /// The bytes read and not yet consumed by the import.
  buffer: Vec<u8>,
  /// The bytes the import needs held, from the buffer's start, before its next call reads on.
  needed: usize,
  /// The repository's owner, whom each record is committed as.
  principal: Principal,
  /// What the import holds of the shard's budget between its turns, charged as retention.
  charged: u64,
  /// The revisions committed.
  revisions: u64,
  /// The turns taken.
  turns: u64,
  /// The record the import handed over last, owed its landing before the import reads on ([`land_owed`]).
  owed: Option<Record>,
  /// The delta base the import asked for that RAM does not hold, owed through the node's store before it reads on
  /// ([`supply_owed_base`]; C2 stage B part 2 (b)).
  base_owed: Option<slates_svn::index::ContentIdentity>,
  /// The revisions staged since the last landing, landed as one changeset and one register entry (C2 stage C,
  /// `svn_commit::staging`).
  staging: Option<Staging>,
  /// Its batches landed, by cause ([`Batches`]).
  batches: Batches,
  /// The texts bound its last landed batch was cut at, with its inputs (`staging::texts_bound`): logged as it ends.
  bound: Option<crate::repository::svn_commit::staging::TextsBound>,
  /// The texts the import put into the content store for the revision it reads ([`texts`]).
  texts: texts::ImportTexts,
  /// The texts the owed record's revision brought, each holding one count of the content store: handed to its landing.
  owed_texts: Vec<slates_svn::index::ContentIdentity>,
  /// The stream ended with revisions staged: they land before the import ends ([`land_owed`]).
  flush_end: bool,
  /// The import's holding was not admitted with revisions staged: they land before it reads on ([`land_owed`]).
  flush_admission: bool,
}

impl std::fmt::Debug for Importing {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    formatter
      .debug_struct("Importing")
      .field("read", &self.read)
      .field("ended", &self.ended)
      .field("held", &self.buffer.len())
      .field("charged", &self.charged)
      .field("revisions", &self.revisions)
      .finish_non_exhaustive()
  }
}

/// Why an import did not start, or ended before the stream's end. The revisions committed before it stay.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum LoadFailed {
  /// No Subversion repository of the id is held here with its records made.
  NoStore,
  /// An import of the repository is under way.
  Busy,
  /// The host refused the dump's file: its open or a read.
  Host(HostError),
  /// The shard's budget could not take what the import holds or a revision brings: what it could admit.
  Budget {
    /// The bytes it could admit.
    available: u64,
  },
  /// The import refused the stream (A-628's refusal, with Subversion's number), at the revision it was loading if any.
  Refused {
    /// Why.
    refusal: MigrationRefusal,
    /// The revision being loaded.
    revision: Option<u64>,
    /// The last revision that landed: the repository's youngest as the refusal left it (C2 stage C, a batch atomic).
    landed: u64,
  },
  /// The owner's step refused a record the import made (A-655's), at the revision it names.
  Uncommitted {
    /// Why.
    refusal: Uncommitted,
    /// The revision the record makes or changes.
    revision: u64,
    /// The last revision that landed, as [`LoadFailed::Refused`]'s.
    landed: u64,
  },
}

impl LoadFailed {
  /// This refusal naming the last revision repository `id` landed (C2 stage C): its green's durable head, the
  /// register's, which a batch given up never moved.
  fn landed_in(self, state: &ShardState, id: RepositoryId) -> LoadFailed {
    let landed = svn_commit::green_of(state, id)
      .ok()
      .map_or(0, |green| state.db.partition().green_head(green));
    match self {
      LoadFailed::Refused {
        refusal, revision, ..
      } => LoadFailed::Refused {
        refusal,
        revision,
        landed,
      },
      LoadFailed::Uncommitted {
        refusal, revision, ..
      } => LoadFailed::Uncommitted {
        refusal,
        revision,
        landed,
      },
      other => other,
    }
  }
}

/// What a finished import did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Loaded {
  /// The revisions it committed.
  pub(crate) revisions: u64,
  /// The repository's youngest revision after it.
  pub(crate) youngest: u64,
  /// The turns it took.
  pub(crate) turns: u64,
  /// Its batches, by why each landed.
  pub(crate) batches: Batches,
}

/// An import's batches, by why each landed (`staging::Flush`): what an operator reads to see why an import took the
/// batches it did (main's ruling of 2026-11-24 02:46), logged at its end.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Batches {
  /// The next revision's charge would not have been admitted.
  pub(crate) admission: u64,
  /// The changeset held its most records.
  pub(crate) sections: u64,
  /// The next revision would have taken the batch past its green's retention room (A-892).
  pub(crate) retention: u64,
  /// The next revision's chain entry would have taken the batch past its chains' room (A-895).
  pub(crate) chain: u64,
  /// The import's end, or a record that moves no version.
  pub(crate) end: u64,
  /// The texts the batch carried and the next revision's would have passed the batch's bound (goal 93 P7).
  pub(crate) texts: u64,
}

impl Batches {
  /// One more batch, landed for `cause`.
  fn add(&mut self, cause: Flush) {
    let count = match cause {
      Flush::Admission => &mut self.admission,
      Flush::Sections => &mut self.sections,
      Flush::Retention => &mut self.retention,
      Flush::Chain => &mut self.chain,
      Flush::End => &mut self.end,
      Flush::Texts => &mut self.texts,
    };
    *count = count.saturating_add(1);
  }
}

/// Counts a batch of repository `id`'s import landed for `cause` ([`Batches`]); nothing where no import of it is under
/// way.
pub(crate) fn batch_landed(
  state: &mut ShardState,
  id: RepositoryId,
  (cause, bound): (Flush, crate::repository::svn_commit::staging::TextsBound),
) {
  if let Some(importing) = state.vcs_stores.svn_imports.get_mut(&id) {
    importing.batches.add(cause);
    importing.bound = Some(bound);
  }
}

/// Where a turn left an import.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Turned {
  /// More of the stream to import.
  More,
  /// Imported to the stream's end.
  Done(Loaded),
}

/// Where one unit of a turn left the import.
enum Unit {
  /// Not at the stream's end.
  More,
  /// A record handed over, owed its landing ([`land_owed`]).
  Owed,
  /// At the stream's end, every record committed.
  Done,
}

/// Starts repository `id`'s import, for `principal`, its owner, of the dump `name` in `directory` on `host` (the module
/// doc): its records made here and no import of it under way. Nothing is read until its turns ([`turn`]). Refused, the
/// host's file and directory are closed and nothing is kept.
pub(crate) fn begin(
  state: &mut ShardState,
  (principal, id): (&Principal, RepositoryId),
  (mut host, directory, name): (Box<dyn HostFs>, HostDir, &str),
) -> Result<(), LoadFailed> {
  let taken = takes_import(state, id)
    .and_then(|()| host.open_file(directory, name).map_err(LoadFailed::Host));
  let file = match taken {
    Ok(file) => file,
    Err(failed) => {
      host.close_dir(directory);
      return Err(failed);
    }
  };
  let buffer_bytes = usize::try_from(room_of(state)).unwrap_or(usize::MAX);
  let importing = Importing {
    importer: Importer::new(Admission { buffer_bytes }),
    host,
    directory,
    file,
    read: 0,
    ended: false,
    buffer: Vec::new(),
    needed: 1,
    principal: principal.clone(),
    charged: 0,
    revisions: 0,
    turns: 0,
    owed: None,
    base_owed: None,
    staging: None,
    batches: Batches::default(),
    bound: None,
    texts: texts::ImportTexts::default(),
    owed_texts: Vec::new(),
    flush_end: false,
    flush_admission: false,
  };
  state.vcs_stores.svn_imports.insert(id, importing);
  state.count(STARTED, 1);
  Ok(())
}

/// Whether repository `id` takes an import now: a Subversion repository whose records are made, and no import of it
/// under way.
fn takes_import(state: &ShardState, id: RepositoryId) -> Result<(), LoadFailed> {
  if state.vcs_stores.importing(id) {
    return Err(LoadFailed::Busy);
  }
  if state.vcs_stores.subversion_records(id).is_none() {
    return Err(LoadFailed::NoStore);
  }
  Ok(())
}

/// Counter: an import call stopped after a whole event with its turn's slice spent ([`Importer::import_within`], A-920
/// 7a): many a wide revision shows its parse was taken an event at a time, never a copy slice of bytes a call. Format: a
/// counter name in the daemon's status report.
///
/// [`Importer::import_within`]: slates_svn::migration::Importer::import_within
pub(crate) const IMPORT_PAUSES: &str = "vcs_store.svn_import.pauses";

/// Counter: an import call stopped in a revision's close with its turn's slice spent ([`Importer::closing`], A-920 7b):
/// many a wide revision shows its close was taken a unit at a time, never whole in one call. Format: a counter name in
/// the daemon's status report.
///
/// [`Importer::closing`]: slates_svn::migration::Importer::closing
pub(crate) const IMPORT_CLOSE_STEPS: &str = "vcs_store.svn_import.close_steps";

/// One turn of repository `id`'s import (the module doc): units until the turn's time is spent, at least one. `More`
/// while there is more, what the import holds then charged; at the stream's end what it did; refused, why. Ended either
/// way, what it held is given back and its file closed. `None` when no import of `id` is under way.
pub(crate) fn turn(state: &mut ShardState, id: RepositoryId) -> Option<Result<Turned, LoadFailed>> {
  #[cfg(test)]
  crate::vcs_store::svn_import::phase::tag("parse");
  let mut importing = state.vcs_stores.svn_imports.remove(&id)?;
  // A record owed its landing first, or a base owed: the import reads on only from the records it made.
  if importing.owed.is_some()
    || importing.base_owed.is_some()
    || importing.flush_end
    || importing.flush_admission
  {
    state.vcs_stores.svn_imports.insert(id, importing);
    return Some(Ok(Turned::More));
  }
  importing.turns = importing.turns.saturating_add(1);
  state.count(TURNS, 1);
  let began = slates_rt::futures::now_ns();
  let spend = state.config.copy_slice_ns();
  let deadline = began.saturating_add(spend);
  let outcome = loop {
    match unit(state, id, &mut importing, deadline) {
      Ok(Unit::More) if slates_rt::futures::now_ns().saturating_sub(began) < spend => {}
      // A record handed over ends the turn: it lands before the import reads on ([`land_owed`]).
      Ok(Unit::More | Unit::Owed) => {
        let charged = charge_holding(state, &mut importing);
        // A holding the shard cannot admit while revisions are staged lands them first (C2 stage C, bounded by the
        // import's admission): the batch's charge goes with it, and the turn after charges what is left.
        if charged.is_err() && importing.staging.is_some() {
          importing.flush_admission = true;
          break Ok(Turned::More);
        }
        break charged.map(|()| Turned::More);
      }
      Ok(Unit::Done) => break done(state, id, &importing).map(Turned::Done),
      Err(failed) => break Err(failed),
    }
  };
  match outcome {
    Ok(Turned::More) => {
      state.vcs_stores.svn_imports.insert(id, importing);
    }
    Ok(Turned::Done(_)) => {
      end(state, importing);
      state.count(DONE, 1);
    }
    Err(_) => {
      end(state, importing);
      state.count(REFUSED, 1);
    }
  }
  Some(outcome.map_err(|failed| failed.landed_in(state, id)))
}

/// One unit of the import: the file read on where the import needs more, then one call of the import over the records,
/// lent every byte the shard could admit, and the record it hands over committed.
fn unit(
  state: &mut ShardState,
  id: RepositoryId,
  importing: &mut Importing,
  deadline: u64,
) -> Result<Unit, LoadFailed> {
  let slice = usize::try_from(state.config.copy_slice_bytes()).unwrap_or(usize::MAX);
  importing.fill(slice)?;
  crate::vcs_store::lend_svn(state, id, 0);
  // The content store lent room for every byte the call could put: the texts the buffer holds.
  let lent = u64::try_from(importing.buffer.len()).unwrap_or(u64::MAX);
  let answer = crate::vcs_store::within_budget(state, lent, |stores| {
    let Some((records, store)) = stores.subversion_with_content(id) else {
      return Err(LoadFailed::NoStore);
    };
    let Importing {
      importer,
      texts,
      buffer,
      ended,
      ..
    } = &mut *importing;
    let sink = texts::InStore::new(texts, store);
    // An event a unit within the turn's slice: the call stops after a whole event once its slice is spent (A-920 7a).
    let mut spent = || slates_rt::futures::now_ns() >= deadline;
    Ok(importer.import_within((records, &sink), (buffer, *ended), &mut spent))
  });
  crate::vcs_store::settle_svn(state, id);
  match answer? {
    Ok(Imported::NeedMore { consumed, needed }) => {
      // Stopped with its slice spent, none more needed, after an event (A-920 7a) or in a close (7b): counted.
      if needed == 0 {
        let stopped = if importing.importer.closing() {
          IMPORT_CLOSE_STEPS
        } else {
          IMPORT_PAUSES
        };
        state.count(stopped, 1);
      }
      importing.consume(consumed);
      importing.needed = needed;
      Ok(Unit::More)
    }
    Ok(Imported::Commit { consumed, record }) => {
      importing.consume(consumed);
      importing.needed = 0;
      importing.owed = Some(*record);
      // The revision's texts go with it to its landing, their holds its own.
      importing.owed_texts = importing.texts.take_sealed();
      Ok(Unit::Owed)
    }
    Ok(Imported::Base { consumed, text }) => {
      importing.consume(consumed);
      importing.needed = 0;
      // The base read whole from what RAM holds (the green's head text, the content store), else owed through the
      // node's store before the import reads on.
      match base_in_ram(state, id, &text) {
        Some(bytes) => {
          supply(state, id, importing, (&text, bytes))?;
          Ok(Unit::More)
        }
        None => {
          importing.base_owed = Some(text);
          Ok(Unit::Owed)
        }
      }
    }
    // The revisions staged land before the import ends.
    Ok(Imported::Done) if importing.staging.is_some() => {
      importing.flush_end = true;
      Ok(Unit::Owed)
    }
    Ok(Imported::Done) => Ok(Unit::Done),
    Err(refusal) => Err(refused(state, refusal, importing.importer.loading())),
  }
}

/// Text `text` of repository `id` whole, as its view reads it from RAM: the green's held head text, else the content
/// store's; none where neither holds it.
fn base_in_ram(
  state: &mut ShardState,
  id: RepositoryId,
  text: &slates_svn::index::ContentIdentity,
) -> Option<Vec<u8>> {
  crate::vcs_store::svn_view::with_view(state, (id, None), |view| {
    slates_svn::migration::TextSource::text(view.texts, text).map(std::borrow::Cow::into_owned)
  })
  .flatten()
}

/// Hands repository `id`'s import the delta base `text`'s `bytes` it asked for.
fn supply(
  state: &mut ShardState,
  id: RepositoryId,
  importing: &mut Importing,
  (text, bytes): (&slates_svn::index::ContentIdentity, Vec<u8>),
) -> Result<(), LoadFailed> {
  // Charged within the room the shard lends the records, as an import's call is.
  crate::vcs_store::lend_svn(state, id, 0);
  let supplied = state
    .vcs_stores
    .subversion_records(id)
    .map(|records| importing.importer.supply_base(records, text, bytes));
  crate::vcs_store::settle_svn(state, id);
  supplied
    .ok_or(LoadFailed::NoStore)?
    .map_err(|refusal| refused(state, refusal, importing.importer.loading()))
}

/// Brings the delta base repository `id`'s import owes whole through the node's store (C2 stage B part 2 (b)), hands it
/// to the import and gives the content store's hold back. Refused, the import ends as a refused turn ends it. None
/// where no import of `id` is under way or the shard's state is gone.
pub(crate) async fn supply_owed_base(id: RepositoryId) -> Option<Result<(), LoadFailed>> {
  let owed = crate::state::with_state(|state| {
    let importing = state.vcs_stores.svn_imports.get_mut(&id)?;
    let text = importing.base_owed?;
    let len = state.vcs_stores.subversion_records(id)?.stored_len(&text)?;
    Some((text, len))
  })?;
  let Some((text, len)) = owed else {
    return Some(Ok(()));
  };
  let brought = super::svn_texts::bring_whole(id, text, len).await;
  crate::state::with_state(|state| {
    let mut importing = state.vcs_stores.svn_imports.remove(&id)?;
    importing.base_owed = None;
    let bytes = brought.then(|| base_in_ram(state, id, &text)).flatten();
    if brought {
      // Given back, and its windows let go again once read (A-760 (b) 4d, main's (B)).
      crate::vcs_store::name_holds::give_back_brought(state, &[text]);
    }
    let supplied = match bytes {
      Some(bytes) => supply(state, id, &mut importing, (&text, bytes)),
      None => Err(LoadFailed::Refused {
        refusal: MigrationRefusal::Corrupt,
        revision: importing.importer.loading(),
        landed: 0,
      }),
    };
    match supplied {
      Ok(()) => {
        state.vcs_stores.svn_imports.insert(id, importing);
      }
      Err(_) => {
        end(state, importing);
        state.count(REFUSED, 1);
      }
    }
    Some(supplied.map_err(|failed| failed.landed_in(state, id)))
  })
  .flatten()
}

impl Importing {
  /// Reads the file on when the buffer holds fewer bytes than the import needs: what it needs, or `slice` when that is
  /// more. A read of nothing marks the file's end.
  fn fill(&mut self, slice: usize) -> Result<(), LoadFailed> {
    if self.ended || self.buffer.len() >= self.needed {
      return Ok(());
    }
    let want = self
      .needed
      .saturating_sub(self.buffer.len())
      .max(slice)
      .max(1);
    let start = self.buffer.len();
    self.buffer.resize(start.saturating_add(want), 0);
    let got = match self.buffer.get_mut(start..) {
      Some(room) => self.host.read_at(self.file, self.read, room),
      None => Ok(0),
    };
    let got = match got {
      Ok(got) => got.min(want),
      Err(error) => {
        self.buffer.truncate(start);
        return Err(LoadFailed::Host(error));
      }
    };
    self.buffer.truncate(start.saturating_add(got));
    if got == 0 {
      self.ended = true;
    }
    self.read = self
      .read
      .saturating_add(u64::try_from(got).unwrap_or(u64::MAX));
    Ok(())
  }

  /// Drops the first `consumed` bytes of the buffer, which the import is done with.
  fn consume(&mut self, consumed: usize) {
    let consumed = consumed.min(self.buffer.len());
    self.buffer.drain(..consumed);
  }

  /// The bytes the import holds outside the records: its buffer, and the open revision's properties, texts and new
  /// contents.
  fn holding(&self) -> u64 {
    u64::try_from(self.buffer.len())
      .unwrap_or(u64::MAX)
      .saturating_add(self.importer.holding())
      .saturating_add(self.staging.as_ref().map_or(0, Staging::held))
  }
}

/// Lands the record repository `id`'s import handed over last, if one is owed (the module doc): a revision as a
/// client's commit lands one (`svn_commit::land_revision`: checked, landed on the node's store, then the green's next
/// version), counted; the UUID or a revision's properties as a record that moves no version
/// (`svn_commit::land_record`). Refused, the import ends as a refused turn ends it. None where no import of `id` is
/// under way or the shard's state is gone.
pub(crate) async fn land_owed(id: RepositoryId) -> Option<Result<(), LoadFailed>> {
  #[cfg(test)]
  crate::vcs_store::svn_import::phase::tag("owed");
  let owed = crate::state::with_state(|state| {
    let importing = state.vcs_stores.svn_imports.get_mut(&id)?;
    let flush = if core::mem::take(&mut importing.flush_admission) {
      Some(Flush::Admission)
    } else {
      core::mem::take(&mut importing.flush_end).then_some(Flush::End)
    };
    Some((
      (
        importing.owed.take(),
        std::mem::take(&mut importing.owed_texts),
      ),
      flush,
      importing.principal.clone(),
      importing.staging.take(),
    ))
  })??;
  let (record, flush, principal, mut staging) = owed;
  let landed = owed_landed((&principal, id), record, flush, &mut staging).await?;
  crate::state::with_state(|state| owed_settled(state, id, staging, landed))
}

/// Lands `record`, the import's owed record, or flushes `staging` at the stream's end or a holding not admitted:
/// whether a revision landed. None where the shard's state is gone.
async fn owed_landed(
  (principal, id): (&Principal, RepositoryId),
  (record, texts): (Option<Record>, Vec<slates_svn::index::ContentIdentity>),
  flush: Option<Flush>,
  staging: &mut Option<Staging>,
) -> Option<Result<bool, LoadFailed>> {
  if !matches!(record, Some(Record::Revision(_))) && !texts.is_empty() {
    // Only a revision brings texts; any others are unpinned and given back.
    crate::state::with_state(|state| {
      crate::vcs_store::name_holds::unpin_texts(state, &texts);
      svn_commit::release_texts(state, None, &texts);
    })?;
  }
  Some(match (record, flush) {
    (Some(Record::Revision(revision)), _) => {
      let number = revision.head.saturating_add(1);
      stage_owed((principal, id), staging, (revision, texts))
        .await?
        .map(|()| true)
        .map_err(|refusal| load_failed(refusal, number))
    }
    (Some(other), _) => unversioned_landed((principal, id), other, staging).await?,
    // The stream's end, or a holding not admitted: the revisions staged land before the import answers or reads on.
    (None, Some(cause)) => match staging.take() {
      Some(batch) => batch
        .land(principal, cause)
        .await?
        .map(|_| false)
        .map_err(|refusal| load_failed(refusal, 0)),
      None => Ok(false),
    },
    (None, None) => Ok(false),
  })
}

/// Lands `record`, a record that moves no version, after the revisions staged before it.
async fn unversioned_landed(
  (principal, id): (&Principal, RepositoryId),
  record: Record,
  staging: &mut Option<Staging>,
) -> Option<Result<bool, LoadFailed>> {
  let revision = match &record {
    Record::RevisionProperties { revision, .. } => *revision,
    _ => 0,
  };
  let flushed = match staging.take() {
    Some(batch) => batch.land(principal, Flush::End).await?.map(drop),
    None => Ok(()),
  };
  Some(match flushed {
    Ok(()) => {
      let landed = svn_commit::land_record((principal, id), record).await?;
      if landed.is_ok() {
        super::svn_view::bump_svn_epoch(id);
      }
      landed
        .map(|()| false)
        .map_err(|refusal| load_failed(refusal, revision))
    }
    Err(refusal) => Err(load_failed(refusal, revision)),
  })
}

/// The import's failure for a landing of `revision` refused.
fn load_failed(refusal: Uncommitted, revision: u64) -> LoadFailed {
  match refusal {
    Uncommitted::Budget { available } => LoadFailed::Budget { available },
    refusal => LoadFailed::Uncommitted {
      refusal,
      revision,
      landed: 0,
    },
  }
}

/// Settles a landing of `id`'s owed record on the shard: landed, its staging kept on the import (or abandoned where the
/// import is gone) and a revision counted; refused, the staging abandoned and the import ended as refused.
fn owed_settled(
  state: &mut ShardState,
  id: RepositoryId,
  staging: Option<Staging>,
  landed: Result<bool, LoadFailed>,
) -> Result<(), LoadFailed> {
  match landed {
    Ok(revision) => {
      match state.vcs_stores.svn_imports.get_mut(&id) {
        Some(importing) => {
          importing.staging = staging;
          if revision {
            importing.revisions = importing.revisions.saturating_add(1);
          }
        }
        None => {
          if let Some(staging) = staging {
            staging.abandon(state);
          }
        }
      }
      if revision {
        state.count(REVISIONS, 1);
      }
      Ok(())
    }
    Err(failed) => {
      if let Some(staging) = staging {
        staging.abandon(state);
      }
      if let Some(importing) = state.vcs_stores.svn_imports.remove(&id) {
        end(state, importing);
        state.count(REFUSED, 1);
      }
      Err(failed.landed_in(state, id))
    }
  }
}

/// Stages an imported `revision` in `staging`'s batch with the `texts` the import put for it ([`texts`]), landing the
/// batch first where the revision's charge would not be admitted or the changeset is full (`Staging::due_before`), and
/// beginning one where none is under way (C2 stage C). Refused, the batch is given up, and the texts with it. None
/// where the shard's state is gone.
async fn stage_owed(
  (principal, id): (&Principal, RepositoryId),
  staging: &mut Option<Staging>,
  (revision, texts): (
    slates_svn::commit::revision::Revision,
    Vec<slates_svn::index::ContentIdentity>,
  ),
) -> Option<Result<(), Uncommitted>> {
  let mut batch = match batch_for((principal, id), staging, &revision).await? {
    Ok(batch) => batch,
    Err(refused) => {
      crate::state::with_state(|state| {
        crate::vcs_store::name_holds::unpin_texts(state, &texts);
        svn_commit::release_texts(state, None, &texts);
      })?;
      return Some(Err(refused));
    }
  };
  match batch.stage(revision, texts).await? {
    Ok(None) => {
      *staging = Some(batch);
      Some(Ok(()))
    }
    Ok(Some(deferred)) => staged_in_the_next((principal, id), staging, (batch, deferred)).await,
    Err(refused) => {
      let _ = crate::state::with_state(|state| batch.abandon(state));
      Some(Err(refused))
    }
  }
}

/// The batch `revision` stages in: `staging`'s, landed first where the revision is due after it
/// (`Staging::due_before`), or a new one where none is under way. The revision's texts, put already, stay pinned against
/// that landing's let-go, as the sink pinned them (`svn_import::texts`). Refused, nothing of the revision's is given
/// back here.
async fn batch_for(
  (principal, id): (&Principal, RepositoryId),
  staging: &mut Option<Staging>,
  revision: &slates_svn::commit::revision::Revision,
) -> Option<Result<Staging, Uncommitted>> {
  let due = staging.as_ref().and_then(|batch| {
    crate::state::with_state(|state| batch.due_before(state, revision)).flatten()
  });
  if let Some(cause) = due
    && let Some(batch) = staging.take()
    && let Err(refused) = batch.land(principal, cause).await?
  {
    return Some(Err(refused));
  }
  match staging.take() {
    Some(batch) => Some(Ok(batch)),
    None => Staging::begin(id).await,
  }
}

/// Lands `batch`, which had no room for `deferred` (its green's retention, A-892, or its chains', A-895), and stages
/// `deferred` in a batch begun after it. Refused, `deferred`'s texts are given back.
async fn staged_in_the_next(
  (principal, id): (&Principal, RepositoryId),
  staging: &mut Option<Staging>,
  (batch, deferred): (Staging, svn_commit::staging::Deferred),
) -> Option<Result<(), Uncommitted>> {
  if let Err(refused) = batch.land(principal, deferred.cause()).await? {
    crate::state::with_state(|state| deferred.give_back(state))?;
    return Some(Err(refused));
  }
  let mut next = match Staging::begin(id).await? {
    Ok(next) => next,
    Err(refused) => {
      crate::state::with_state(|state| deferred.give_back(state))?;
      return Some(Err(refused));
    }
  };
  match next.stage_deferred(deferred).await? {
    Ok(None) => {
      *staging = Some(next);
      Some(Ok(()))
    }
    // A batch of none refuses a revision past its room rather than deferring it, so this is not reached; refused as
    // that revision would be if it is.
    Ok(Some(deferred)) => {
      let room = crate::state::with_state(|state| {
        let room = next.room();
        deferred.give_back(state);
        next.abandon(state);
        room
      })?;
      Some(Err(Uncommitted::PastRetention {
        reserved: room.saturating_add(1),
        room,
      }))
    }
    Err(refused) => {
      let _ = crate::state::with_state(|state| next.abandon(state));
      Some(Err(refused))
    }
  }
}

/// The import's refusal of the stream, at `revision`: past the records' room it is the shard's budget that could not
/// take it (the room was every byte the shard could admit), else the import's own.
fn refused(state: &ShardState, refusal: MigrationRefusal, revision: Option<u64>) -> LoadFailed {
  match refusal {
    MigrationRefusal::Room { .. } => LoadFailed::Budget {
      available: state.store.admittable(),
    },
    refusal => LoadFailed::Refused {
      refusal,
      revision,
      landed: 0,
    },
  }
}

/// Charges what the import holds between its turns to the shard's budget as retention, trued up from what it charged
/// (the module doc); refused when the budget cannot take it.
fn charge_holding(state: &mut ShardState, importing: &mut Importing) -> Result<(), LoadFailed> {
  let holding = importing.holding();
  if holding > importing.charged {
    let more = holding.saturating_sub(importing.charged);
    state.store.make_room(more);
    if state.store.budget.charge_retention(more).is_err() {
      return Err(LoadFailed::Budget {
        available: state.store.admittable(),
      });
    }
  } else {
    let less = importing.charged.saturating_sub(holding);
    state.store.budget.credit_retention(less);
  }
  importing.charged = holding;
  Ok(())
}

/// What a finished import did: its revisions, the repository's youngest revision, its turns.
fn done(state: &ShardState, id: RepositoryId, importing: &Importing) -> Result<Loaded, LoadFailed> {
  let youngest = state
    .vcs_stores
    .subversion_records(id)
    .map(slates_svn::migration::Repository::youngest)
    .ok_or(LoadFailed::NoStore)?;
  let batches = importing.batches;
  slates_machine::log_line!(
    "slates-server: partition {}: a Subversion import ended at revision {youngest}, {} revisions in {} turns; its \
     batches landed for admission {}, sections {}, retention {}, chain {}, texts {}, end {}; its texts bound {}",
    state.partition,
    importing.revisions,
    importing.turns,
    batches.admission,
    batches.sections,
    batches.retention,
    batches.chain,
    batches.texts,
    batches.end,
    importing.bound.map_or_else(
      || "unread (no batch landed)".to_owned(),
      |bound| bound.to_string()
    )
  );
  Ok(Loaded {
    revisions: importing.revisions,
    youngest,
    turns: importing.turns,
    batches,
  })
}

/// Ends an import: what it charged given back, its file and directory closed, its host let go.
fn end(state: &mut ShardState, mut importing: Importing) {
  // Revisions staged and never landed are given up: the records made again from what the register names.
  if let Some(staging) = importing.staging.take() {
    staging.abandon(state);
  }
  // The texts the import put and no landing took are given back.
  let owed = std::mem::take(&mut importing.owed_texts);
  crate::vcs_store::name_holds::unpin_texts(state, &owed);
  svn_commit::release_texts(state, None, &owed);
  crate::vcs_store::within_budget(state, 0, |stores| {
    if let Some(store) = stores.content_mut() {
      importing.texts.give_back(store);
    }
  });
  state.store.budget.credit_retention(importing.charged);
  importing.host.close_file(importing.file);
  importing.host.close_dir(importing.directory);
  crate::vcs_store::release_excess_extents(state);
}

/// Gives back repository `id`'s import under way, if there is one (the module doc's cancellation): what it charged, its
/// file and directory. What freeing the repository does first (the map's `free`).
pub(crate) fn abandon(state: &mut ShardState, id: RepositoryId) {
  super::svn_view::bump_svn_epoch(id);
  crate::vcs_svn::log_cache::evict_quiet_local(id);
  if let Some(importing) = state.vcs_stores.svn_imports.remove(&id) {
    end(state, importing);
    state.count(ABANDONED, 1);
  }
}

/// Runs repository `id`'s import to its end on its owner shard, a turn at a time (the module doc): a yield, then one
/// turn, so the shard serves its inbox and pulse between turns. What the import did once at the stream's end, why it
/// ended otherwise, or `None` when no import of `id` is under way or the shard's state is gone.
pub(crate) async fn run(id: RepositoryId) -> Option<Result<Loaded, LoadFailed>> {
  loop {
    let yielded = slates_rt::futures::now_ns();
    slates_rt::futures::yield_now().await;
    let landing = slates_rt::futures::now_ns();
    let landed = land_owed(id).await?;
    let ended = slates_rt::futures::now_ns();
    crate::state::with_state(|state| {
      state.count(YIELD_WAIT_NS, landing.saturating_sub(yielded));
      state.count(LAND_WAIT_NS, ended.saturating_sub(landing));
    })?;
    if let Err(failed) = landed {
      return Some(Err(failed));
    }
    if let Err(failed) = supply_owed_base(id).await? {
      return Some(Err(failed));
    }
    let turned = crate::state::with_state(|state| {
      let turning = slates_rt::futures::now_ns();
      let turned = turn(state, id);
      state.count(
        TURN_NS,
        slates_rt::futures::now_ns().saturating_sub(turning),
      );
      turned
    })??;
    match turned {
      Ok(Turned::More) => {}
      Ok(Turned::Done(loaded)) => {
        super::svn_view::bump_svn_epoch(id);
        let _ = crate::state::with_state(|state| {
          crate::vcs_svn::log_cache::prewarm_quiet_log(state, id);
        });
        return Some(Ok(loaded));
      }
      Err(failed) => return Some(Err(failed)),
    }
  }
}

/// Test support (A-920, main's order after release probe 12): the phase the import's history is in, tagged as each of
/// its steps begins ([`phase::tag`]), and the spans a poll of it spends in each, by the wall and by its thread's CPU,
/// in order. The wide tests print them for their longest poll, so a probe names what holds it.
#[cfg(test)]
pub(crate) mod phase {
  use std::cell::RefCell;

  /// A span of a poll in one phase: its tag, and its wall and thread-CPU nanoseconds.
  pub(crate) type Span = (&'static str, u64, u64);

  /// The thread's phase now, when it began, and the spans the poll under way has closed.
  struct Tags {
    /// The phase now.
    current: &'static str,
    /// When it began: the shard clock and the thread's CPU clock, nanoseconds.
    since: (u64, u64),
    /// The poll's spans so far, in order.
    spans: Vec<Span>,
  }

  std::thread_local! {
    /// This shard thread's phase and its poll's spans.
    static TAGS: RefCell<Tags> = const {
      RefCell::new(Tags {
        current: "untagged",
        since: (0, 0),
        spans: Vec::new(),
      })
    };
  }

  /// The shard clock and the thread's CPU clock now.
  fn now() -> (u64, u64) {
    (
      slates_rt::futures::now_ns(),
      slates_rt::registry::calling_thread_cpu().map_or(0, |reading| reading.spent_ns),
    )
  }

  /// The span of the phase now closed at `at`, merged into the last where that was the same phase.
  fn close(tags: &mut Tags, at: (u64, u64)) {
    let wall = at.0.saturating_sub(tags.since.0);
    let cpu = at.1.saturating_sub(tags.since.1);
    match tags.spans.last_mut() {
      Some(last) if last.0 == tags.current => {
        last.1 = last.1.saturating_add(wall);
        last.2 = last.2.saturating_add(cpu);
      }
      _ => tags.spans.push((tags.current, wall, cpu)),
    }
    tags.since = at;
  }

  /// The import's history enters phase `name` (a step of it begins).
  pub(crate) fn tag(name: &'static str) {
    TAGS.with(|tags| {
      let mut tags = tags.borrow_mut();
      close(&mut tags, now());
      tags.current = name;
    });
  }

  /// A poll of the history begins, in `resumed`, the phase its last poll ended in: another task's tags on the thread
  /// meanwhile are not its.
  pub(crate) fn poll_begun(resumed: &'static str) {
    TAGS.with(|tags| {
      let mut tags = tags.borrow_mut();
      tags.spans.clear();
      tags.current = resumed;
      tags.since = now();
    });
  }

  std::thread_local! {
    /// The longest single unit of a landing's release of its scratch member on this thread (A-920, main's order
    /// after release probe 15): its wall, thread-CPU, user and system nanoseconds, and the units timed.
    static RELEASE_UNITS: std::cell::Cell<ReleaseUnits> = const { std::cell::Cell::new(ReleaseUnits::NONE) };
  }

  /// The longest unit of a landing's release on a thread, and the units timed.
  #[derive(Clone, Copy, Debug)]
  pub(crate) struct ReleaseUnits {
    /// Its wall nanoseconds, by the shard's clock.
    pub(crate) wall: u64,
    /// Its thread-CPU nanoseconds.
    pub(crate) cpu: u64,
    /// Of that, the thread's user and system nanoseconds, where the platform keeps them apart (macOS; else zero).
    pub(crate) user_system: (u64, u64),
    /// The units timed.
    pub(crate) units: u64,
  }

  impl ReleaseUnits {
    /// None timed.
    const NONE: ReleaseUnits = ReleaseUnits {
      wall: 0,
      cpu: 0,
      user_system: (0, 0),
      units: 0,
    };
  }

  /// A unit of a landing's release begun: the shard's clock, the thread's CPU and its user and system split now.
  pub(crate) fn release_unit_begun() -> (u64, u64, (u64, u64)) {
    (
      slates_rt::futures::now_ns(),
      slates_rt::registry::calling_thread_cpu().map_or(0, |reading| reading.spent_ns),
      slates_rt::registry::calling_thread_user_system_ns().unwrap_or((0, 0)),
    )
  }

  /// The unit begun at `began` ([`release_unit_begun`]) ended: kept where it is the longest by the wall.
  pub(crate) fn release_unit(began: (u64, u64, (u64, u64))) {
    let (wall, cpu, (user, system)) = release_unit_begun();
    let unit = ReleaseUnits {
      wall: wall.saturating_sub(began.0),
      cpu: cpu.saturating_sub(began.1),
      user_system: (
        user.saturating_sub(began.2.0),
        system.saturating_sub(began.2.1),
      ),
      units: 0,
    };
    RELEASE_UNITS.with(|units| {
      let kept = units.get();
      let count = kept.units.saturating_add(1);
      units.set(if unit.wall > kept.wall {
        ReleaseUnits {
          units: count,
          ..unit
        }
      } else {
        ReleaseUnits {
          units: count,
          ..kept
        }
      });
    });
  }

  /// The longest unit of a landing's release so far on this thread; cleared.
  pub(crate) fn release_units_taken() -> ReleaseUnits {
    RELEASE_UNITS.with(|units| units.replace(ReleaseUnits::NONE))
  }

  /// The poll under way ended: its spans in order, and the phase it ended in.
  pub(crate) fn poll_ended() -> (Vec<Span>, &'static str) {
    TAGS.with(|tags| {
      let mut tags = tags.borrow_mut();
      close(&mut tags, now());
      (std::mem::take(&mut tags.spans), tags.current)
    })
  }
}
