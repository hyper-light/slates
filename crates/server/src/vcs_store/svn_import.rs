//! A Subversion dump imported into its repository on the repository's owner shard (A-652 part 3; §4.17.4 piece 6 and
//! item 3.5; §4.15; §4.3; A-628, A-655, W13.2-D1).
//!
//! **What it does.** A Subversion repository `CreateRepository` made holds revision 0 and its creation's record. An
//! import gives it the history a stock `svnadmin dump` wrote (format 2 or 3): the dump's file is read from the host as a
//! base is, read-only (§4.15), framed through `Reader::with_deferred_digests`, verified and pre-hashed off-shard across
//! topological `BulkPool` waves (MD5 + SHA-1 + `HashedWindows` BLAKE3 via safe `blake3::hazmat`, with single-pass
//! `svndiff` delta application bounded by `wave_budget_bytes`), and replayed in exact stream order into `slates-svn`'s
//! [`Importer`] and `ContentStore::put_object_hashed_windows`. Single texts exceeding `wave_budget_bytes` (or deltas
//! whose base cannot be resolved statically or whose target expansion exceeds `wave_budget_bytes`) bypass whole-file
//! wave buffering and stream window-by-window through `Importer` + `ContentStore::put_window` under per-window
//! `ShardBudget` enforcement. Each revision lands as a batched changeset (`repository::svn_commit::staging`), and every
//! unversioned record (UUID, revision 0 properties) lands through `svn_commit::land_record` before the import reads on
//! ([`land_owed`]). So every landed batch is durable and recoverable, a refusal keeps revisions landed before it, and
//! resumed streams verify skipped whole-text digests and delta syntax with exact `Reader::new` parity.
//!
//! **Turns.** An import runs on the owner shard a turn at a time ([`turn`], [`run`]): within a turn it steps any sliced
//! revision close, frames a bounded wave, replays a `BulkPool`-verified wave, or streams an oversized text within
//! `DaemonConfig::copy_slice_ns`, at least one unit; a yield follows, so the shard serves its inbox between turns.
//!
//! **Bounds.** The reader holds at most its admission (`hg_import::room_of`): a line, property entry, or svndiff frame
//! past it refuses the dump. Framed waves are bounded by [`wave_budget_bytes`] (derived from `window * workers`, capped
//! by half `staging::texts_bound`, half `room_of`, and half `state.store.admittable()`, with no `.max(window)` floor so
//! tight-budget texts stream directly via `StreamingHuge`). Every framed event (`size_of::<FramedEvent>()` + payload),
//! `RawText` slot, pre-hashed outcome, fallback delta, and `StreamingHuge` `delta_tail` is charged to shard retention,
//! with excess retention credited back before `within_budget` lends room. One import a repository at a time.
//!
//! **Cancellation.** The import lives in the shard's map keyed by its repository, and the task that runs it holds the key
//! alone, so a task dropped between turns leaks nothing; freeing the repository gives the import back ([`abandon`]).
//!
//! **Across a restart.** A restart ends an import between its records: the revisions committed are the log's and are
//! recovered; the import is not, and a request sent again begins a new one, resuming committed revisions when their
//! properties match and refusing out-of-sequence streams (`E160006`).

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use slates_db::catalog::{Principal, RepositoryId};
use slates_svn::commit::record::Record;
use slates_svn::dump::{
  Admission, Digests, DumpError, Event, Format, Md5, NodeAction, NodeHeader, Property, Read,
  Reader, RevisionHeader, Sha1, TextSection, Uuid, check_text,
};
use slates_svn::index::{ContentIdentity, NodeKind};
use slates_svn::migration::{Importer, Importing as Imported, MigrationRefusal};
use slates_svn::svndiff::Decoder;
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
/// Counter: bytes of Subversion dump texts single-pass verified and pre-hashed (MD5 + SHA-1 +
/// `HashedWindows` BLAKE3) across the topological `BulkPool` wave pipeline and admitted via
/// `ContentStore::put_object_hashed_windows` (W13.2-D1 non-vacuity counter). Format: a counter name.
pub(crate) const SVN_IMPORT_PARALLEL_BYTES: &str = "vcs_store.svn_import.parallel_bytes";

/// A repository's import under way, kept in the shard's map between its turns (the module doc).
pub(crate) struct Importing {
  /// The dump framer in opt-in deferred-digest raw-text mode (W13.2-D1).
  reader: Reader,
  /// Admission buffer byte ceiling shared by `reader` and off-shard `svndiff` decoding.
  admission_bytes: usize,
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
  /// Current framed/preparing/replaying/streaming wave (W13.2-D1).
  wave: Option<WaveState>,
  /// Single node header deferred when a single text exceeds the wave byte budget (streamed directly
  /// once prior framed events replay).
  pushed_node: Option<NodeHeader>,
  /// Paths touched earlier in the currently open revision across prior waves; cleared when a new
  /// revision begins so multi-wave revisions never mis-resolve an intra-revision base.
  open_rev_touched: BTreeSet<String>,
  /// Deduplicated directory prefixes added, copied, deleted, or replaced earlier in the currently
  /// open revision across prior waves (checked in `O(path_depth)` via ancestor walk).
  open_rev_dir_dirty: BTreeSet<String>,
  /// Retained heap bytes of `open_rev_touched` and `open_rev_dir_dirty`, charged in [`Self::holding`].
  open_rev_bytes: u64,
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
  let admission = Admission { buffer_bytes };
  let importing = Importing {
    reader: Reader::with_deferred_digests(admission),
    admission_bytes: buffer_bytes,
    importer: Importer::new(admission),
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
    wave: None,
    pushed_node: None,
    open_rev_touched: BTreeSet::new(),
    open_rev_dir_dirty: BTreeSet::new(),
    open_rev_bytes: 0,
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
  // A record owed its landing first, a base owed, or a framed wave awaiting `BulkPool` hashing:
  // the import reads on only once the owed step finishes.
  if importing.owed.is_some()
    || importing.base_owed.is_some()
    || importing.flush_end
    || importing.flush_admission
    || matches!(importing.wave, Some(WaveState::PendingPrepare(_)))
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

/// One unit of the import: steps any sliced revision close, then frames a bounded wave, replays a
/// `BulkPool`-verified wave into `Importer` + `ContentStore::put_object_hashed_windows`, or streams
/// a single oversized text directly within `deadline`.
fn unit(
  state: &mut ShardState,
  id: RepositoryId,
  importing: &mut Importing,
  deadline: u64,
) -> Result<Unit, LoadFailed> {
  if importing.importer.closing() {
    return step_closing_unit(state, id, importing, deadline);
  }
  if importing.wave.is_none() {
    importing.wave = Some(match importing.pushed_node.take() {
      Some(header) => WaveState::StreamingHuge(Box::new(HugeTextState::new(header))),
      None => WaveState::Framing(FramingState::default()),
    });
  }
  match importing.wave.take() {
    Some(WaveState::Framing(framing)) => frame_wave_unit(state, id, importing, framing, deadline),
    Some(WaveState::PendingPrepare(batch)) => {
      importing.wave = Some(WaveState::PendingPrepare(batch));
      Ok(Unit::Owed)
    }
    Some(WaveState::Replaying(replaying)) => {
      replay_wave_unit(state, id, importing, replaying, deadline)
    }
    Some(WaveState::StreamingHuge(huge)) => stream_huge_unit(state, id, importing, huge, deadline),
    None => Ok(Unit::More),
  }
}

/// Steps an in-progress sliced revision close (`A-920 7b`).
fn step_closing_unit(
  state: &mut ShardState,
  id: RepositoryId,
  importing: &mut Importing,
  deadline: u64,
) -> Result<Unit, LoadFailed> {
  crate::vcs_store::lend_svn(state, id, 0);
  let stepped = state
    .vcs_stores
    .subversion_records(id)
    .ok_or(LoadFailed::NoStore)
    .map(|records| {
      let mut spent = || slates_rt::futures::now_ns() >= deadline;
      importing.importer.step_closing(records, &mut spent)
    });
  crate::vcs_store::settle_svn(state, id);
  match stepped? {
    Ok(Some(Imported::Commit { record, .. })) => Ok(handoff_commit(importing, *record)),
    Ok(Some(Imported::NeedMore { .. })) => {
      state.count(IMPORT_CLOSE_STEPS, 1);
      Ok(Unit::More)
    }
    Ok(Some(Imported::Done)) => Ok(finish_or_flush(importing)),
    Ok(Some(Imported::Base { .. }) | None) => Ok(Unit::More),
    Err(refusal) => Err(refused(state, refusal, importing.importer.loading())),
  }
}

/// Hands a committed `record` and its sealed text holds over to [`land_owed`].
fn handoff_commit(importing: &mut Importing, record: Record) -> Unit {
  importing.owed = Some(record);
  importing.owed_texts = importing.texts.take_sealed();
  Unit::Owed
}

/// Ends the import or requests a final batch flush when staged revisions remain.
fn finish_or_flush(importing: &mut Importing) -> Unit {
  if importing.staging.is_some() {
    importing.flush_end = true;
    Unit::Owed
  } else {
    Unit::Done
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

/// Brings any owed delta base whole through the node's store (C2 stage B part 2 (b)) and prepares
/// any framed dump wave across `BulkPool` topological waves (W13.2-D1). Refused, the import ends as
/// a refused turn ends it. None where no import of `id` is under way or the shard's state is gone.
pub(crate) async fn supply_owed_base(id: RepositoryId) -> Option<Result<(), LoadFailed>> {
  if let Err(failed) = supply_single_owed_base(id).await? {
    return Some(Err(failed));
  }
  prepare_owed_wave(id).await
}

/// Brings one owed delta base for a fallback or oversized streaming delta through the node's store.
async fn supply_single_owed_base(id: RepositoryId) -> Option<Result<(), LoadFailed>> {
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

/// One framed event collected from `Reader::with_deferred_digests`.
enum FramedEvent {
  Format(Format),
  Uuid(Uuid),
  Revision(RevisionHeader),
  Node {
    header: NodeHeader,
    text_slot: Option<usize>,
  },
  PropertySet {
    name: Vec<u8>,
    value: Vec<u8>,
  },
  PropertyDelete {
    name: Vec<u8>,
  },
  PropertiesEnd,
  End,
}

impl FramedEvent {
  /// Estimated retained heap bytes for shard retention charging, including the enum slot itself so
  /// metadata-only and empty-revision waves cannot grow unboundedly past `wave_budget_bytes`.
  fn retained_bytes(&self) -> u64 {
    let payload = match self {
      Self::Node { header, .. } => header
        .path
        .len()
        .saturating_add(header.copy_from.as_ref().map_or(0, |copy| copy.path.len())),
      Self::PropertySet { name, value } => name.len().saturating_add(value.len()),
      Self::PropertyDelete { name } => name.len(),
      Self::Format(_) | Self::Uuid(_) | Self::Revision(_) | Self::PropertiesEnd | Self::End => 0,
    };
    let total = core::mem::size_of::<Self>().saturating_add(payload);
    u64::try_from(total).unwrap_or(u64::MAX)
  }
}

/// One framed raw text or raw `svndiff` delta waiting for topological `BulkPool` verification.
struct RawText {
  section: TextSection,
  raw: Vec<u8>,
  /// Stream error encountered while reading this text's pieces (e.g. mid-text `Truncated`).
  incomplete_error: Option<DumpError>,
}

/// A framed batch collected from `Reader::with_deferred_digests` ready for `BulkPool` waves.
#[derive(Default)]
struct FramedBatch {
  events: Vec<FramedEvent>,
  texts: Vec<RawText>,
  bytes: u64,
  trailing_error: Option<DumpError>,
  huge_next: bool,
}

impl FramedBatch {
  /// Pushes `event` and adds its retained byte footprint to `self.bytes`.
  fn push_event(&mut self, event: FramedEvent) {
    self.bytes = self.bytes.saturating_add(event.retained_bytes());
    self.events.push(event);
  }
}

/// Framing cursor collecting one [`FramedBatch`] from `Importing::reader`.
#[derive(Default)]
struct FramingState {
  batch: FramedBatch,
  open_text: Option<usize>,
  in_properties: bool,
}

/// Active fallback raw `svndiff` delta fed through `Importer`'s streaming window path when its base
/// could not be statically resolved (e.g. multi-wave intra-revision overwrite or over-cap delta).
struct FallbackDelta {
  raw: Vec<u8>,
  offset: usize,
  decoder: Decoder,
  finished: bool,
}

/// Verified wave ready to replay into `Importer` + `ContentStore::put_object_hashed_windows`.
struct ReplayingWave {
  events: VecDeque<FramedEvent>,
  outcomes: Vec<Option<texts::TextOutcome>>,
  bytes: u64,
  trailing_error: Option<DumpError>,
  pending_slot: Option<(usize, String)>,
  fallback_delta: Option<FallbackDelta>,
  fallback_in_properties: bool,
  huge_next: bool,
}

impl ReplayingWave {
  /// Retained heap bytes of this replaying wave, including any active fallback delta buffer.
  fn retained_bytes(&self) -> u64 {
    let fallback = self
      .fallback_delta
      .as_ref()
      .map_or(0, |fb| u64::try_from(fb.raw.len()).unwrap_or(u64::MAX));
    self.bytes.saturating_add(fallback)
  }
}

/// Streaming state for a single oversized text (> wave budget) that streams directly piece-by-piece
/// without buffering the file whole on the heap.
struct HugeTextState {
  header: Option<NodeHeader>,
  is_delta: bool,
  in_properties: bool,
  /// Declared whole-text MD5/SHA-1 expectations verified even in skipped revisions for exact
  /// `Reader::new` parity (`MigrationRefusal::Stream(DumpError::ChecksumMismatch)`).
  expected: (Option<Md5>, Option<Sha1>),
  /// Running whole-text digester when `!is_delta` and `expected` names a checksum.
  digests: Option<Digests>,
  /// Remaining undecoded bytes in a huge delta section for `UnexpectedEnd` vs `PastAdmission`.
  delta_remaining: u64,
  /// Whether `delta_tail` still holds unconsumed bytes paused mid-piece by `spent()`.
  delta_paused: bool,
  decoder: Decoder,
  delta_tail: Vec<u8>,
}

impl HugeTextState {
  fn new(header: NodeHeader) -> Self {
    let is_delta = header
      .text
      .as_ref()
      .is_some_and(|section| section.delta.is_some());
    let in_properties = header.properties.is_some();
    let expected = header
      .text
      .filter(|section| section.delta.is_none())
      .map_or((None, None), |section| (section.md5, section.sha1));
    let delta_remaining = header
      .text
      .filter(|section| section.delta.is_some())
      .map_or(0, |section| section.length);
    Self {
      header: Some(header),
      is_delta,
      in_properties,
      expected,
      digests: None,
      delta_remaining,
      delta_paused: false,
      decoder: Decoder::new(),
      delta_tail: Vec::new(),
    }
  }

  /// Retained bytes of any buffered svndiff tail in this huge-text stream.
  fn retained_bytes(&self) -> u64 {
    u64::try_from(self.delta_tail.len()).unwrap_or(u64::MAX)
  }
}

/// Current wave lifecycle state on [`Importing`].
enum WaveState {
  Framing(FramingState),
  PendingPrepare(FramedBatch),
  Replaying(ReplayingWave),
  StreamingHuge(Box<HugeTextState>),
}

impl WaveState {
  /// Heap bytes retained by this wave for shard retention accounting.
  fn retained_bytes(&self) -> u64 {
    match self {
      Self::Framing(framing) => framing.batch.bytes,
      Self::PendingPrepare(batch) => batch.bytes,
      Self::Replaying(replaying) => replaying.retained_bytes(),
      Self::StreamingHuge(huge) => huge.retained_bytes(),
    }
  }
}

/// Derived: raw text byte budget for one framed wave of `svn_import` (W13.2-D1, R3). Targets one
/// content-store window per live `BulkPool` worker so every helper receives work, strictly bounded
/// by half the batch texts bound (`staging::texts_bound`), half the import room (`room_of`), and
/// half the shard's admittable room (no `.max(window)` floor so tight-budget texts stream directly
/// via `StreamingHuge` with zero double-charging).
fn wave_budget_bytes(state: &mut ShardState, id: RepositoryId) -> u64 {
  let window = state
    .vcs_stores
    .content()
    .map_or(state.config.copy_slice_bytes(), |store| {
      u64::try_from(store.window()).unwrap_or(u64::MAX)
    })
    .max(1);
  let workers = u64::try_from(crate::bulk_pool::worker_count().max(1)).unwrap_or(1);
  let target = window.saturating_mul(workers);
  // Derived: keep wave raw + pre-hashed bytes inside half the batch texts bound and half the room.
  let texts_cap = crate::repository::svn_commit::staging::texts_bound(state, id).bytes / 2;
  let room_cap = room_of(state) / 2;
  let admittable_cap = state.store.admittable() / 2;
  target.min(texts_cap).min(room_cap).min(admittable_cap)
}

/// Frames dump events and raw text/delta payloads from `Importing::reader` up to `wave_budget_bytes`
/// or `deadline`.
fn frame_wave_unit(
  state: &mut ShardState,
  id: RepositoryId,
  importing: &mut Importing,
  mut framing: FramingState,
  deadline: u64,
) -> Result<Unit, LoadFailed> {
  let slice = usize::try_from(state.config.copy_slice_bytes()).unwrap_or(usize::MAX);
  let budget = wave_budget_bytes(state, id);
  loop {
    importing.fill(slice)?;
    match step_frame_reader(importing, &mut framing, (budget, slice)) {
      Ok(FrameStep::Continue) => {
        if slates_rt::futures::now_ns() >= deadline {
          state.count(IMPORT_PAUSES, 1);
          importing.wave = Some(WaveState::Framing(framing));
          return Ok(Unit::More);
        }
      }
      Ok(FrameStep::NeedMore) => {
        if slates_rt::futures::now_ns() >= deadline {
          importing.wave = Some(WaveState::Framing(framing));
          return Ok(Unit::More);
        }
      }
      Ok(FrameStep::Ready) => {
        return Ok(finish_framing(importing, framing.batch));
      }
      Err(err) => {
        return finish_framing_error(state, importing, framing, err);
      }
    }
  }
}

/// Outcome of one reader step inside [`frame_wave_unit`].
enum FrameStep {
  Continue,
  NeedMore,
  Ready,
}

/// Advances `importing.reader` by one event into `framing`.
fn step_frame_reader(
  importing: &mut Importing,
  framing: &mut FramingState,
  (budget, slice): (u64, usize),
) -> Result<FrameStep, DumpError> {
  let Importing {
    reader,
    buffer,
    ended,
    needed,
    pushed_node,
    ..
  } = importing;
  let step = match reader.read(buffer, *ended)? {
    Read::Event { event, consumed } => {
      let action = record_framed_event(pushed_node, framing, event, (budget, slice));
      (consumed, Some(action))
    }
    Read::NeedMore {
      consumed,
      needed: need,
    } => {
      *needed = need;
      (consumed, None)
    }
    Read::End => {
      framing.batch.push_event(FramedEvent::End);
      return Ok(FrameStep::Ready);
    }
  };
  importing.consume(step.0);
  match step.1 {
    None => Ok(FrameStep::NeedMore),
    Some(action) => Ok(action),
  }
}

/// Records one decoded `Event` from `Reader::with_deferred_digests` into `framing`.
fn record_framed_event(
  pushed_node: &mut Option<NodeHeader>,
  framing: &mut FramingState,
  event: Event<'_>,
  (budget, slice): (u64, usize),
) -> FrameStep {
  match event {
    Event::Format(format) => {
      framing.batch.push_event(FramedEvent::Format(format));
      FrameStep::Continue
    }
    Event::Uuid(uuid) => {
      framing.batch.push_event(FramedEvent::Uuid(uuid));
      FrameStep::Continue
    }
    Event::Revision(header) => {
      framing.in_properties = header.properties.is_some();
      framing.batch.push_event(FramedEvent::Revision(header));
      check_wave_cutoff(framing, budget)
    }
    Event::Node(header) => record_framed_node(pushed_node, framing, header, (budget, slice)),
    Event::Property(prop) => record_framed_property(framing, prop),
    Event::PropertiesEnd => {
      framing.in_properties = false;
      framing.batch.push_event(FramedEvent::PropertiesEnd);
      check_wave_cutoff(framing, budget)
    }
    Event::Text(piece) => record_framed_text(framing, piece),
    Event::TextEnd => {
      framing.open_text = None;
      check_wave_cutoff(framing, budget)
    }
    Event::Delta(_) | Event::Window(_) => FrameStep::Continue,
  }
}

/// Appends one decoded property event into `framing`.
fn record_framed_property(framing: &mut FramingState, prop: Property<'_>) -> FrameStep {
  let ev = match prop {
    Property::Set { name, value } => FramedEvent::PropertySet {
      name: name.to_vec(),
      value: value.to_vec(),
    },
    Property::Delete { name } => FramedEvent::PropertyDelete {
      name: name.to_vec(),
    },
  };
  framing.batch.push_event(ev);
  FrameStep::Continue
}

/// Appends one decoded text slice to the currently open [`RawText`] slot.
fn record_framed_text(framing: &mut FramingState, piece: &[u8]) -> FrameStep {
  if let Some(slot) = framing.open_text
    && let Some(raw) = framing.batch.texts.get_mut(slot)
  {
    raw.raw.extend_from_slice(piece);
    framing.batch.bytes = framing
      .batch
      .bytes
      .saturating_add(u64::try_from(piece.len()).unwrap_or(u64::MAX));
  }
  FrameStep::Continue
}

/// Records a framed [`NodeHeader`], deferring a single oversized text (> `budget`) to direct
/// streaming once prior events replay.
fn record_framed_node(
  pushed_node: &mut Option<NodeHeader>,
  framing: &mut FramingState,
  header: NodeHeader,
  (budget, slice): (u64, usize),
) -> FrameStep {
  if header
    .text
    .as_ref()
    .is_some_and(|section| section.length > budget)
  {
    *pushed_node = Some(header);
    framing.batch.huge_next = true;
    return FrameStep::Ready;
  }
  framing.in_properties = header.properties.is_some();
  let text_slot = header.text.map(|section| {
    let slot = framing.batch.texts.len();
    let reserve = usize::try_from(section.length).unwrap_or(slice).min(slice);
    framing.batch.texts.push(RawText {
      section,
      raw: Vec::with_capacity(reserve),
      incomplete_error: None,
    });
    framing.batch.bytes = framing
      .batch
      .bytes
      .saturating_add(u64::try_from(core::mem::size_of::<RawText>()).unwrap_or(u64::MAX));
    framing.open_text = Some(slot);
    slot
  });
  framing
    .batch
    .push_event(FramedEvent::Node { header, text_slot });
  check_wave_cutoff(framing, budget)
}

/// Cuts off the wave between complete records once buffered bytes reach `budget` (including
/// metadata-only and empty-revision waves where `batch.texts` is empty).
fn check_wave_cutoff(framing: &FramingState, budget: u64) -> FrameStep {
  if framing.open_text.is_none() && !framing.in_properties && framing.batch.bytes >= budget {
    FrameStep::Ready
  } else {
    FrameStep::Continue
  }
}

/// Moves a completed [`FramedBatch`] into `PendingPrepare` (when it carries texts) or straight into
/// `Replaying` (when it has no texts to hash).
fn finish_framing(importing: &mut Importing, batch: FramedBatch) -> Unit {
  if batch.texts.is_empty() {
    if batch.events.is_empty() && batch.huge_next {
      if let Some(header) = importing.pushed_node.take() {
        importing.wave = Some(WaveState::StreamingHuge(Box::new(HugeTextState::new(
          header,
        ))));
      }
      return Unit::More;
    }
    importing.wave = Some(WaveState::Replaying(ReplayingWave {
      events: batch.events.into(),
      outcomes: Vec::new(),
      bytes: batch.bytes,
      trailing_error: batch.trailing_error,
      pending_slot: None,
      fallback_delta: None,
      fallback_in_properties: false,
      huge_next: batch.huge_next,
    }));
    return Unit::More;
  }
  importing.wave = Some(WaveState::PendingPrepare(batch));
  Unit::Owed
}

/// Handles a [`DumpError`] hit during framing: fails immediately when no earlier events were
/// framed, otherwise records the error at the end of the wave so earlier revisions commit and land
/// in exact stream order first.
fn finish_framing_error(
  state: &ShardState,
  importing: &mut Importing,
  mut framing: FramingState,
  err: DumpError,
) -> Result<Unit, LoadFailed> {
  if framing.batch.events.is_empty() {
    let refusal = importing
      .importer
      .record_refusal(MigrationRefusal::Stream(err));
    return Err(refused(state, refusal, importing.importer.loading()));
  }
  if let Some(slot) = framing.open_text.take()
    && let Some(raw) = framing.batch.texts.get_mut(slot)
  {
    raw.incomplete_error = Some(err);
  }
  framing.batch.trailing_error = Some(err);
  Ok(finish_framing(importing, framing.batch))
}

/// Where a path's text comes from at a point in the framed wave (topological base resolver).
#[derive(Clone, Debug)]
enum PathText {
  InBatch(usize),
  Committed { rev: u64, path: String },
  Empty,
  Deferred,
}

/// Chronological directory copy/clear operations within a wave's virtual tree.
#[derive(Clone)]
enum DirOp {
  Clear(String),
  CopyCommitted {
    dst: String,
    rev: u64,
    src: String,
  },
  CopyInBatch {
    dst: String,
    src_rev: u64,
    src: String,
  },
}

/// Lightweight virtual tree tracking path -> text producer across revisions inside one wave.
#[derive(Clone, Default)]
struct VirtualTree {
  files: BTreeMap<String, Option<PathText>>,
  dir_ops: Vec<DirOp>,
}

impl VirtualTree {
  /// Marks `prefix` and everything beneath it cleared/deleted.
  fn clear_prefix(&mut self, prefix: &str) {
    self
      .files
      .retain(|path, _| !path_at_or_beneath(path, prefix));
    self.dir_ops.push(DirOp::Clear(prefix.to_owned()));
  }

  /// Resolves `path`'s current [`PathText`] against `self`, earlier in-wave revision `snapshots`,
  /// committed `youngest`, and `open_dir_dirty` (checked in `O(path_depth)`). Bounded by
  /// `snapshots.len() + 1` steps (strictly acyclic).
  fn resolve(
    &self,
    path: &str,
    snapshots: &BTreeMap<u64, VirtualTree>,
    youngest: u64,
    open_dir_dirty: &BTreeSet<String>,
  ) -> PathText {
    let mut current_tree = self;
    let mut current_path = path.to_owned();
    let max_hops = snapshots.len().saturating_add(1);
    for _ in 0..max_hops {
      if let Some(entry) = current_tree.files.get(&current_path) {
        return entry.clone().unwrap_or(PathText::Deferred);
      }
      match match_dir_op(&current_tree.dir_ops, &current_path) {
        None => {
          return resolve_unmatched_dir(open_dir_dirty, youngest, current_path);
        }
        Some(DirMatch::Cleared) => return PathText::Deferred,
        Some(DirMatch::Committed { rev, mapped }) => {
          return PathText::Committed { rev, path: mapped };
        }
        Some(DirMatch::InBatch { src_rev, mapped }) => {
          let Some(snap) = snapshots.get(&src_rev) else {
            return PathText::Deferred;
          };
          current_tree = snap;
          current_path = mapped;
        }
      }
    }
    PathText::Deferred
  }
}

/// Resolves a path unmatched by in-wave `dir_ops`: `Deferred` if any ancestor was structurally
/// mutated earlier in the open revision (`O(path_depth)`), else `Committed` at `youngest`.
fn resolve_unmatched_dir(dirty: &BTreeSet<String>, youngest: u64, path: String) -> PathText {
  if has_dirty_ancestor(dirty, &path) {
    PathText::Deferred
  } else {
    PathText::Committed {
      rev: youngest,
      path,
    }
  }
}

/// Checks in `O(path_depth)` whether `path` or any ancestor directory of `path` is in `dirty`.
fn has_dirty_ancestor(dirty: &BTreeSet<String>, path: &str) -> bool {
  if dirty.is_empty() {
    return false;
  }
  if dirty.contains("/") || dirty.contains(path) {
    return true;
  }
  let mut cursor = path;
  while let Some((parent, _)) = cursor.rsplit_once('/')
    && !parent.is_empty()
  {
    if dirty.contains(parent) {
      return true;
    }
    cursor = parent;
  }
  false
}

/// Result of matching `path` against a tree's chronological [`DirOp`]s.
enum DirMatch {
  Cleared,
  Committed { rev: u64, mapped: String },
  InBatch { src_rev: u64, mapped: String },
}

/// Finds the latest [`DirOp`] covering `path` and rewrites `path` into the source tree if copied.
fn match_dir_op(ops: &[DirOp], path: &str) -> Option<DirMatch> {
  for op in ops.iter().rev() {
    match op {
      DirOp::Clear(prefix) if path_at_or_beneath(path, prefix) => return Some(DirMatch::Cleared),
      DirOp::CopyCommitted { dst, rev, src } if path_at_or_beneath(path, dst) => {
        return Some(DirMatch::Committed {
          rev: *rev,
          mapped: remap_path(path, dst, src),
        });
      }
      DirOp::CopyInBatch { dst, src_rev, src } if path_at_or_beneath(path, dst) => {
        return Some(DirMatch::InBatch {
          src_rev: *src_rev,
          mapped: remap_path(path, dst, src),
        });
      }
      _ => {}
    }
  }
  None
}

/// Whether `path` equals `prefix` or stands beneath `prefix/`.
fn path_at_or_beneath(path: &str, prefix: &str) -> bool {
  if prefix == "/" {
    return true;
  }
  path == prefix || (path.starts_with(prefix) && path.as_bytes().get(prefix.len()) == Some(&b'/'))
}

/// Remaps `path` under `dst` to its corresponding path under `src`.
fn remap_path(path: &str, dst: &str, src: &str) -> String {
  let suffix = if dst == "/" {
    path.strip_prefix('/').unwrap_or(path)
  } else {
    path
      .strip_prefix(dst)
      .and_then(|rest| rest.strip_prefix('/'))
      .unwrap_or("")
  };
  if suffix.is_empty() {
    src.to_owned()
  } else if src == "/" {
    format!("/{suffix}")
  } else {
    format!("{src}/{suffix}")
  }
}

/// Resolved execution plan for one slot in a [`FramedBatch`].
enum SlotPlan {
  /// Whole text (independent, Wave 0).
  Whole { skipped: bool },
  /// `svndiff` delta in a skipped resumed revision (syntax check only, Wave 0).
  SkippedDelta,
  /// `svndiff` delta against the empty base (independent, Wave 0).
  DeltaEmpty,
  /// `svndiff` delta against an already-committed text in `repository` (Wave 0).
  DeltaCommitted { identity: ContentIdentity, len: u64 },
  /// `svndiff` delta against an earlier slot `pred` in this same wave (Wave `depth[pred] + 1`).
  DeltaInBatch { pred: usize },
  /// Statically unresolvable delta base -> replay raw bytes via `Importer` fallback.
  Fallback,
  /// Mid-text stream error recorded during framing.
  Incomplete(DumpError),
}

/// Topological wave schedule for a [`FramedBatch`], with cumulative committed-base fetch and
/// per-slot base-clone bytes bounded by `wave_budget_bytes`.
struct WavePlan {
  plans: Vec<SlotPlan>,
  waves: Vec<Vec<usize>>,
  /// Unique Wave-0 committed bases admitted within budget: `(identity, len, slot_uses)`.
  committed_bases: Vec<(ContentIdentity, u64, usize)>,
  /// Remaining base-clone byte budget for `DeltaInBatch` slots in Wave 1..K.
  remaining_base_budget: u64,
}

/// Builds the topological wave plan for `batch` against `records` and any paths already touched in
/// the currently open revision before this wave, enforcing `wave_budget` on committed base fetches
/// plus per-slot committed base clones.
///
/// Seeds `VirtualTree` with `open_touched` and checks `open_dir_dirty` in `O(path_depth)` during
/// resolution so dirty paths/prefixes from the uncommitted open revision resolve to
/// `PathText::Deferred` (`SlotPlan::Fallback`) across `open_rev`, `open_rev + 1`, ..., and inside
/// `snapshots[open_rev]` until overwritten by a later event in this wave.
fn plan_waves(
  records: &slates_svn::migration::Repository,
  batch: &FramedBatch,
  open_rev: Option<u64>,
  (open_touched, open_dir_dirty): (&BTreeSet<String>, &BTreeSet<String>),
  wave_budget: u64,
) -> WavePlan {
  let youngest = records.youngest();
  let mut snapshots: BTreeMap<u64, VirtualTree> = BTreeMap::new();
  let mut tree = VirtualTree::default();
  for path in open_touched {
    tree.files.insert(path.clone(), None);
  }
  let mut current_rev = open_rev;
  let mut plans: Vec<Option<SlotPlan>> = (0..batch.texts.len()).map(|_| None).collect();
  for ev in &batch.events {
    match ev {
      FramedEvent::Revision(rev) => {
        if let Some(prev) = current_rev
          && prev > youngest
        {
          snapshots.insert(prev, tree.clone());
        }
        current_rev = Some(rev.number);
      }
      FramedEvent::Node { header, text_slot } => {
        let rev = current_rev.unwrap_or(0);
        let skipped = rev <= youngest;
        plan_node_event(
          records,
          (youngest, rev, skipped),
          (&mut tree, &snapshots, open_dir_dirty),
          (header, *text_slot),
          (&batch.texts, &mut plans),
        );
      }
      _ => {}
    }
  }
  finalize_wave_plan(plans, wave_budget)
}

/// Updates `tree` for one node event and assigns its [`SlotPlan`] when `text_slot` is `Some`.
fn plan_node_event(
  records: &slates_svn::migration::Repository,
  (youngest, rev, skipped): (u64, u64, bool),
  (tree, snapshots, open_dir_dirty): (
    &mut VirtualTree,
    &BTreeMap<u64, VirtualTree>,
    &BTreeSet<String>,
  ),
  (header, text_slot): (&NodeHeader, Option<usize>),
  (texts, plans): (&[RawText], &mut [Option<SlotPlan>]),
) {
  if skipped {
    assign_skipped_plan(text_slot, texts, plans);
    return;
  }
  let Some(path) = Importer::canonicalize_path(&header.path) else {
    assign_fallback_or_incomplete(text_slot, texts, plans);
    return;
  };
  let base_before = apply_virtual_node(
    tree,
    (snapshots, open_dir_dirty),
    (youngest, rev),
    (&path, header),
  );
  let Some(slot) = text_slot else {
    return;
  };
  let Some(raw) = texts.get(slot) else {
    return;
  };
  let resolved = resolve_slot_plan(records, raw, base_before);
  if let Some(entry) = plans.get_mut(slot) {
    *entry = Some(resolved);
  }
  tree.files.insert(path, Some(PathText::InBatch(slot)));
}

/// Assigns a skipped-revision slot plan (`Whole { skipped: true }`, `SkippedDelta`, or `Incomplete`).
fn assign_skipped_plan(
  text_slot: Option<usize>,
  texts: &[RawText],
  plans: &mut [Option<SlotPlan>],
) {
  if let Some(slot) = text_slot
    && let Some(raw) = texts.get(slot)
    && let Some(plan) = plans.get_mut(slot)
  {
    *plan = Some(if let Some(err) = raw.incomplete_error {
      SlotPlan::Incomplete(err)
    } else if raw.section.delta.is_some() {
      SlotPlan::SkippedDelta
    } else {
      SlotPlan::Whole { skipped: true }
    });
  }
}

/// Assigns `Incomplete` or `Fallback` when a node path could not be canonicalized.
fn assign_fallback_or_incomplete(
  text_slot: Option<usize>,
  texts: &[RawText],
  plans: &mut [Option<SlotPlan>],
) {
  if let Some(slot) = text_slot
    && let Some(raw) = texts.get(slot)
    && let Some(entry) = plans.get_mut(slot)
  {
    *entry = Some(match raw.incomplete_error {
      Some(err) => SlotPlan::Incomplete(err),
      None if raw.section.delta.is_none() => SlotPlan::Whole { skipped: false },
      None => SlotPlan::Fallback,
    });
  }
}

/// Applies `header`'s structural tree mutation to `tree` and returns the node's pre-text base.
fn apply_virtual_node(
  tree: &mut VirtualTree,
  (snapshots, open_dir_dirty): (&BTreeMap<u64, VirtualTree>, &BTreeSet<String>),
  (youngest, rev): (u64, u64),
  (path, header): (&str, &NodeHeader),
) -> PathText {
  match header.action {
    NodeAction::Delete => {
      tree.clear_prefix(path);
      PathText::Deferred
    }
    NodeAction::Change => tree.resolve(path, snapshots, youngest, open_dir_dirty),
    NodeAction::Add | NodeAction::Replace => {
      if header.action == NodeAction::Replace {
        tree.clear_prefix(path);
      }
      apply_virtual_add(
        tree,
        (snapshots, open_dir_dirty),
        (youngest, rev),
        (path, header),
      )
    }
  }
}

/// Applies an `Add` or `Replace` node (with optional `copy_from`) to `tree`.
fn apply_virtual_add(
  tree: &mut VirtualTree,
  (snapshots, open_dir_dirty): (&BTreeMap<u64, VirtualTree>, &BTreeSet<String>),
  (youngest, rev): (u64, u64),
  (path, header): (&str, &NodeHeader),
) -> PathText {
  let Some(copy) = &header.copy_from else {
    if header.kind == Some(NodeKind::Directory) {
      tree.clear_prefix(path);
      return PathText::Deferred;
    }
    tree.files.insert(path.to_owned(), Some(PathText::Empty));
    return PathText::Empty;
  };
  let Some(src_path) = Importer::canonicalize_path(&copy.path) else {
    return PathText::Deferred;
  };
  if copy.revision >= rev {
    return PathText::Deferred;
  }
  if header.kind == Some(NodeKind::Directory) {
    apply_virtual_dir_copy(tree, (youngest, copy.revision), (path, src_path));
    return PathText::Deferred;
  }
  apply_virtual_file_copy(
    tree,
    (snapshots, open_dir_dirty),
    (youngest, copy.revision),
    (path, src_path),
  )
}

/// Applies a directory copy into `tree`, replacing any earlier entries under `dst`.
fn apply_virtual_dir_copy(
  tree: &mut VirtualTree,
  (youngest, copy_rev): (u64, u64),
  (dst, src): (&str, String),
) {
  tree.files.retain(|path, _| !path_at_or_beneath(path, dst));
  let op = if copy_rev <= youngest {
    DirOp::CopyCommitted {
      dst: dst.to_owned(),
      rev: copy_rev,
      src,
    }
  } else {
    DirOp::CopyInBatch {
      dst: dst.to_owned(),
      src_rev: copy_rev,
      src,
    }
  };
  tree.dir_ops.push(op);
}

/// Resolves a file copy source at `copy_rev` and records it at `dst` in `tree`.
fn apply_virtual_file_copy(
  tree: &mut VirtualTree,
  (snapshots, open_dir_dirty): (&BTreeMap<u64, VirtualTree>, &BTreeSet<String>),
  (youngest, copy_rev): (u64, u64),
  (dst, src): (&str, String),
) -> PathText {
  let base = if copy_rev <= youngest {
    PathText::Committed {
      rev: copy_rev,
      path: src,
    }
  } else {
    snapshots.get(&copy_rev).map_or(PathText::Deferred, |snap| {
      snap.resolve(&src, snapshots, youngest, open_dir_dirty)
    })
  };
  tree.files.insert(dst.to_owned(), Some(base.clone()));
  base
}

/// Converts a resolved [`PathText`] into a concrete [`SlotPlan`] for `raw`.
fn resolve_slot_plan(
  records: &slates_svn::migration::Repository,
  raw: &RawText,
  base: PathText,
) -> SlotPlan {
  if let Some(err) = raw.incomplete_error {
    return SlotPlan::Incomplete(err);
  }
  if raw.section.delta.is_none() {
    return SlotPlan::Whole { skipped: false };
  }
  match base {
    PathText::Empty => SlotPlan::DeltaEmpty,
    PathText::InBatch(pred) => SlotPlan::DeltaInBatch { pred },
    PathText::Committed { rev, path } => match records.index().node(&path, rev) {
      Ok(Some(node)) if node.kind() == NodeKind::File => match node.text() {
        Some(text) => SlotPlan::DeltaCommitted {
          identity: text.identity,
          len: text.size,
        },
        None => SlotPlan::DeltaEmpty,
      },
      _ => SlotPlan::Fallback,
    },
    PathText::Deferred => SlotPlan::Fallback,
  }
}

/// Computes topological wave depths and budget-bounded Wave-0 committed bases from per-slot plans.
/// Every admitted `DeltaCommitted` slot charges its base length (1 fetch + 1 clone per extra slot,
/// with the last slot moving the fetched base without cloning) against `wave_budget`; slots that
/// would exceed `wave_budget` (and their `DeltaInBatch` dependents) degrade cleanly to `Fallback`.
fn finalize_wave_plan(raw_plans: Vec<Option<SlotPlan>>, wave_budget: u64) -> WavePlan {
  let count = raw_plans.len();
  let mut plans: Vec<SlotPlan> = Vec::with_capacity(count);
  let mut depths = vec![0usize; count];
  let mut committed_uses: BTreeMap<ContentIdentity, (u64, usize)> = BTreeMap::new();
  let mut committed_base_bytes = 0u64;
  let mut waves: Vec<Vec<usize>> = Vec::new();
  for (slot, raw_plan) in raw_plans.into_iter().enumerate() {
    let plan = admit_slot_plan(
      raw_plan.unwrap_or(SlotPlan::Fallback),
      &plans,
      &mut committed_uses,
      (&mut committed_base_bytes, wave_budget),
    );
    let depth = match plan {
      SlotPlan::DeltaInBatch { pred } => depths.get(pred).copied().unwrap_or(0).saturating_add(1),
      _ => 0,
    };
    plans.push(plan);
    push_wave_slot(&mut depths, &mut waves, slot, depth);
  }
  WavePlan {
    plans,
    waves,
    committed_bases: committed_uses
      .into_iter()
      .map(|(identity, (len, uses))| (identity, len, uses))
      .collect(),
    remaining_base_budget: wave_budget.saturating_sub(committed_base_bytes),
  }
}

/// Records `slot`'s topological `depth` and appends `slot` to `waves[depth]`.
fn push_wave_slot(depths: &mut [usize], waves: &mut Vec<Vec<usize>>, slot: usize, depth: usize) {
  if let Some(entry) = depths.get_mut(slot) {
    *entry = depth;
  }
  if waves.len() <= depth {
    waves.resize_with(depth.saturating_add(1), Vec::new);
  }
  if let Some(wave) = waves.get_mut(depth) {
    wave.push(slot);
  }
}

/// Admits one slot plan within `wave_budget` for committed-base fetch/clone fan-out, degrading any
/// over-budget committed delta (or any `DeltaInBatch` whose predecessor degraded) to `Fallback`.
fn admit_slot_plan(
  plan: SlotPlan,
  admitted: &[SlotPlan],
  committed_uses: &mut BTreeMap<ContentIdentity, (u64, usize)>,
  (committed_base_bytes, wave_budget): (&mut u64, u64),
) -> SlotPlan {
  match plan {
    SlotPlan::DeltaCommitted { identity, len } => {
      let Some(next) = committed_base_bytes.checked_add(len) else {
        return SlotPlan::Fallback;
      };
      if next > wave_budget {
        return SlotPlan::Fallback;
      }
      *committed_base_bytes = next;
      committed_uses
        .entry(identity)
        .and_modify(|(_, uses)| *uses = uses.saturating_add(1))
        .or_insert((len, 1));
      SlotPlan::DeltaCommitted { identity, len }
    }
    SlotPlan::DeltaInBatch { pred } => {
      if matches!(admitted.get(pred), Some(SlotPlan::Fallback)) {
        SlotPlan::Fallback
      } else {
        SlotPlan::DeltaInBatch { pred }
      }
    }
    other => other,
  }
}

/// Takes a `PendingPrepare` wave from repository `id` after confirming `subversion_records` is
/// live, returning the framed batch, its budget-bounded topological plan, and execution bounds.
fn take_pending_wave(
  state: &mut ShardState,
  id: RepositoryId,
) -> Option<(FramedBatch, WavePlan, (usize, usize, u64))> {
  state.vcs_stores.subversion_records(id)?;
  let has_pending = state
    .vcs_stores
    .svn_imports
    .get(&id)
    .is_some_and(|importing| matches!(importing.wave, Some(WaveState::PendingPrepare(_))));
  if !has_pending {
    return None;
  }
  let wave_budget = wave_budget_bytes(state, id);
  let window = state.vcs_stores.content().map_or(
    usize::try_from(state.config.copy_slice_bytes()).unwrap_or(usize::MAX),
    |store| store.window(),
  );
  let (batch, admission) = {
    let importing = state.vcs_stores.svn_imports.get_mut(&id)?;
    let Some(WaveState::PendingPrepare(batch)) = importing.wave.take() else {
      return None;
    };
    (batch, importing.admission_bytes)
  };
  let importing = state.vcs_stores.svn_imports.get(&id)?;
  let records = state.vcs_stores.subversion_records(id)?;
  let plan = plan_waves(
    records,
    &batch,
    importing.importer.loading(),
    (&importing.open_rev_touched, &importing.open_rev_dir_dirty),
    wave_budget,
  );
  Some((batch, plan, (window, admission, wave_budget)))
}

/// Prepares a pending [`FramedBatch`] across topological `BulkPool` waves (W13.2-D1).
async fn prepare_owed_wave(id: RepositoryId) -> Option<Result<(), LoadFailed>> {
  let taken = crate::state::with_state(|state| take_pending_wave(state, id))?;
  let Some((batch, plan, (window, admission, wave_budget))) = taken else {
    return Some(Ok(()));
  };
  let committed = fetch_committed_bases(id, &plan.committed_bases, wave_budget).await?;
  let (outcomes, parallel_bytes) = execute_topological_waves(
    batch.texts,
    &plan,
    committed,
    (window, admission, wave_budget),
  )
  .await;
  let retained_events = batch
    .events
    .iter()
    .fold(0u64, |acc, ev| acc.saturating_add(ev.retained_bytes()));
  let retained_outcomes = outcomes.iter().fold(0u64, |acc, out| {
    acc.saturating_add(out.as_ref().map_or(0, texts::TextOutcome::retained_bytes))
  });
  let replaying = ReplayingWave {
    events: batch.events.into(),
    outcomes,
    bytes: retained_events.saturating_add(retained_outcomes),
    trailing_error: batch.trailing_error,
    pending_slot: None,
    fallback_delta: None,
    fallback_in_properties: false,
    huge_next: batch.huge_next,
  };
  crate::state::with_state(|state| {
    if parallel_bytes > 0 {
      state.count(SVN_IMPORT_PARALLEL_BYTES, parallel_bytes);
    }
    if let Some(importing) = state.vcs_stores.svn_imports.get_mut(&id) {
      importing.wave = Some(WaveState::Replaying(replaying));
    }
    Ok(())
  })
}

/// Fetches all budget-admitted unique Wave-0 committed bases (from RAM first, else through the
/// node's store), re-verifying actual byte footprints (`bytes.len() * uses`) against `budget` as a
/// boundary check so fetched + cloned base bytes never exceed `wave_budget_bytes`.
async fn fetch_committed_bases(
  id: RepositoryId,
  bases: &[(ContentIdentity, u64, usize)],
  budget: u64,
) -> Option<BTreeMap<ContentIdentity, (Vec<u8>, usize)>> {
  let mut found = BTreeMap::new();
  let mut used_bytes = 0u64;
  let mut missing = Vec::new();
  crate::state::with_state(|state| {
    for &(identity, len, uses) in bases {
      if let Some(bytes) = base_in_ram(state, id, &identity) {
        admit_fetched_base(
          &mut found,
          (&mut used_bytes, budget),
          (identity, uses),
          bytes,
        );
      } else {
        missing.push((identity, len, uses));
      }
    }
  })?;
  for (identity, len, uses) in missing {
    let brought = super::svn_texts::bring_whole(id, identity, len).await;
    crate::state::with_state(|state| {
      admit_brought_base(
        state,
        id,
        &mut found,
        (&mut used_bytes, budget),
        (identity, uses, brought),
      );
    })?;
  }
  Some(found)
}

/// Admits a brought committed base into `found` within `budget` and returns its temporary bring hold.
fn admit_brought_base(
  state: &mut ShardState,
  id: RepositoryId,
  found: &mut BTreeMap<ContentIdentity, (Vec<u8>, usize)>,
  (used_bytes, budget): (&mut u64, u64),
  (identity, uses, brought): (ContentIdentity, usize, bool),
) {
  if !brought {
    return;
  }
  if let Some(bytes) = base_in_ram(state, id, &identity) {
    admit_fetched_base(found, (used_bytes, budget), (identity, uses), bytes);
  }
  crate::vcs_store::name_holds::give_back_brought(state, &[identity]);
}

/// Inserts a fetched committed base into `found` only if its actual fetch + clone footprint fits
/// inside `budget`; otherwise drops it so dependent slots degrade cleanly to `Fallback`.
fn admit_fetched_base(
  found: &mut BTreeMap<ContentIdentity, (Vec<u8>, usize)>,
  (used_bytes, budget): (&mut u64, u64),
  (identity, uses): (ContentIdentity, usize),
  bytes: Vec<u8>,
) {
  let actual = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
  let fanout = u64::try_from(uses.max(1)).unwrap_or(u64::MAX);
  let Some(next) = actual
    .checked_mul(fanout)
    .and_then(|footprint| used_bytes.checked_add(footprint))
  else {
    return;
  };
  if next <= budget {
    *used_bytes = next;
    found.insert(identity, (bytes, uses));
  }
}

/// One self-contained job dispatched to `BulkPool` inside a topological wave.
enum WaveJob {
  Whole {
    slot: usize,
    raw: Vec<u8>,
    expected: (
      Option<slates_svn::dump::Md5>,
      Option<slates_svn::dump::Sha1>,
    ),
    skipped: bool,
  },
  Delta {
    slot: usize,
    raw: Vec<u8>,
    base: Vec<u8>,
    expected: (
      Option<slates_svn::dump::Md5>,
      Option<slates_svn::dump::Sha1>,
    ),
    skipped: bool,
  },
}

/// Mutable state threaded across bounded sub-waves of [`execute_topological_waves`], enforcing ONE
/// cumulative `wave_budget_bytes` ceiling over base clones and expanded delta targets.
struct WaveExecState {
  raw_slots: Vec<Option<RawText>>,
  outcomes: Vec<Option<texts::TextOutcome>>,
  committed: BTreeMap<ContentIdentity, (Vec<u8>, usize)>,
  parallel_bytes: u64,
  remaining_target_budget: usize,
  remaining_base_budget: u64,
}

/// Whether `plan` is a non-skipped delta that expands into a target buffer.
fn is_expanding_delta(plan: Option<&SlotPlan>) -> bool {
  matches!(
    plan,
    Some(SlotPlan::DeltaEmpty | SlotPlan::DeltaCommitted { .. } | SlotPlan::DeltaInBatch { .. })
  )
}

/// Sums raw bytes of non-skipped `Whole` texts already bounded by framing.
fn sum_whole_text_bytes(texts: &[RawText], plans: &[SlotPlan]) -> usize {
  texts
    .iter()
    .zip(plans.iter())
    .filter(|(_, plan)| matches!(plan, SlotPlan::Whole { skipped: false }))
    .fold(0usize, |acc, (raw, _)| acc.saturating_add(raw.raw.len()))
}

/// Executes all topological waves in `plan` in wave order (`Wave 0`, `Wave 1`, ..., `Wave K`) via
/// bounded `O(workers)` sub-waves on `crate::bulk_pool::run_batch`, keeping cumulative base clones
/// and cumulative expanded target bytes strictly within `wave_budget`.
async fn execute_topological_waves(
  texts: Vec<RawText>,
  plan: &WavePlan,
  committed: BTreeMap<ContentIdentity, (Vec<u8>, usize)>,
  (window, admission, wave_budget): (usize, usize, u64),
) -> (Vec<Option<texts::TextOutcome>>, u64) {
  let count = texts.len();
  let whole_bytes = sum_whole_text_bytes(&texts, &plan.plans);
  let wave_budget_usize = usize::try_from(wave_budget).unwrap_or(usize::MAX);
  let mut exec = WaveExecState {
    raw_slots: texts.into_iter().map(Some).collect(),
    outcomes: (0..count).map(|_| None).collect(),
    committed,
    parallel_bytes: 0,
    remaining_target_budget: wave_budget_usize.saturating_sub(whole_bytes),
    remaining_base_budget: plan.remaining_base_budget,
  };
  let subwave_width = crate::bulk_pool::worker_count().max(1);
  for (depth, wave) in plan.waves.iter().enumerate() {
    run_topological_depth(
      &mut exec,
      wave,
      &plan.plans,
      (window, admission, subwave_width),
    )
    .await;
    if depth == 0 {
      exec.committed.clear();
    }
  }
  (exec.outcomes, exec.parallel_bytes)
}

/// Runs one topological depth layer, chunking expanding delta slots into `O(workers)` sub-waves so
/// every delta receives an exact cumulative share `remaining_target_budget / delta_slots` without
/// adding extra `run_batch` round-trips for whole-text or small-delta waves.
async fn run_topological_depth(
  exec: &mut WaveExecState,
  wave: &[usize],
  plans: &[SlotPlan],
  (window, admission, subwave_width): (usize, usize, usize),
) {
  let mut non_expanding = Vec::new();
  let mut expanding = Vec::new();
  for &slot in wave {
    if is_expanding_delta(plans.get(slot)) {
      expanding.push(slot);
    } else {
      non_expanding.push(slot);
    }
  }
  if expanding.len() <= subwave_width {
    run_subwave(exec, wave, plans, (window, admission)).await;
    return;
  }
  if !non_expanding.is_empty() {
    run_subwave(exec, &non_expanding, plans, (window, admission)).await;
  }
  for chunk in expanding.chunks(subwave_width) {
    run_subwave(exec, chunk, plans, (window, admission)).await;
  }
}

/// Builds and dispatches one bounded sub-wave to `BulkPool`, capping each active delta slot at
/// `remaining_target_budget / delta_jobs` and deducting actual expanded bytes on return.
async fn run_subwave(
  exec: &mut WaveExecState,
  slots: &[usize],
  plans: &[SlotPlan],
  (window, admission): (usize, usize),
) {
  let mut jobs = Vec::with_capacity(slots.len());
  for &slot in slots {
    build_wave_job(slot, exec, plans, &mut jobs);
  }
  if jobs.is_empty() {
    return;
  }
  let delta_jobs = jobs
    .iter()
    .filter(|job| matches!(job, WaveJob::Delta { skipped: false, .. }))
    .count();
  let per_slot_cap = exec
    .remaining_target_budget
    .checked_div(delta_jobs)
    .unwrap_or(0);
  let results = crate::bulk_pool::run_batch(jobs, move |job| {
    run_wave_job(job, window, admission, per_slot_cap)
  })
  .await;
  settle_subwave_results(exec, plans, results);
}

/// Runs one [`WaveJob`] on a `BulkPool` worker under `per_slot_cap`.
fn run_wave_job(
  job: WaveJob,
  window: usize,
  admission: usize,
  per_slot_cap: usize,
) -> (usize, texts::TextOutcome) {
  match job {
    WaveJob::Whole {
      slot,
      raw,
      expected,
      skipped,
    } => (slot, texts::hash_whole_text(raw, expected, window, skipped)),
    WaveJob::Delta {
      slot,
      raw,
      base,
      expected,
      skipped,
    } => (
      slot,
      texts::apply_and_hash_delta(
        raw,
        &base,
        expected,
        (window, admission, per_slot_cap),
        skipped,
      ),
    ),
  }
}

/// Stores sub-wave outcomes, updates `parallel_bytes`, and deducts actual expanded delta target
/// bytes from `exec.remaining_target_budget`.
fn settle_subwave_results(
  exec: &mut WaveExecState,
  plans: &[SlotPlan],
  results: Vec<(usize, texts::TextOutcome)>,
) {
  for (slot, outcome) in results {
    if let texts::TextOutcome::Ready { size, .. } = &outcome {
      exec.parallel_bytes = exec.parallel_bytes.saturating_add(*size);
      if is_expanding_delta(plans.get(slot)) {
        let spent = usize::try_from(*size).unwrap_or(usize::MAX);
        exec.remaining_target_budget = exec.remaining_target_budget.saturating_sub(spent);
      }
    }
    if let Some(entry) = exec.outcomes.get_mut(slot) {
      *entry = Some(outcome);
    }
  }
}

/// Dispatch verdict for one sub-wave slot: either a [`WaveJob`] to run in `BulkPool` or a boxed
/// immediate [`texts::TextOutcome`] recorded directly without spawning worker work.
enum SlotJob {
  Job(WaveJob),
  Outcome(Box<texts::TextOutcome>),
}

/// Builds one [`WaveJob`] for `slot` or fills its immediate outcome (`Incomplete`, `Fallback`, or
/// `SkippedAfterError`).
fn build_wave_job(
  slot: usize,
  exec: &mut WaveExecState,
  plans: &[SlotPlan],
  jobs: &mut Vec<WaveJob>,
) {
  let Some(raw) = exec.raw_slots.get_mut(slot).and_then(Option::take) else {
    return;
  };
  let expected = (raw.section.md5, raw.section.sha1);
  let built = match plans.get(slot) {
    Some(SlotPlan::Whole { skipped }) => SlotJob::Job(WaveJob::Whole {
      slot,
      raw: raw.raw,
      expected,
      skipped: *skipped,
    }),
    Some(SlotPlan::SkippedDelta) => SlotJob::Job(WaveJob::Delta {
      slot,
      raw: raw.raw,
      base: Vec::new(),
      expected,
      skipped: true,
    }),
    Some(SlotPlan::DeltaEmpty) => {
      build_empty_delta_job((slot, raw.raw, expected), exec.remaining_target_budget)
    }
    Some(SlotPlan::DeltaCommitted { identity, .. }) => build_committed_delta_job(
      (slot, raw.raw, expected),
      identity,
      &mut exec.committed,
      exec.remaining_target_budget,
    ),
    Some(SlotPlan::DeltaInBatch { pred }) => build_in_batch_delta_job(
      (slot, raw.raw, expected),
      *pred,
      &exec.outcomes,
      (
        &mut exec.remaining_base_budget,
        exec.remaining_target_budget,
      ),
    ),
    Some(SlotPlan::Incomplete(err)) => {
      SlotJob::Outcome(Box::new(texts::TextOutcome::StreamError(*err)))
    }
    Some(SlotPlan::Fallback) | None => {
      SlotJob::Outcome(Box::new(texts::TextOutcome::Fallback(raw.raw)))
    }
  };
  match built {
    SlotJob::Job(job) => jobs.push(job),
    SlotJob::Outcome(immediate) => {
      if let Some(entry) = exec.outcomes.get_mut(slot) {
        *entry = Some(*immediate);
      }
    }
  }
}

/// Builds an empty-base delta job if cumulative target budget remains, else degrades to `Fallback`.
fn build_empty_delta_job(
  (slot, raw, expected): (usize, Vec<u8>, (Option<Md5>, Option<Sha1>)),
  remaining_target_budget: usize,
) -> SlotJob {
  if remaining_target_budget == 0 {
    return SlotJob::Outcome(Box::new(texts::TextOutcome::Fallback(raw)));
  }
  SlotJob::Job(WaveJob::Delta {
    slot,
    raw,
    base: Vec::new(),
    expected,
    skipped: false,
  })
}

/// Takes or clones a pre-fetched Wave-0 committed base (moving on the last use to avoid copying),
/// degrading cleanly to `Fallback` if absent or when `remaining_target_budget == 0`.
fn build_committed_delta_job(
  (slot, raw, expected): (usize, Vec<u8>, (Option<Md5>, Option<Sha1>)),
  identity: &ContentIdentity,
  committed: &mut BTreeMap<ContentIdentity, (Vec<u8>, usize)>,
  remaining_target_budget: usize,
) -> SlotJob {
  if remaining_target_budget == 0 {
    drop_committed_use(committed, identity);
    return SlotJob::Outcome(Box::new(texts::TextOutcome::Fallback(raw)));
  }
  let Some(base) = take_or_clone_committed(committed, identity) else {
    return SlotJob::Outcome(Box::new(texts::TextOutcome::Fallback(raw)));
  };
  SlotJob::Job(WaveJob::Delta {
    slot,
    raw,
    base,
    expected,
    skipped: false,
  })
}

/// Decrements a committed base's remaining use count, freeing its buffer when the last use drops.
fn drop_committed_use(
  committed: &mut BTreeMap<ContentIdentity, (Vec<u8>, usize)>,
  identity: &ContentIdentity,
) {
  let remove = committed.get_mut(identity).is_some_and(|entry| {
    entry.1 = entry.1.saturating_sub(1);
    entry.1 == 0
  });
  if remove {
    committed.remove(identity);
  }
}

/// Moves `identity`'s buffer out of `committed` on its final use, or clones it while later Wave-0
/// slots still reference it.
fn take_or_clone_committed(
  committed: &mut BTreeMap<ContentIdentity, (Vec<u8>, usize)>,
  identity: &ContentIdentity,
) -> Option<Vec<u8>> {
  let entry = committed.get_mut(identity)?;
  if entry.1 <= 1 {
    return committed.remove(identity).map(|(bytes, _)| bytes);
  }
  entry.1 = entry.1.saturating_sub(1);
  Some(entry.0.clone())
}

/// Clones a Wave `< k` predecessor's verified bytes if both base-clone and target budgets allow,
/// else degrades cleanly to `Fallback` or `SkippedAfterError`.
fn build_in_batch_delta_job(
  (slot, raw, expected): (usize, Vec<u8>, (Option<Md5>, Option<Sha1>)),
  pred: usize,
  outcomes: &[Option<texts::TextOutcome>],
  (remaining_base_budget, remaining_target_budget): (&mut u64, usize),
) -> SlotJob {
  match outcomes.get(pred).and_then(Option::as_ref) {
    Some(texts::TextOutcome::Ready { data, .. }) => {
      let base_len = data.len();
      if remaining_target_budget == 0 || base_len > *remaining_base_budget {
        return SlotJob::Outcome(Box::new(texts::TextOutcome::Fallback(raw)));
      }
      *remaining_base_budget = remaining_base_budget.saturating_sub(base_len);
      SlotJob::Job(WaveJob::Delta {
        slot,
        raw,
        base: data.clone_bytes(),
        expected,
        skipped: false,
      })
    }
    Some(texts::TextOutcome::Fallback(_)) => {
      SlotJob::Outcome(Box::new(texts::TextOutcome::Fallback(raw)))
    }
    _ => SlotJob::Outcome(Box::new(texts::TextOutcome::SkippedAfterError)),
  }
}

/// Credits any drop in `importing`'s retained wave/buffer holding back to `state.store.budget`
/// before `within_budget` lends room so dropped wave outcomes never double-charge tight shard
/// budgets.
fn credit_excess_holding(state: &mut ShardState, importing: &mut Importing, wave_bytes: u64) {
  let live = importing.holding().saturating_add(wave_bytes);
  if live < importing.charged {
    let less = importing.charged.saturating_sub(live);
    state.store.budget.credit_retention(less);
    importing.charged = live;
  }
}

/// Replays pre-verified events and `HashedWindows` texts from `replaying` into `Importer` +
/// `ContentStore::put_object_hashed_windows` up to `deadline`.
fn replay_wave_unit(
  state: &mut ShardState,
  id: RepositoryId,
  importing: &mut Importing,
  mut replaying: ReplayingWave,
  deadline: u64,
) -> Result<Unit, LoadFailed> {
  credit_excess_holding(state, importing, replaying.retained_bytes());
  crate::vcs_store::lend_svn(state, id, 0);
  let lent = replaying
    .retained_bytes()
    .max(u64::try_from(importing.buffer.len()).unwrap_or(u64::MAX));
  let answer = crate::vcs_store::within_budget(state, lent, |stores| {
    let Some((records, store)) = stores.subversion_with_content(id) else {
      return Err(LoadFailed::NoStore);
    };
    Ok(replay_wave_inner(
      (records, store),
      importing,
      &mut replaying,
      deadline,
    ))
  });
  crate::vcs_store::settle_svn(state, id);
  credit_excess_holding(state, importing, replaying.retained_bytes());
  settle_replay_step(state, id, importing, replaying, answer?)
}

/// Inner replay step outcome before settling `WaveState` on `Importing`.
enum ReplayStep {
  Paused,
  Closing,
  Commit(Record),
  NeedBase(ContentIdentity),
  WaveDrained,
  StreamEnded,
}

/// Runs framed events & pre-verified text admissions in stream order until a revision commits,
/// `deadline` fires, a fallback base is needed, or the wave ends.
fn replay_wave_inner(
  (records, store): (
    &mut slates_svn::migration::Repository,
    &mut slates_vcs::ContentStore,
  ),
  importing: &mut Importing,
  replaying: &mut ReplayingWave,
  deadline: u64,
) -> Result<ReplayStep, MigrationRefusal> {
  if importing.importer.advance_pending(records)? {
    return Ok(ReplayStep::StreamEnded);
  }
  let mut spent = || slates_rt::futures::now_ns() >= deadline;
  loop {
    if let Some(step) = step_fallback_delta((records, store), importing, replaying, &mut spent)? {
      return Ok(step);
    }
    let Some(ev) = replaying.events.pop_front() else {
      if let Some(err) = replaying.trailing_error.take() {
        return Err(
          importing
            .importer
            .record_refusal(MigrationRefusal::Stream(err)),
        );
      }
      return Ok(ReplayStep::WaveDrained);
    };
    replaying.bytes = replaying.bytes.saturating_sub(ev.retained_bytes());
    if let Some(step) =
      apply_replayed_event((records, store), importing, replaying, ev, &mut spent)?
    {
      return Ok(step);
    }
    if importing.importer.closing() {
      return Ok(ReplayStep::Closing);
    }
    if spent() {
      return Ok(ReplayStep::Paused);
    }
  }
}

/// Applies one [`FramedEvent`] during replay, admitting pre-verified texts right after the node (or
/// after `PropertiesEnd` when the node also carries a property section).
fn apply_replayed_event(
  (records, store): (
    &mut slates_svn::migration::Repository,
    &mut slates_vcs::ContentStore,
  ),
  importing: &mut Importing,
  replaying: &mut ReplayingWave,
  ev: FramedEvent,
  spent: &mut dyn FnMut() -> bool,
) -> Result<Option<ReplayStep>, MigrationRefusal> {
  match ev {
    FramedEvent::Format(format) => {
      apply_simple_replayed((records, store), importing, Event::Format(format), spent)
    }
    FramedEvent::Uuid(uuid) => {
      apply_simple_replayed((records, store), importing, Event::Uuid(uuid), spent)
    }
    FramedEvent::Revision(header) => {
      importing.clear_open_rev_tracking();
      apply_simple_replayed((records, store), importing, Event::Revision(header), spent)
    }
    FramedEvent::Node { header, text_slot } => apply_replayed_node(
      (records, store),
      importing,
      replaying,
      header,
      text_slot,
      spent,
    ),
    FramedEvent::PropertySet { name, value } => apply_simple_replayed(
      (records, store),
      importing,
      Event::Property(Property::Set {
        name: &name,
        value: &value,
      }),
      spent,
    ),
    FramedEvent::PropertyDelete { name } => apply_simple_replayed(
      (records, store),
      importing,
      Event::Property(Property::Delete { name: &name }),
      spent,
    ),
    FramedEvent::PropertiesEnd => {
      apply_replayed_properties_end((records, store), importing, replaying, spent)
    }
    FramedEvent::End => finish_replayed_stream(records, importing, spent),
  }
}

/// Applies one non-node, non-terminal [`Event`] directly to `importing.importer` during replay.
fn apply_simple_replayed(
  (records, store): (
    &mut slates_svn::migration::Repository,
    &mut slates_vcs::ContentStore,
  ),
  importing: &mut Importing,
  event: Event<'_>,
  spent: &mut dyn FnMut() -> bool,
) -> Result<Option<ReplayStep>, MigrationRefusal> {
  let sink = texts::InStore::new(&mut importing.texts, store);
  let made = importing
    .importer
    .apply_framed_event((records, &sink), event, spent)?;
  Ok(made.map(|record| ReplayStep::Commit(*record)))
}

/// Applies `Event::PropertiesEnd` during replay and admits any deferred node text waiting on it.
fn apply_replayed_properties_end(
  (records, store): (
    &mut slates_svn::migration::Repository,
    &mut slates_vcs::ContentStore,
  ),
  importing: &mut Importing,
  replaying: &mut ReplayingWave,
  spent: &mut dyn FnMut() -> bool,
) -> Result<Option<ReplayStep>, MigrationRefusal> {
  let _ = apply_simple_replayed((records, store), importing, Event::PropertiesEnd, spent)?;
  replaying.fallback_in_properties = false;
  if let Some((slot, path)) = replaying.pending_slot.take() {
    return admit_slot_outcome((records, store), importing, replaying, slot, &path);
  }
  Ok(None)
}

/// Closes the framed dump stream at [`FramedEvent::End`] and maps `Imported` to [`ReplayStep`].
fn finish_replayed_stream(
  records: &mut slates_svn::migration::Repository,
  importing: &mut Importing,
  spent: &mut dyn FnMut() -> bool,
) -> Result<Option<ReplayStep>, MigrationRefusal> {
  match importing.importer.finish_framed_stream(records, spent)? {
    Imported::Commit { record, .. } => Ok(Some(ReplayStep::Commit(*record))),
    Imported::NeedMore { .. } => Ok(Some(ReplayStep::Closing)),
    Imported::Done => Ok(Some(ReplayStep::StreamEnded)),
    Imported::Base { text, .. } => Ok(Some(ReplayStep::NeedBase(text))),
  }
}

/// Applies a replayed `Node` event, choosing deferred pre-verified admission vs fallback streaming.
fn apply_replayed_node(
  (records, store): (
    &mut slates_svn::migration::Repository,
    &mut slates_vcs::ContentStore,
  ),
  importing: &mut Importing,
  replaying: &mut ReplayingWave,
  header: NodeHeader,
  text_slot: Option<usize>,
  spent: &mut dyn FnMut() -> bool,
) -> Result<Option<ReplayStep>, MigrationRefusal> {
  if !importing.importer.is_skipping() {
    track_open_rev_mutation(records, importing, &header);
  }
  let has_props = header.properties.is_some();
  let path_for_err = Importer::canonicalize_path(&header.path).unwrap_or_default();
  let is_fallback = text_slot.is_some_and(|slot| {
    matches!(
      replaying.outcomes.get(slot).and_then(Option::as_ref),
      Some(texts::TextOutcome::Fallback(_))
    )
  });
  let sink = texts::InStore::new(&mut importing.texts, store);
  if is_fallback {
    let _ = importing
      .importer
      .apply_framed_event((records, &sink), Event::Node(header), spent)?;
  } else {
    let _ = importing.importer.apply_framed_event_deferred(
      (records, &sink),
      Event::Node(header),
      spent,
    )?;
  }
  if is_fallback {
    let raw = text_slot
      .and_then(|slot| replaying.outcomes.get_mut(slot).and_then(Option::take))
      .and_then(|out| match out {
        texts::TextOutcome::Fallback(raw) => {
          replaying.bytes = replaying
            .bytes
            .saturating_sub(u64::try_from(raw.len()).unwrap_or(u64::MAX));
          Some(raw)
        }
        _ => None,
      })
      .unwrap_or_default();
    replaying.fallback_delta = Some(FallbackDelta {
      raw,
      offset: 0,
      decoder: Decoder::new(),
      finished: false,
    });
    replaying.fallback_in_properties = has_props;
    if let Some(base_id) = importing.importer.take_wanted_base() {
      return Ok(Some(ReplayStep::NeedBase(base_id)));
    }
    return Ok(None);
  }
  let Some(slot) = text_slot else {
    return Ok(None);
  };
  if has_props {
    replaying.pending_slot = Some((slot, path_for_err));
    return Ok(None);
  }
  admit_slot_outcome((records, store), importing, replaying, slot, &path_for_err)
}

/// Records paths/dirs structurally mutated in the currently open revision so subsequent waves of
/// the same or later revisions never mis-resolve an intra-revision delta base. Property-only
/// `NodeAction::Change` on a directory (e.g. root `svn:mergeinfo`) leaves child texts untouched and
/// is excluded from `open_rev_dir_dirty`. For `Delete`/`Replace` without a `Directory` kind,
/// consults `records.index().node(&path, records.youngest())` so committed file deletes stay out of
/// `open_rev_dir_dirty`.
fn track_open_rev_mutation(
  records: &slates_svn::migration::Repository,
  importing: &mut Importing,
  header: &NodeHeader,
) {
  let Some(path) = Importer::canonicalize_path(&header.path) else {
    return;
  };
  if header.action == NodeAction::Change && header.kind == Some(NodeKind::Directory) {
    return;
  }
  if is_dir_structural_mutation(records, &path, header) {
    importing.record_open_rev_dir_dirty(path.clone());
  }
  importing.record_open_rev_touched(path);
}

/// Whether `header` at `path` may structurally affect descendants beneath `path`.
fn is_dir_structural_mutation(
  records: &slates_svn::migration::Repository,
  path: &str,
  header: &NodeHeader,
) -> bool {
  if header.kind == Some(NodeKind::Directory) {
    return matches!(
      header.action,
      NodeAction::Add | NodeAction::Replace | NodeAction::Delete
    );
  }
  if !matches!(header.action, NodeAction::Delete | NodeAction::Replace) {
    return false;
  }
  match records.index().node(path, records.youngest()) {
    Ok(Some(node)) => node.kind() == NodeKind::Directory,
    Ok(None) => false,
    Err(_) => true,
  }
}

/// Retained heap bytes for one tracked intra-revision path string (`size_of::<String>() + len`).
fn string_retained_bytes(path: &str) -> u64 {
  let total = core::mem::size_of::<String>().saturating_add(path.len());
  u64::try_from(total).unwrap_or(u64::MAX)
}

/// Admits one pre-verified [`texts::TextOutcome`] into `ContentStore` via
/// `ContentStore::put_object_hashed_windows` and onto `Importer` via `admit_verified_text`.
fn admit_slot_outcome(
  (records, store): (
    &mut slates_svn::migration::Repository,
    &mut slates_vcs::ContentStore,
  ),
  importing: &mut Importing,
  replaying: &mut ReplayingWave,
  slot: usize,
  path: &str,
) -> Result<Option<ReplayStep>, MigrationRefusal> {
  let outcome = replaying
    .outcomes
    .get_mut(slot)
    .and_then(Option::take)
    .ok_or(MigrationRefusal::Corrupt)?;
  replaying.bytes = replaying.bytes.saturating_sub(outcome.retained_bytes());
  match outcome {
    texts::TextOutcome::Ready {
      data,
      md5,
      sha1,
      size,
    } => admit_ready_outcome((records, store), importing, (data, md5, sha1, size)),
    texts::TextOutcome::SkippedOk => Ok(None),
    texts::TextOutcome::StreamError(err) => Err(
      importing
        .importer
        .record_refusal(MigrationRefusal::Stream(err)),
    ),
    texts::TextOutcome::DeltaError(err) => {
      admit_or_skip_refusal(&mut importing.importer, MigrationRefusal::Delta(err))
    }
    texts::TextOutcome::DeltaChecksumMismatch { expected, actual } => admit_or_skip_refusal(
      &mut importing.importer,
      MigrationRefusal::ChecksumMismatch {
        path: path.to_owned(),
        expected,
        actual,
      },
    ),
    texts::TextOutcome::Corrupt
    | texts::TextOutcome::Fallback(_)
    | texts::TextOutcome::SkippedAfterError => {
      Err(importing.importer.record_refusal(MigrationRefusal::Corrupt))
    }
  }
}

/// Admits one [`texts::TextOutcome::Ready`] into `ContentStore` and onto `Importer`, skipping
/// cleanly when the active revision is already stored.
fn admit_ready_outcome(
  (records, store): (
    &mut slates_svn::migration::Repository,
    &mut slates_vcs::ContentStore,
  ),
  importing: &mut Importing,
  (data, md5, sha1, size): (texts::PreHashedData, Md5, Sha1, u64),
) -> Result<Option<ReplayStep>, MigrationRefusal> {
  if importing.importer.is_skipping() {
    return Ok(None);
  }
  let expected_id = data.identity();
  let identity = importing
    .texts
    .admit_prehashed(store, data)
    .map_err(|refused| match refused {
      slates_svn::commit::drive::TextRefused::Room { available } => MigrationRefusal::Room {
        needed: size,
        room: available,
      },
      _ => MigrationRefusal::Corrupt,
    })?;
  if identity != expected_id {
    return Err(importing.importer.record_refusal(MigrationRefusal::Corrupt));
  }
  importing
    .importer
    .admit_verified_text(records, (identity, md5, sha1, size))?;
  Ok(None)
}

/// Ignores delta-application refusals on skipped revisions (`Importer::is_skipping()`) for exact
/// parity with `Reader::new` + `Importer::take`, latching the refusal otherwise.
fn admit_or_skip_refusal(
  importer: &mut Importer,
  refusal: MigrationRefusal,
) -> Result<Option<ReplayStep>, MigrationRefusal> {
  if importer.is_skipping() {
    return Ok(None);
  }
  Err(importer.record_refusal(refusal))
}

/// Feeds windows of an active [`FallbackDelta`] into `Importer`'s streaming delta path.
fn step_fallback_delta(
  (records, store): (
    &mut slates_svn::migration::Repository,
    &mut slates_vcs::ContentStore,
  ),
  importing: &mut Importing,
  replaying: &mut ReplayingWave,
  spent: &mut dyn FnMut() -> bool,
) -> Result<Option<ReplayStep>, MigrationRefusal> {
  if replaying.fallback_delta.is_none() || replaying.fallback_in_properties {
    return Ok(None);
  }
  let admission = importing.admission_bytes;
  let sink = texts::InStore::new(&mut importing.texts, store);
  let Some(fallback) = replaying.fallback_delta.as_mut() else {
    return Ok(None);
  };
  while !fallback.finished {
    if step_one_fallback_frame(
      (records, &sink),
      &mut importing.importer,
      fallback,
      admission,
      spent,
    )? {
      return Ok(Some(ReplayStep::Paused));
    }
  }
  replaying.fallback_delta = None;
  Ok(None)
}

/// Decodes and feeds one svndiff frame (or finalizes at EOF) for [`step_fallback_delta`]; returns
/// `true` when the quantum expired and the caller should pause.
fn step_one_fallback_frame(
  (records, sink): (&mut slates_svn::migration::Repository, &texts::InStore<'_>),
  importer: &mut Importer,
  fallback: &mut FallbackDelta,
  admission: usize,
  spent: &mut dyn FnMut() -> bool,
) -> Result<bool, MigrationRefusal> {
  if fallback.offset >= fallback.raw.len() {
    fallback
      .decoder
      .finish(&[])
      .map_err(|err| importer.record_refusal(MigrationRefusal::Stream(DumpError::Svndiff(err))))?;
    let _ = importer.apply_framed_event((records, sink), Event::TextEnd, spent)?;
    fallback.finished = true;
    return Ok(false);
  }
  let rest = fallback.raw.get(fallback.offset..).unwrap_or_default();
  let remaining = u64::try_from(rest.len()).unwrap_or(u64::MAX);
  let step = texts::decode_svndiff_step(&mut fallback.decoder, rest, remaining, admission)
    .map_err(|err| importer.record_refusal(MigrationRefusal::Stream(err)))?;
  let (ev, consumed) = match step {
    texts::SvndiffStep::Header { version, consumed } => (Event::Delta(version), consumed),
    texts::SvndiffStep::Window { window, consumed } => (Event::Window(window), consumed),
    texts::SvndiffStep::NeedMore => {
      return Err(
        importer.record_refusal(MigrationRefusal::Stream(DumpError::Svndiff(
          slates_svn::svndiff::SvndiffError::UnexpectedEnd,
        ))),
      );
    }
  };
  fallback.offset = fallback.offset.saturating_add(consumed);
  let _ = importer.apply_framed_event((records, sink), ev, spent)?;
  Ok(spent())
}

/// Settles one [`replay_wave_inner`] step back onto `Importing` and the shard's counters.
fn settle_replay_step(
  state: &mut ShardState,
  id: RepositoryId,
  importing: &mut Importing,
  replaying: ReplayingWave,
  step: Result<ReplayStep, MigrationRefusal>,
) -> Result<Unit, LoadFailed> {
  match step {
    Ok(ReplayStep::Paused) => {
      state.count(IMPORT_PAUSES, 1);
      importing.wave = Some(WaveState::Replaying(replaying));
      Ok(Unit::More)
    }
    Ok(ReplayStep::Closing) => {
      state.count(IMPORT_CLOSE_STEPS, 1);
      importing.wave = Some(WaveState::Replaying(replaying));
      Ok(Unit::More)
    }
    Ok(ReplayStep::Commit(record)) => {
      importing.wave = Some(WaveState::Replaying(replaying));
      Ok(handoff_commit(importing, record))
    }
    Ok(ReplayStep::NeedBase(text)) => {
      importing.wave = Some(WaveState::Replaying(replaying));
      supply_or_owe_base(state, id, importing, text)
    }
    Ok(ReplayStep::WaveDrained) => Ok(settle_wave_drained(state, importing, replaying)),
    Ok(ReplayStep::StreamEnded) => {
      drop(replaying);
      credit_excess_holding(state, importing, 0);
      Ok(finish_or_flush(importing))
    }
    Err(refusal) => Err(refused(state, refusal, importing.importer.loading())),
  }
}

/// Supplies `text` immediately from RAM when resident, or marks it owed on `importing.base_owed`.
fn supply_or_owe_base(
  state: &mut ShardState,
  id: RepositoryId,
  importing: &mut Importing,
  text: ContentIdentity,
) -> Result<Unit, LoadFailed> {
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

/// Drops a drained [`ReplayingWave`], releases its retained charge, and starts `StreamingHuge`
/// when an oversized node triggered the wave cutoff.
fn settle_wave_drained(
  state: &mut ShardState,
  importing: &mut Importing,
  replaying: ReplayingWave,
) -> Unit {
  let huge_next = replaying.huge_next;
  drop(replaying);
  credit_excess_holding(state, importing, 0);
  if huge_next && let Some(header) = importing.pushed_node.take() {
    importing.wave = Some(WaveState::StreamingHuge(Box::new(HugeTextState::new(
      header,
    ))));
  }
  Unit::More
}

/// Streams a single oversized node (> wave budget) directly piece-by-piece through `Importer` and
/// `InStore` without holding the text whole on the heap.
fn stream_huge_unit(
  state: &mut ShardState,
  id: RepositoryId,
  importing: &mut Importing,
  mut huge: Box<HugeTextState>,
  deadline: u64,
) -> Result<Unit, LoadFailed> {
  let slice = usize::try_from(state.config.copy_slice_bytes()).unwrap_or(usize::MAX);
  if !huge.delta_paused {
    importing.fill(slice)?;
  }
  credit_excess_holding(state, importing, huge.retained_bytes());
  crate::vcs_store::lend_svn(state, id, 0);
  let lent = u64::try_from(importing.buffer.len())
    .unwrap_or(u64::MAX)
    .saturating_add(huge.retained_bytes());
  let answer = crate::vcs_store::within_budget(state, lent, |stores| {
    let Some((records, store)) = stores.subversion_with_content(id) else {
      return Err(LoadFailed::NoStore);
    };
    Ok(stream_huge_inner(
      (records, store),
      importing,
      &mut huge,
      deadline,
    ))
  });
  crate::vcs_store::settle_svn(state, id);
  credit_excess_holding(state, importing, huge.retained_bytes());
  settle_huge_step(state, id, importing, huge, answer?)
}

/// Settles one [`stream_huge_inner`] result back onto `Importing`.
fn settle_huge_step(
  state: &mut ShardState,
  id: RepositoryId,
  importing: &mut Importing,
  huge: Box<HugeTextState>,
  step: Result<HugeStep, MigrationRefusal>,
) -> Result<Unit, LoadFailed> {
  match step {
    Ok(HugeStep::More) => {
      importing.wave = Some(WaveState::StreamingHuge(huge));
      Ok(Unit::More)
    }
    Ok(HugeStep::Paused) => {
      state.count(IMPORT_PAUSES, 1);
      importing.wave = Some(WaveState::StreamingHuge(huge));
      Ok(Unit::More)
    }
    Ok(HugeStep::NeedBase(text)) => {
      importing.wave = Some(WaveState::StreamingHuge(huge));
      supply_or_owe_base(state, id, importing, text)
    }
    Ok(HugeStep::Done) => {
      drop(huge);
      credit_excess_holding(state, importing, 0);
      Ok(Unit::More)
    }
    Err(refusal) => Err(refused(state, refusal, importing.importer.loading())),
  }
}

/// Result of one piece step of [`stream_huge_inner`].
enum HugeStep {
  More,
  Paused,
  NeedBase(ContentIdentity),
  Done,
}

/// Outcome of one event fed to [`feed_huge_event`].
enum HugeEventStep {
  Continue,
  Paused,
  Done,
}

/// Feeds the deferred header, properties, and streaming text/delta pieces of one oversized node.
fn stream_huge_inner(
  (records, store): (
    &mut slates_svn::migration::Repository,
    &mut slates_vcs::ContentStore,
  ),
  importing: &mut Importing,
  huge: &mut HugeTextState,
  deadline: u64,
) -> Result<HugeStep, MigrationRefusal> {
  let mut spent = || slates_rt::futures::now_ns() >= deadline;
  let admission = importing.admission_bytes;
  if let Some(step) = open_huge_header((records, store), importing, huge, &mut spent)? {
    return Ok(step);
  }
  loop {
    if resume_huge_delta((records, store), importing, huge, admission, &mut spent)? {
      return Ok(HugeStep::Paused);
    }
    match read_huge_event((records, store), importing, huge, admission, &mut spent)? {
      None => return Ok(HugeStep::More),
      Some(HugeEventStep::Done) => return Ok(HugeStep::Done),
      Some(HugeEventStep::Paused) => return Ok(HugeStep::Paused),
      Some(HugeEventStep::Continue) => {
        if spent() {
          return Ok(HugeStep::Paused);
        }
      }
    }
  }
}

/// Resumes draining `huge.delta_tail` after a mid-delta quantum yield; returns `true` when the
/// caller must pause again before reading more dump bytes.
fn resume_huge_delta(
  (records, store): (
    &mut slates_svn::migration::Repository,
    &mut slates_vcs::ContentStore,
  ),
  importing: &mut Importing,
  huge: &mut HugeTextState,
  admission: usize,
  spent: &mut dyn FnMut() -> bool,
) -> Result<bool, MigrationRefusal> {
  if !huge.delta_paused {
    return Ok(false);
  }
  let sink = texts::InStore::new(&mut importing.texts, store);
  huge.delta_paused = drain_huge_delta_tail(
    (records, &sink),
    &mut importing.importer,
    huge,
    admission,
    spent,
  )?;
  Ok(huge.delta_paused || spent())
}

/// Opens the deferred node header for [`stream_huge_inner`] and initializes whole-text digest
/// validation (enforced even on skipped revisions for exact `Reader::new` parity).
fn open_huge_header(
  (records, store): (
    &mut slates_svn::migration::Repository,
    &mut slates_vcs::ContentStore,
  ),
  importing: &mut Importing,
  huge: &mut HugeTextState,
  spent: &mut dyn FnMut() -> bool,
) -> Result<Option<HugeStep>, MigrationRefusal> {
  let Some(header) = huge.header.take() else {
    return Ok(None);
  };
  if !huge.is_delta && (huge.expected.0.is_some() || huge.expected.1.is_some()) {
    huge.digests = Some(Digests::new().map_err(|err| {
      importing
        .importer
        .record_refusal(MigrationRefusal::Stream(err))
    })?);
  }
  if !importing.importer.is_skipping() {
    track_open_rev_mutation(records, importing, &header);
  }
  let sink = texts::InStore::new(&mut importing.texts, store);
  let _ = importing
    .importer
    .apply_framed_event((records, &sink), Event::Node(header), spent)?;
  Ok(
    importing
      .importer
      .take_wanted_base()
      .map(HugeStep::NeedBase),
  )
}

/// Reads and feeds one event from `importing.reader` for an active [`HugeTextState`].
fn read_huge_event(
  (records, store): (
    &mut slates_svn::migration::Repository,
    &mut slates_vcs::ContentStore,
  ),
  importing: &mut Importing,
  huge: &mut HugeTextState,
  admission: usize,
  spent: &mut dyn FnMut() -> bool,
) -> Result<Option<HugeEventStep>, MigrationRefusal> {
  let Importing {
    reader,
    buffer,
    ended,
    needed,
    importer,
    texts,
    ..
  } = importing;
  let sink = texts::InStore::new(texts, store);
  let (consumed, outcome) = match reader
    .read(buffer, *ended)
    .map_err(|err| importer.record_refusal(MigrationRefusal::Stream(err)))?
  {
    Read::Event { event, consumed } => {
      let step = feed_huge_event((records, &sink), importer, huge, event, admission, spent)?;
      (consumed, Some(step))
    }
    Read::NeedMore {
      consumed,
      needed: need,
    } => {
      *needed = need;
      (consumed, None)
    }
    Read::End => {
      return Err(importer.record_refusal(MigrationRefusal::Stream(DumpError::Truncated)));
    }
  };
  importing.consume(consumed);
  Ok(outcome)
}

/// Feeds one event belonging to an oversized node into `Importer`; returns `HugeEventStep::Done` at
/// `TextEnd`.
fn feed_huge_event(
  (records, sink): (&mut slates_svn::migration::Repository, &texts::InStore<'_>),
  importer: &mut Importer,
  huge: &mut HugeTextState,
  event: Event<'_>,
  admission: usize,
  spent: &mut dyn FnMut() -> bool,
) -> Result<HugeEventStep, MigrationRefusal> {
  match event {
    Event::Property(prop) => {
      let _ = importer.apply_framed_event((records, sink), Event::Property(prop), spent)?;
      Ok(HugeEventStep::Continue)
    }
    Event::PropertiesEnd => {
      huge.in_properties = false;
      let _ = importer.apply_framed_event((records, sink), Event::PropertiesEnd, spent)?;
      Ok(HugeEventStep::Continue)
    }
    Event::Text(piece) if !huge.is_delta => {
      feed_huge_whole_text((records, sink), importer, huge, piece, spent)
    }
    Event::Text(piece) => {
      feed_huge_delta_piece((records, sink), importer, huge, piece, admission, spent)
    }
    Event::TextEnd => finish_huge_text((records, sink), importer, huge, spent),
    other => {
      let _ = importer.apply_framed_event((records, sink), other, spent)?;
      Ok(HugeEventStep::Continue)
    }
  }
}

/// Feeds one whole-text piece of an oversized node, updating deferred MD5/SHA-1 digests even when
/// skipping an already-stored revision.
fn feed_huge_whole_text(
  (records, sink): (&mut slates_svn::migration::Repository, &texts::InStore<'_>),
  importer: &mut Importer,
  huge: &mut HugeTextState,
  piece: &[u8],
  spent: &mut dyn FnMut() -> bool,
) -> Result<HugeEventStep, MigrationRefusal> {
  if let Some(digests) = huge.digests.as_mut() {
    digests
      .update(piece)
      .map_err(|err| importer.record_refusal(MigrationRefusal::Stream(err)))?;
  }
  let _ = importer.apply_framed_event((records, sink), Event::Text(piece), spent)?;
  Ok(HugeEventStep::Continue)
}

/// Appends one delta piece to `huge.delta_tail` and drains complete svndiff frames under `spent()`.
fn feed_huge_delta_piece(
  (records, sink): (&mut slates_svn::migration::Repository, &texts::InStore<'_>),
  importer: &mut Importer,
  huge: &mut HugeTextState,
  piece: &[u8],
  admission: usize,
  spent: &mut dyn FnMut() -> bool,
) -> Result<HugeEventStep, MigrationRefusal> {
  huge.delta_tail.extend_from_slice(piece);
  huge.delta_paused = drain_huge_delta_tail((records, sink), importer, huge, admission, spent)?;
  Ok(if huge.delta_paused {
    HugeEventStep::Paused
  } else {
    HugeEventStep::Continue
  })
}

/// Finishes an oversized whole text or delta at `Event::TextEnd`, checking whole-text digests even
/// on skipped revisions (`MigrationRefusal::Stream(DumpError::ChecksumMismatch)`).
fn finish_huge_text(
  (records, sink): (&mut slates_svn::migration::Repository, &texts::InStore<'_>),
  importer: &mut Importer,
  huge: &mut HugeTextState,
  spent: &mut dyn FnMut() -> bool,
) -> Result<HugeEventStep, MigrationRefusal> {
  if !huge.is_delta
    && let Some(digests) = huge.digests.take()
  {
    let actual = digests
      .finish()
      .map_err(|err| importer.record_refusal(MigrationRefusal::Stream(err)))?;
    check_text(huge.expected.0, huge.expected.1, actual)
      .map_err(|err| importer.record_refusal(MigrationRefusal::Stream(err)))?;
  }
  if huge.is_delta {
    huge
      .decoder
      .finish(&huge.delta_tail)
      .map_err(|err| importer.record_refusal(MigrationRefusal::Stream(DumpError::Svndiff(err))))?;
    huge.delta_tail.clear();
  }
  let _ = importer.apply_framed_event((records, sink), Event::TextEnd, spent)?;
  Ok(HugeEventStep::Done)
}

/// Incrementally decodes and applies svndiff frames buffered in `huge.delta_tail`, yielding after
/// any window when `spent()` fires and preserving unconsumed trailing bytes for the next turn.
fn drain_huge_delta_tail(
  (records, sink): (&mut slates_svn::migration::Repository, &texts::InStore<'_>),
  importer: &mut Importer,
  huge: &mut HugeTextState,
  admission: usize,
  spent: &mut dyn FnMut() -> bool,
) -> Result<bool, MigrationRefusal> {
  let mut offset = 0usize;
  let mut paused = false;
  while offset < huge.delta_tail.len() {
    let rest = huge.delta_tail.get(offset..).unwrap_or_default();
    let step = texts::decode_svndiff_step(&mut huge.decoder, rest, huge.delta_remaining, admission)
      .map_err(|err| importer.record_refusal(MigrationRefusal::Stream(err)))?;
    let (ev, consumed, is_window) = match step {
      texts::SvndiffStep::Header { version, consumed } => (Event::Delta(version), consumed, false),
      texts::SvndiffStep::Window { window, consumed } => (Event::Window(window), consumed, true),
      texts::SvndiffStep::NeedMore => break,
    };
    offset = offset.saturating_add(consumed);
    huge.delta_remaining = huge
      .delta_remaining
      .saturating_sub(u64::try_from(consumed).unwrap_or(u64::MAX));
    let _ = importer.apply_framed_event((records, sink), ev, spent)?;
    if is_window && offset < huge.delta_tail.len() && spent() {
      paused = true;
      break;
    }
  }
  huge.delta_tail.drain(..offset.min(huge.delta_tail.len()));
  Ok(paused)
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

  /// Records `path` in `open_rev_touched` and accounts its retained bytes if newly inserted.
  fn record_open_rev_touched(&mut self, path: String) {
    let bytes = string_retained_bytes(&path);
    if self.open_rev_touched.insert(path) {
      self.open_rev_bytes = self.open_rev_bytes.saturating_add(bytes);
    }
  }

  /// Records `path` in `open_rev_dir_dirty` and accounts its retained bytes if newly inserted.
  fn record_open_rev_dir_dirty(&mut self, path: String) {
    let bytes = string_retained_bytes(&path);
    if self.open_rev_dir_dirty.insert(path) {
      self.open_rev_bytes = self.open_rev_bytes.saturating_add(bytes);
    }
  }

  /// Clears intra-revision mutation tracking when a new revision starts replaying.
  fn clear_open_rev_tracking(&mut self) {
    self.open_rev_touched.clear();
    self.open_rev_dir_dirty.clear();
    self.open_rev_bytes = 0;
  }

  /// The bytes the import holds outside the records: its buffer, its framed/replaying wave,
  /// tracked open-revision dirty paths, and the open revision's properties, texts and new contents.
  fn holding(&self) -> u64 {
    u64::try_from(self.buffer.len())
      .unwrap_or(u64::MAX)
      .saturating_add(self.importer.holding())
      .saturating_add(self.staging.as_ref().map_or(0, Staging::held))
      .saturating_add(self.wave.as_ref().map_or(0, WaveState::retained_bytes))
      .saturating_add(self.open_rev_bytes)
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
    Ok(()) => svn_commit::land_record((principal, id), record)
      .await?
      .map(|()| false)
      .map_err(|refusal| load_failed(refusal, revision)),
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
      Ok(Turned::Done(loaded)) => return Some(Ok(loaded)),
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

#[cfg(test)]
mod w13_2_d1_tests {
  use std::num::NonZeroUsize;

  use slates_svn::dump::{Digest, Digests, DumpError};
  use slates_svn::migration::MigrationRefusal;
  use slates_svn::svndiff::{
    Compression, Encoder, Instruction, SvndiffError, Version, Window, deltas,
  };

  use super::tests::{FULL, FULL_LAST, history, imported, subversion};
  use super::{LoadFailed, SVN_IMPORT_PARALLEL_BYTES};
  use crate::repository::svn_commit::staging::{
    SVN_STAGING_IDLE_YIELDS_SKIPPED, SVN_STAGING_PARALLEL_ENCODED,
  };
  use crate::repository::svn_commit::tests::{on, stored};

  /// Formats a byte slice as lowercase hex (for dump checksum headers).
  fn hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
      use std::fmt::Write as _;
      let _ = write!(&mut out, "{byte:02x}");
    }
    out
  }

  /// Computes `(md5_hex, sha1_hex)` of `bytes`.
  fn checksum_hex(bytes: &[u8]) -> (String, String) {
    let mut d = Digests::new().expect("digests");
    d.update(bytes).expect("update");
    let (md5, sha1) = d.finish().expect("finish");
    (hex_lower(&md5), hex_lower(&sha1))
  }

  /// Encodes an svndiff v2 (LZ4) delta from `source` to `target`.
  fn svndiff_v2(source: &[u8], target: &[u8]) -> Vec<u8> {
    let room = NonZeroUsize::new(usize::try_from(slates_svn::svndiff::WINDOW_LIMIT).unwrap())
      .expect("non-zero window");
    let mut encoder = Encoder::new(Version::Two);
    let mut out = encoder.header().to_vec();
    for win in deltas(source, target, room).expect("deltas") {
      encoder
        .window(&win, Compression::Lz4, &mut out)
        .expect("encode window");
    }
    out
  }

  /// Appends a revision header with minimal properties to `dump`.
  fn push_rev(dump: &mut Vec<u8>, rev: u64) {
    let date = format!("2026-12-09T00:00:{rev:02}.000000Z");
    let props = format!("K 8\nsvn:date\nV {}\n{date}\nPROPS-END\n", date.len());
    dump.extend_from_slice(
      format!(
        "Revision-number: {rev}\nProp-content-length: {0}\nContent-length: {0}\n\n{props}\n",
        props.len()
      )
      .as_bytes(),
    );
  }

  /// Appends a format-3 node with a text or svndiff delta payload.
  fn push_text_node(
    dump: &mut Vec<u8>,
    (path, action, copy_from): (&str, &str, Option<(u64, &str)>),
    (is_delta, base_md5): (bool, Option<&str>),
    (md5_hex, sha1_hex, payload): (&str, &str, &[u8]),
  ) {
    let mut hdr = format!("Node-path: {path}\nNode-kind: file\nNode-action: {action}\n");
    if let Some((rev, src)) = copy_from {
      hdr.push_str(&format!(
        "Node-copyfrom-rev: {rev}\nNode-copyfrom-path: {src}\n"
      ));
    }
    if is_delta {
      hdr.push_str("Text-delta: true\n");
      if let Some(base) = base_md5 {
        hdr.push_str(&format!("Text-delta-base-md5: {base}\n"));
      }
    }
    hdr.push_str(&format!(
      "Text-content-md5: {md5_hex}\nText-content-sha1: {sha1_hex}\n\
       Text-content-length: {0}\nContent-length: {0}\n\n",
      payload.len()
    ));
    dump.extend_from_slice(hdr.as_bytes());
    dump.extend_from_slice(payload);
    dump.extend_from_slice(b"\n\n");
  }

  /// Builds a multi-wave format-3 `--deltas` dump containing Wave-0 whole texts & empty-base
  /// deltas, Wave-1 intra-batch edits + file copyfrom delta + copied-dir edit delta, and Wave-2
  /// chained edits across all three paths; returns `(dump_bytes, total_resulting_text_bytes)`.
  fn intra_batch_delta_chain_dump() -> (Vec<u8>, u64) {
    let a1 = b"alpha wave-0 initial text content repeated for lz4 compression\n".repeat(16);
    let b1 = b"beta wave-0 whole text content repeated for verification\n".repeat(12);
    let c1 = b"gamma wave-0 inside directory content repeated for lz4\n".repeat(10);
    let a2 = b"alpha wave-1 delta edited over wave-0 with extra lines\n".repeat(18);
    let b2 = b"beta wave-1 copied from b@1 and delta edited in wave-1\n".repeat(14);
    let c2 = b"gamma wave-1 inside copied dir sub_copy delta edited\n".repeat(12);
    let a3 = b"alpha wave-2 chained delta over wave-1 in same batch\n".repeat(20);
    let b3 = b"beta wave-2 chained delta over b_copy wave-1 in same batch\n".repeat(16);
    let c3 = b"gamma wave-2 chained delta over sub_copy/c wave-1 in same batch\n".repeat(14);

    let mut dump =
      b"SVN-fs-dump-format-version: 3\n\nUUID: 00000000-0000-4000-8000-00000000d102\n\n".to_vec();
    push_rev(&mut dump, 0);

    // Revision 1: Wave 0 (empty-base deltas + whole text + dir).
    push_rev(&mut dump, 1);
    dump.extend_from_slice(
      b"Node-path: trunk\nNode-kind: dir\nNode-action: add\nProp-content-length: 10\nContent-length: 10\n\nPROPS-END\n\n\
        Node-path: trunk/sub\nNode-kind: dir\nNode-action: add\nProp-content-length: 10\nContent-length: 10\n\nPROPS-END\n\n",
    );
    let (a1_m, a1_s) = checksum_hex(&a1);
    let (b1_m, b1_s) = checksum_hex(&b1);
    let (c1_m, c1_s) = checksum_hex(&c1);
    push_text_node(
      &mut dump,
      ("trunk/a.txt", "add", None),
      (true, None),
      (&a1_m, &a1_s, &svndiff_v2(&[], &a1)),
    );
    push_text_node(
      &mut dump,
      ("trunk/b.txt", "add", None),
      (false, None),
      (&b1_m, &b1_s, &b1),
    );
    push_text_node(
      &mut dump,
      ("trunk/sub/c.txt", "add", None),
      (true, None),
      (&c1_m, &c1_s, &svndiff_v2(&[], &c1)),
    );

    // Revision 2: Wave 1 (intra-batch edit, file copyfrom + delta, dir copyfrom + child delta).
    push_rev(&mut dump, 2);
    dump.extend_from_slice(
      b"Node-path: trunk/sub_copy\nNode-kind: dir\nNode-action: add\n\
        Node-copyfrom-rev: 1\nNode-copyfrom-path: trunk/sub\n\n",
    );
    let (a2_m, a2_s) = checksum_hex(&a2);
    let (b2_m, b2_s) = checksum_hex(&b2);
    let (c2_m, c2_s) = checksum_hex(&c2);
    push_text_node(
      &mut dump,
      ("trunk/a.txt", "change", None),
      (true, Some(&a1_m)),
      (&a2_m, &a2_s, &svndiff_v2(&a1, &a2)),
    );
    push_text_node(
      &mut dump,
      ("trunk/b_copy.txt", "add", Some((1, "trunk/b.txt"))),
      (true, Some(&b1_m)),
      (&b2_m, &b2_s, &svndiff_v2(&b1, &b2)),
    );
    push_text_node(
      &mut dump,
      ("trunk/sub_copy/c.txt", "change", None),
      (true, Some(&c1_m)),
      (&c2_m, &c2_s, &svndiff_v2(&c1, &c2)),
    );

    // Revision 3: Wave 2 (chained edits over Wave 1 outputs in the same framed wave).
    push_rev(&mut dump, 3);
    let (a3_m, a3_s) = checksum_hex(&a3);
    let (b3_m, b3_s) = checksum_hex(&b3);
    let (c3_m, c3_s) = checksum_hex(&c3);
    push_text_node(
      &mut dump,
      ("trunk/a.txt", "change", None),
      (true, Some(&a2_m)),
      (&a3_m, &a3_s, &svndiff_v2(&a2, &a3)),
    );
    push_text_node(
      &mut dump,
      ("trunk/b_copy.txt", "change", None),
      (true, Some(&b2_m)),
      (&b3_m, &b3_s, &svndiff_v2(&b2, &b3)),
    );
    push_text_node(
      &mut dump,
      ("trunk/sub_copy/c.txt", "change", None),
      (true, Some(&c2_m)),
      (&c3_m, &c3_s, &svndiff_v2(&c2, &c3)),
    );

    let total: usize = [a1, b1, c1, a2, b2, c2, a3, b3, c3]
      .iter()
      .map(Vec::len)
      .sum();
    (dump, u64::try_from(total).expect("total bytes"))
  }

  /// W13.2-D1 (a): Do: import golden `FULL` on a live `BulkPool` shard and again under the 0-worker
  /// R8 inline fallback (`TestInlineGuard::disable()`). Expect: `export(import(FULL)) == FULL`
  /// byte-for-byte on both arms, and non-vacuity counters `SVN_IMPORT_PARALLEL_BYTES`,
  /// `SVN_STAGING_IDLE_YIELDS_SKIPPED`, `SVN_STAGING_PARALLEL_ENCODED`, and `BulkPool` offloaded
  /// items all move strictly > 0.
  #[test]
  fn w13_2_d1_dump_round_trip_byte_equality_and_non_vacuity() {
    stored(|| async move {
      let workers = crate::bulk_pool::worker_count();
      crate::bulk_pool::reset_counts();
      let (par_repo, _) = subversion("w13-d1-par").await;
      let (par_loaded, _) = imported(par_repo, FULL).await;
      assert_eq!(par_loaded.map(|l| l.youngest), Ok(FULL_LAST));
      let par_export = history(par_repo).await.expect("exported parallel");
      assert_eq!(par_export.0, FULL_LAST);
      assert_eq!(par_export.1, FULL, "export(import(FULL)) == FULL");

      let (par_bytes, idle_skipped, par_encoded) = on(|state| {
        (
          state
            .refusals
            .get(SVN_IMPORT_PARALLEL_BYTES)
            .copied()
            .unwrap_or(0),
          state
            .refusals
            .get(SVN_STAGING_IDLE_YIELDS_SKIPPED)
            .copied()
            .unwrap_or(0),
          state
            .refusals
            .get(SVN_STAGING_PARALLEL_ENCODED)
            .copied()
            .unwrap_or(0),
        )
      });
      assert!(par_bytes > 0, "SVN_IMPORT_PARALLEL_BYTES must be > 0");
      assert!(
        idle_skipped > 0,
        "SVN_STAGING_IDLE_YIELDS_SKIPPED must be > 0"
      );
      if workers > 0 {
        assert!(
          par_encoded > 0,
          "SVN_STAGING_PARALLEL_ENCODED must be > 0 with {workers} BulkPool workers"
        );
        assert!(
          crate::bulk_pool::counts().offloaded_items > 0,
          "BulkPool offloaded_items must be > 0 with {workers} live workers"
        );
      }

      // R8 differential: 0-worker inline path produces byte-identical export.
      let _inline = crate::bulk_pool::TestInlineGuard::disable();
      let (inline_repo, _) = subversion("w13-d1-inline").await;
      let (inline_loaded, _) = imported(inline_repo, FULL).await;
      assert_eq!(inline_loaded.map(|l| l.youngest), Ok(FULL_LAST));
      let inline_export = history(inline_repo).await.expect("exported inline");
      assert_eq!(inline_export, par_export, "R8 inline == BulkPool export");
    });
  }

  /// W13.2-D1 (b): Do: import a format-3 dump with 3 topological waves in one batch (whole texts,
  /// empty-base deltas, intra-batch edits, file copyfrom delta, copied-dir child delta, and Wave-2
  /// chained edits) under live `BulkPool` and 0-worker inline fallback; also run hostile dumps with
  /// wrong whole-text MD5, wrong delta SHA-1, corrupt svndiff bytes, and out-of-bounds svndiff
  /// source view. Expect: byte-identical valid exports, exact `SVN_IMPORT_PARALLEL_BYTES`, and
  /// typed refusals on every hostile input.
  #[test]
  fn w13_2_d1_intra_batch_svndiff_chain_oracle_and_hostile_refusals() {
    let (chain_dump, expected_bytes) = intra_batch_delta_chain_dump();
    stored(move || async move {
      let before = on(|state| {
        state
          .refusals
          .get(SVN_IMPORT_PARALLEL_BYTES)
          .copied()
          .unwrap_or(0)
      });
      let (par_repo, _) = subversion("w13-chain-par").await;
      let (loaded, _) = imported(par_repo, &chain_dump).await;
      assert_eq!(loaded.map(|l| l.youngest), Ok(3));
      let after = on(|state| {
        state
          .refusals
          .get(SVN_IMPORT_PARALLEL_BYTES)
          .copied()
          .unwrap_or(0)
      });
      assert_eq!(
        after.saturating_sub(before),
        expected_bytes,
        "every wave text byte counted in SVN_IMPORT_PARALLEL_BYTES"
      );
      let par_export = history(par_repo).await.expect("chain export parallel");

      let inline_export = {
        let _inline = crate::bulk_pool::TestInlineGuard::disable();
        let (inline_repo, _) = subversion("w13-chain-inline").await;
        let (inline_loaded, _) = imported(inline_repo, &chain_dump).await;
        assert_eq!(inline_loaded.map(|l| l.youngest), Ok(3));
        history(inline_repo).await.expect("chain export inline")
      };
      assert_eq!(par_export, inline_export, "parallel == inline chain oracle");

      // Hostile 1: mismatched whole-text `Text-content-md5` -> typed `Stream(ChecksumMismatch)`.
      let (h1_repo, _) = subversion("w13-hostile-md5").await;
      let mut h1 =
        b"SVN-fs-dump-format-version: 2\n\nUUID: 00000000-0000-4000-8000-00000000d103\n\n".to_vec();
      push_rev(&mut h1, 0);
      push_rev(&mut h1, 1);
      let (_, valid_sha1) = checksum_hex(b"hello");
      push_text_node(
        &mut h1,
        ("bad.txt", "add", None),
        (false, None),
        ("11111111111111111111111111111111", &valid_sha1, b"hello"),
      );
      let err1 = imported(h1_repo, &h1).await.0.unwrap_err();
      assert!(
        matches!(
          err1,
          LoadFailed::Refused {
            refusal: MigrationRefusal::Stream(DumpError::ChecksumMismatch {
              expected: Digest::Md5(_),
              actual: Digest::Md5(_),
            }),
            ..
          }
        ),
        "wrong whole-text MD5 must refuse typed ChecksumMismatch, got {err1:?}"
      );

      // Hostile 2: mismatched delta `Text-content-sha1` -> typed `ChecksumMismatch(Sha1)`.
      let (h2_repo, _) = subversion("w13-hostile-sha1").await;
      let mut h2 =
        b"SVN-fs-dump-format-version: 3\n\nUUID: 00000000-0000-4000-8000-00000000d104\n\n".to_vec();
      push_rev(&mut h2, 0);
      push_rev(&mut h2, 1);
      let (valid_md5, _) = checksum_hex(b"delta-payload");
      push_text_node(
        &mut h2,
        ("bad_delta.txt", "add", None),
        (true, None),
        (
          &valid_md5,
          "2222222222222222222222222222222222222222",
          &svndiff_v2(&[], b"delta-payload"),
        ),
      );
      let err2 = imported(h2_repo, &h2).await.0.unwrap_err();
      assert!(
        matches!(
          err2,
          LoadFailed::Refused {
            refusal: MigrationRefusal::ChecksumMismatch {
              expected: Digest::Sha1(_),
              actual: Digest::Sha1(_),
              ..
            },
            ..
          }
        ),
        "wrong delta SHA-1 must refuse typed ChecksumMismatch, got {err2:?}"
      );

      // Hostile 3: corrupt `svndiff` header -> typed `Stream(DumpError::Svndiff(_))`.
      let (h3_repo, _) = subversion("w13-hostile-svndiff").await;
      let mut h3 =
        b"SVN-fs-dump-format-version: 3\n\nUUID: 00000000-0000-4000-8000-00000000d105\n\n".to_vec();
      push_rev(&mut h3, 0);
      push_rev(&mut h3, 1);
      push_text_node(
        &mut h3,
        ("corrupt.txt", "add", None),
        (true, None),
        (&valid_md5, &valid_sha1, b"NOT_SVNDIFF_BYTES"),
      );
      let err3 = imported(h3_repo, &h3).await.0.unwrap_err();
      assert!(
        matches!(
          err3,
          LoadFailed::Refused {
            refusal: MigrationRefusal::Stream(DumpError::Svndiff(_)),
            ..
          }
        ),
        "corrupt svndiff must refuse typed Svndiff error, got {err3:?}"
      );

      // Hostile 4: valid svndiff framing whose source view exceeds empty base -> `Delta(SourceShort)`.
      let (h4_repo, _) = subversion("w13-hostile-source-short").await;
      let mut h4 =
        b"SVN-fs-dump-format-version: 3\n\nUUID: 00000000-0000-4000-8000-00000000d106\n\n".to_vec();
      push_rev(&mut h4, 0);
      push_rev(&mut h4, 1);
      let mut enc = Encoder::new(Version::Zero);
      let mut oob_delta = enc.header().to_vec();
      let win = Window {
        source_offset: 0,
        source_len: 10,
        target_len: 10,
        instructions: vec![Instruction::Source {
          offset: 0,
          length: 10,
        }],
        new_data: Vec::new(),
      };
      enc
        .window(&win, Compression::Stored, &mut oob_delta)
        .expect("encode oob window");
      push_text_node(
        &mut h4,
        ("oob.txt", "add", None),
        (true, None),
        (&valid_md5, &valid_sha1, &oob_delta),
      );
      let err4 = imported(h4_repo, &h4).await.0.unwrap_err();
      assert!(
        matches!(
          err4,
          LoadFailed::Refused {
            refusal: MigrationRefusal::Delta(SvndiffError::SourceShort),
            ..
          }
        ),
        "out-of-bounds source view must refuse typed SourceShort, got {err4:?}"
      );
    });
  }

  /// RAII guard overriding `staging::TEXTS_BOUND` on the calling test thread.
  struct TextsBoundGuard(Option<u64>);

  impl TextsBoundGuard {
    fn set(bound: u64) -> Self {
      let prev =
        crate::repository::svn_commit::staging::TEXTS_BOUND.with(|cell| cell.replace(Some(bound)));
      Self(prev)
    }
  }

  impl Drop for TextsBoundGuard {
    fn drop(&mut self) {
      crate::repository::svn_commit::staging::TEXTS_BOUND.with(|cell| cell.set(self.0));
    }
  }

  /// RAII guard pinching shard retention so `state.store.admittable()` stays near `target_room`.
  struct RetentionPinchGuard {
    charged: u64,
  }

  impl RetentionPinchGuard {
    fn leave_room(target_room: u64) -> Self {
      let charged = on(|state| {
        let admittable = state.store.admittable();
        let pinch = admittable.saturating_sub(target_room);
        if pinch > 0 {
          state.store.make_room(pinch);
          state
            .store
            .budget
            .charge_retention(pinch)
            .expect("pinch retention");
        }
        pinch
      });
      Self { charged }
    }
  }

  impl Drop for RetentionPinchGuard {
    fn drop(&mut self) {
      if self.charged > 0 {
        let amount = self.charged;
        let _ = crate::state::with_state(|state| {
          state.store.budget.credit_retention(amount);
        });
      }
    }
  }

  /// Appends a format-3 node with optional `Text-content-md5` / `Text-content-sha1` headers.
  fn push_opt_text_node(
    dump: &mut Vec<u8>,
    (path, action, copy_from): (&str, &str, Option<(u64, &str)>),
    (is_delta, base_md5): (bool, Option<&str>),
    checksums: Option<(&str, &str)>,
    payload: &[u8],
  ) {
    let mut hdr = format!("Node-path: {path}\nNode-kind: file\nNode-action: {action}\n");
    if let Some((rev, src)) = copy_from {
      hdr.push_str(&format!(
        "Node-copyfrom-rev: {rev}\nNode-copyfrom-path: {src}\n"
      ));
    }
    if is_delta {
      hdr.push_str("Text-delta: true\n");
      if let Some(base) = base_md5 {
        hdr.push_str(&format!("Text-delta-base-md5: {base}\n"));
      }
    }
    if let Some((md5_hex, sha1_hex)) = checksums {
      hdr.push_str(&format!(
        "Text-content-md5: {md5_hex}\nText-content-sha1: {sha1_hex}\n"
      ));
    }
    hdr.push_str(&format!(
      "Text-content-length: {0}\nContent-length: {0}\n\n",
      payload.len()
    ));
    dump.extend_from_slice(hdr.as_bytes());
    dump.extend_from_slice(payload);
    dump.extend_from_slice(b"\n\n");
  }

  /// Independent serial oracle: imports `dump` via pure `slates_svn::migration::Standalone` +
  /// `Importer` (using `Reader::new`, completely bypassing `svn_import`'s wave pipeline) and
  /// exports via `Exporter`.
  fn serial_oracle_export(dump: &[u8]) -> (u64, Vec<u8>) {
    use slates_svn::dump::{Admission, Format, Uuid};
    use slates_svn::migration::{
      Exporter, Exporting, Importer, Importing as Imported, Repository, Room, Standalone,
    };

    let uuid = Uuid::parse(b"00000000-0000-4000-8000-00000000f001").expect("uuid");
    let room = Room {
      entries: 65_536,
      bytes: 64 << 20,
    };
    let repo = Repository::new(uuid, b"2026-12-09T00:00:00.000000Z", room).expect("repo");
    let mut standalone = Standalone::new(repo);
    let mut importer = Importer::new(Admission {
      buffer_bytes: 16 << 20,
    });
    let mut offset = 0usize;
    loop {
      let rest = dump.get(offset..).unwrap_or_default();
      match standalone
        .import(&mut importer, rest, true)
        .expect("oracle import")
      {
        Imported::Commit { consumed, record } => {
          offset = offset.saturating_add(consumed);
          standalone.commit_record(*record).expect("oracle commit");
        }
        Imported::NeedMore { consumed, .. } => offset = offset.saturating_add(consumed),
        Imported::Base { .. } => panic!("Standalone::import supplies all bases"),
        Imported::Done => break,
      }
    }
    let youngest = standalone.records().youngest();
    let mut exporter =
      Exporter::new(standalone.records(), 0, youngest, Format::Two).expect("exporter");
    let mut out = Vec::new();
    loop {
      match exporter
        .export(standalone.records(), &standalone, &mut out)
        .expect("export")
      {
        Exporting::Wrote(_) => {}
        Exporting::Done => break,
        Exporting::Waiting(_) => panic!("Standalone holds all texts in RAM"),
      }
    }
    (youngest, out)
  }

  /// Borrows an optional `(md5, sha1)` hex pair as `(&str, &str)`.
  fn pair_refs(pair: &Option<(String, String)>) -> Option<(&str, &str)> {
    pair.as_ref().map(|(m, s)| (m.as_str(), s.as_str()))
  }

  /// Builds a multi-wave format-3 `--deltas` dump where Rev 2 spans Wave 1 and Wave 2 while open:
  /// Wave 1 mutates `/trunk/a.txt`, replaces `/trunk/dir` with a copy of `/trunk/sub`, changes a
  /// root dir property (`svn:mergeinfo`), and emits padding to force wave cutoff; Wave 2 modifies
  /// `/trunk/dir/c.txt` and `/trunk/untouched.txt` in Rev 2, then closes Rev 2 and applies Rev 3
  /// deltas over Rev 2's Wave-1 outputs plus a `copyfrom-rev: 2` delta.
  fn cross_wave_open_rev_dump(with_checksums: bool) -> Vec<u8> {
    let a1 = b"AAAA_rev1_initial_bytes_for_a_txt_______________________________".repeat(8);
    let a2 = b"BBBB_rev2_wave1_updated_bytes_a_________________________________".repeat(8);
    let mut a3 = a2.clone();
    a3.extend_from_slice(b"CCCC_rev3_appended_over_rev2_a\n");
    let mut a_copy = a2.clone();
    a_copy.extend_from_slice(b"DDDD_rev3_copied_from_rev2_a\n");
    let c1 = b"c1_original_sub_file_payload_bytes\n".repeat(16);
    let c2 = b"c2_wave2_delta_under_replaced_dir_\n".repeat(16);
    let c3 = b"c3_rev3_delta_under_replaced_dir__\n".repeat(16);
    let d1 = b"d1_old_dir_file_replaced_in_rev2__\n".repeat(16);
    let u1 = b"u1_untouched_in_wave1_kept_fast___\n".repeat(16);
    let u2 = b"u2_untouched_delta_in_wave2_fast__\n".repeat(16);
    let pad1 = b"P1_wave1_cutoff_padding_payload___\n".repeat(45);
    let pad2 = b"P2_wave1_cutoff_padding_payload___\n".repeat(45);

    let opt_sum =
      |bytes: &[u8]| -> Option<(String, String)> { with_checksums.then(|| checksum_hex(bytes)) };

    let mut dump =
      b"SVN-fs-dump-format-version: 3\n\nUUID: 00000000-0000-4000-8000-00000000d201\n\n".to_vec();
    push_rev(&mut dump, 0);

    // Rev 1: seed dirs & baseline files.
    push_rev(&mut dump, 1);
    dump.extend_from_slice(
      b"Node-path: trunk\nNode-kind: dir\nNode-action: add\nProp-content-length: 10\nContent-length: 10\n\nPROPS-END\n\n\
        Node-path: trunk/sub\nNode-kind: dir\nNode-action: add\nProp-content-length: 10\nContent-length: 10\n\nPROPS-END\n\n\
        Node-path: trunk/dir\nNode-kind: dir\nNode-action: add\nProp-content-length: 10\nContent-length: 10\n\nPROPS-END\n\n",
    );
    let a1_s = opt_sum(&a1);
    let c1_s = opt_sum(&c1);
    let d1_s = opt_sum(&d1);
    let u1_s = opt_sum(&u1);
    push_opt_text_node(
      &mut dump,
      ("trunk/a.txt", "add", None),
      (false, None),
      pair_refs(&a1_s),
      &a1,
    );
    push_opt_text_node(
      &mut dump,
      ("trunk/sub/c.txt", "add", None),
      (false, None),
      pair_refs(&c1_s),
      &c1,
    );
    push_opt_text_node(
      &mut dump,
      ("trunk/dir/d.txt", "add", None),
      (false, None),
      pair_refs(&d1_s),
      &d1,
    );
    push_opt_text_node(
      &mut dump,
      ("trunk/untouched.txt", "add", None),
      (false, None),
      pair_refs(&u1_s),
      &u1,
    );

    // Rev 2: Wave 1 mutates trunk prop, a.txt, replaces trunk/dir, and pushes padding past 2 KiB.
    push_rev(&mut dump, 2);
    let mergeinfo_props = b"K 13\nsvn:mergeinfo\nV 11\n/branches:1\nPROPS-END\n";
    dump.extend_from_slice(
      format!(
        "Node-path: trunk\nNode-kind: dir\nNode-action: change\nProp-delta: true\n\
         Prop-content-length: {0}\nContent-length: {0}\n\n",
        mergeinfo_props.len()
      )
      .as_bytes(),
    );
    dump.extend_from_slice(mergeinfo_props);
    dump.extend_from_slice(b"\n");
    let a2_s = opt_sum(&a2);
    let pad1_s = opt_sum(&pad1);
    let pad2_s = opt_sum(&pad2);
    push_opt_text_node(
      &mut dump,
      ("trunk/a.txt", "change", None),
      (true, None),
      pair_refs(&a2_s),
      &svndiff_v2(&a1, &a2),
    );
    dump.extend_from_slice(
      b"Node-path: trunk/dir\nNode-kind: dir\nNode-action: replace\n\
        Node-copyfrom-rev: 1\nNode-copyfrom-path: trunk/sub\n\n",
    );
    push_opt_text_node(
      &mut dump,
      ("trunk/pad1.txt", "add", None),
      (false, None),
      pair_refs(&pad1_s),
      &pad1,
    );
    push_opt_text_node(
      &mut dump,
      ("trunk/pad2.txt", "add", None),
      (false, None),
      pair_refs(&pad2_s),
      &pad2,
    );
    // Still inside Rev 2 (now Wave 2): mutate child of replaced dir + untouched file.
    let c2_s = opt_sum(&c2);
    let u2_s = opt_sum(&u2);
    push_opt_text_node(
      &mut dump,
      ("trunk/dir/c.txt", "change", None),
      (true, None),
      pair_refs(&c2_s),
      &svndiff_v2(&c1, &c2),
    );
    push_opt_text_node(
      &mut dump,
      ("trunk/untouched.txt", "change", None),
      (true, None),
      pair_refs(&u2_s),
      &svndiff_v2(&u1, &u2),
    );

    // Rev 3 (also in Wave 2): delta over Wave-1 a2 (copies all 512 bytes from source!) + dir/c + copyfrom r2.
    push_rev(&mut dump, 3);
    let a3_s = opt_sum(&a3);
    let c3_s = opt_sum(&c3);
    let ac_s = opt_sum(&a_copy);
    push_opt_text_node(
      &mut dump,
      ("trunk/a.txt", "change", None),
      (true, None),
      pair_refs(&a3_s),
      &svndiff_v2(&a2, &a3),
    );
    push_opt_text_node(
      &mut dump,
      ("trunk/dir/c.txt", "change", None),
      (true, None),
      pair_refs(&c3_s),
      &svndiff_v2(&c2, &c3),
    );
    push_opt_text_node(
      &mut dump,
      ("trunk/a_from_r2.txt", "add", Some((2, "trunk/a.txt"))),
      (true, None),
      pair_refs(&ac_s),
      &svndiff_v2(&a2, &a_copy),
    );
    dump
  }

  /// W13.2-D1 R1 P0: Do: import a multi-wave format-3 `--deltas` dump where Rev 2 splits across
  /// Wave 1 and Wave 2 while open (mutating a file, replacing a directory, setting a dir prop,
  /// and then delta-editing and copying those paths in Rev 3 inside Wave 2), BOTH without and with
  /// `Text-content-md5`/`sha1` headers under a 4 KiB `TEXTS_BOUND`. Expect: byte-identical export
  /// against the independent serial `Importer` oracle on both arms (zero silent corruption, zero
  /// false refusals) and `SVN_IMPORT_PARALLEL_BYTES > 0`.
  #[test]
  fn w13_2_d1_r1_p0_cross_wave_open_rev_deltas_oracle() {
    let dump_no_sum = cross_wave_open_rev_dump(false);
    let dump_with_sum = cross_wave_open_rev_dump(true);
    let oracle_no_sum = serial_oracle_export(&dump_no_sum);
    let oracle_with_sum = serial_oracle_export(&dump_with_sum);
    assert_eq!(oracle_no_sum, oracle_with_sum);

    stored(move || async move {
      let _bound = TextsBoundGuard::set(4096);
      let before = on(|state| {
        state
          .refusals
          .get(SVN_IMPORT_PARALLEL_BYTES)
          .copied()
          .unwrap_or(0)
      });

      let (r_no, _) = subversion("w13-r1-p0-no-sum").await;
      let (loaded_no, _) = imported(r_no, &dump_no_sum).await;
      assert_eq!(loaded_no.map(|l| l.youngest), Ok(3));
      let exp_no = history(r_no).await.expect("export no-sum");
      assert_eq!(
        exp_no, oracle_no_sum,
        "no-checksum cross-wave delta must match oracle"
      );

      let (r_sum, _) = subversion("w13-r1-p0-with-sum").await;
      let (loaded_sum, _) = imported(r_sum, &dump_with_sum).await;
      assert_eq!(loaded_sum.map(|l| l.youngest), Ok(3));
      let exp_sum = history(r_sum).await.expect("export with-sum");
      assert_eq!(
        exp_sum, oracle_with_sum,
        "checksummed cross-wave delta must match oracle"
      );

      let after = on(|state| {
        state
          .refusals
          .get(SVN_IMPORT_PARALLEL_BYTES)
          .copied()
          .unwrap_or(0)
      });
      assert!(
        after > before,
        "untouched files must still parallel-hash despite dir prop-only Change"
      );
    });
  }

  /// Builds `(prefix_r0_to_r2, full_r0_to_r4)` format-3 `--deltas` dumps whose Rev 2 spans multiple
  /// 2 KiB waves and whose active Rev 4 copies from Rev 3 across wave boundaries.
  fn multi_wave_resumed_dumps() -> (Vec<u8>, Vec<u8>) {
    let f1 = b"f1_rev1_initial_content_bytes___\n".repeat(40);
    let f2 = b"f2_rev2_modified_content_bytes__\n".repeat(40);
    let f3 = b"f3_rev3_active_content_bytes____\n".repeat(40);
    let f4 = b"f4_rev4_copied_from_r3_delta____\n".repeat(40);
    let g1 = b"g1_rev1_initial_content_bytes___\n".repeat(40);
    let g2 = b"g2_rev2_late_wave_modified______\n".repeat(40);
    let g3 = b"g3_rev4_active_modified_bytes___\n".repeat(40);
    let pad1 = b"pad1_forces_r2_wave_split_bytes_\n".repeat(60);
    let pad2 = b"pad2_forces_r2_wave_split_bytes_\n".repeat(60);
    let pad3 = b"pad3_forces_r3_wave_split_bytes_\n".repeat(60);

    let mut dump =
      b"SVN-fs-dump-format-version: 3\n\nUUID: 00000000-0000-4000-8000-00000000d202\n\n".to_vec();
    push_rev(&mut dump, 0);
    push_rev(&mut dump, 1);
    dump.extend_from_slice(
      b"Node-path: trunk\nNode-kind: dir\nNode-action: add\nProp-content-length: 10\nContent-length: 10\n\nPROPS-END\n\n",
    );
    let (f1_m, f1_s) = checksum_hex(&f1);
    let (g1_m, g1_s) = checksum_hex(&g1);
    push_text_node(
      &mut dump,
      ("trunk/f.txt", "add", None),
      (false, None),
      (&f1_m, &f1_s, &f1),
    );
    push_text_node(
      &mut dump,
      ("trunk/g.txt", "add", None),
      (false, None),
      (&g1_m, &g1_s, &g1),
    );

    // Rev 2 spans multiple waves; resumed import skips through mid-Rev 2 across waves!
    push_rev(&mut dump, 2);
    let (f2_m, f2_s) = checksum_hex(&f2);
    let (g2_m, g2_s) = checksum_hex(&g2);
    let (p1_m, p1_s) = checksum_hex(&pad1);
    let (p2_m, p2_s) = checksum_hex(&pad2);
    push_text_node(
      &mut dump,
      ("trunk/f.txt", "change", None),
      (true, Some(&f1_m)),
      (&f2_m, &f2_s, &svndiff_v2(&f1, &f2)),
    );
    push_text_node(
      &mut dump,
      ("trunk/pad1.txt", "add", None),
      (false, None),
      (&p1_m, &p1_s, &pad1),
    );
    push_text_node(
      &mut dump,
      ("trunk/pad2.txt", "add", None),
      (false, None),
      (&p2_m, &p2_s, &pad2),
    );
    push_text_node(
      &mut dump,
      ("trunk/g.txt", "change", None),
      (true, Some(&g1_m)),
      (&g2_m, &g2_s, &svndiff_v2(&g1, &g2)),
    );
    let prefix = dump.clone();

    // Rev 3 & Rev 4 (active): Rev 3 splits across waves, Rev 4 copies from Rev 3 + delta.
    push_rev(&mut dump, 3);
    let (f3_m, f3_s) = checksum_hex(&f3);
    let (p3_m, p3_s) = checksum_hex(&pad3);
    push_text_node(
      &mut dump,
      ("trunk/f.txt", "change", None),
      (true, Some(&f2_m)),
      (&f3_m, &f3_s, &svndiff_v2(&f2, &f3)),
    );
    push_text_node(
      &mut dump,
      ("trunk/pad3.txt", "add", None),
      (false, None),
      (&p3_m, &p3_s, &pad3),
    );

    push_rev(&mut dump, 4);
    let (f4_m, f4_s) = checksum_hex(&f4);
    let (g3_m, g3_s) = checksum_hex(&g3);
    push_text_node(
      &mut dump,
      ("trunk/f_copy.txt", "add", Some((3, "trunk/f.txt"))),
      (true, Some(&f3_m)),
      (&f4_m, &f4_s, &svndiff_v2(&f3, &f4)),
    );
    push_text_node(
      &mut dump,
      ("trunk/g.txt", "change", None),
      (true, Some(&g2_m)),
      (&g3_m, &g3_s, &svndiff_v2(&g2, &g3)),
    );
    (prefix, dump)
  }

  /// W13.2-D1 R1 P1: Do: import revs 0..=2 first, then resume the full revs 0..=4 dump under a
  /// 4 KiB `TEXTS_BOUND` so Wave 2 starts mid-skipped Rev 2 and crosses into active Rev 3 and
  /// Rev 4 (`copyfrom-rev: 3`). Expect: clean import reaching Rev 4 byte-identical to a clean
  /// single-shot import (proving `importer.loading()` is used as `open_rev` instead of end-of-wave
  /// `framed_revision`).
  #[test]
  fn w13_2_d1_r1_p1_multi_wave_resumed_and_active_copyfrom() {
    let (prefix, full) = multi_wave_resumed_dumps();
    let oracle = serial_oracle_export(&full);
    stored(move || async move {
      let (resumed_repo, _) = subversion("w13-r1-p1-resumed").await;
      let (first_load, _) = imported(resumed_repo, &prefix).await;
      assert_eq!(first_load.map(|l| l.youngest), Ok(2));

      let _bound = TextsBoundGuard::set(4096);
      let (resumed_load, _) = imported(resumed_repo, &full).await;
      assert_eq!(resumed_load.map(|l| l.youngest), Ok(4));
      let resumed_export = history(resumed_repo).await.expect("resumed export");
      assert_eq!(
        resumed_export, oracle,
        "multi-wave resumed dump must match oracle"
      );
    });
  }

  /// Builds a tiny (~250 B raw) format-3 RLE `svndiff` bomb expanding to `windows * 65_536` bytes.
  fn rle_bomb_dump(windows: usize) -> (Vec<u8>, Vec<u8>) {
    let win_len: u64 = 65_536;
    let mut enc = Encoder::new(Version::Zero);
    let mut delta = enc.header().to_vec();
    let win = Window {
      source_offset: 0,
      source_len: 0,
      target_len: win_len,
      instructions: vec![
        Instruction::New { length: 1 },
        Instruction::Target {
          offset: 0,
          length: win_len - 1,
        },
      ],
      new_data: vec![b'A'],
    };
    for _ in 0..windows {
      enc
        .window(&win, Compression::Stored, &mut delta)
        .expect("encode rle window");
    }
    let expanded = vec![b'A'; windows * usize::try_from(win_len).unwrap()];
    let (md5, sha1) = checksum_hex(&expanded);
    let mut dump =
      b"SVN-fs-dump-format-version: 3\n\nUUID: 00000000-0000-4000-8000-00000000d203\n\n".to_vec();
    push_rev(&mut dump, 0);
    push_rev(&mut dump, 1);
    push_text_node(
      &mut dump,
      ("bomb.bin", "add", None),
      (true, None),
      (&md5, &sha1, &delta),
    );
    (dump, expanded)
  }

  /// W13.2-D1 R1 P1: Do: import a ~250 B raw `svndiff` RLE bomb expanding to 1 MiB under a 64 KiB
  /// `TEXTS_BOUND` (`wave_budget_bytes = 32 KiB`), once with room for 1 MiB and once with
  /// `ShardBudget` pinched to 256 KiB. Expect: (a) off-shard `apply_and_hash_delta` aborts at
  /// `max_target_bytes` (`SVN_IMPORT_PARALLEL_BYTES` delta == 0) and streams cleanly via
  /// `FallbackDelta` to the exact 1 MiB target; (b) pinched budget refuses cleanly with
  /// `LoadFailed::Budget` without OOM.
  #[test]
  fn w13_2_d1_r1_p1_svndiff_rle_expansion_bomb_falls_back_under_budget() {
    let (bomb_dump, expanded) = rle_bomb_dump(16);
    stored(move || async move {
      let _bound = TextsBoundGuard::set(64 << 10);
      let before = on(|state| {
        state
          .refusals
          .get(SVN_IMPORT_PARALLEL_BYTES)
          .copied()
          .unwrap_or(0)
      });
      let (ok_repo, _) = subversion("w13-r1-p1-rle-ok").await;
      let (loaded, _) = imported(ok_repo, &bomb_dump).await;
      assert_eq!(loaded.map(|l| l.youngest), Ok(1));
      let after = on(|state| {
        state
          .refusals
          .get(SVN_IMPORT_PARALLEL_BYTES)
          .copied()
          .unwrap_or(0)
      });
      assert_eq!(
        after.saturating_sub(before),
        0,
        "RLE bomb > wave_budget_bytes must fall back off BulkPool to per-window streaming"
      );
      let exported = history(ok_repo).await.expect("rle export");
      assert!(
        exported
          .1
          .windows(expanded.len())
          .any(|w| w == expanded.as_slice()),
        "streamed RLE fallback must reconstruct exact 1 MiB target"
      );

      let (tight_repo, _) = subversion("w13-r1-p1-rle-budget").await;
      let _pinch = RetentionPinchGuard::leave_room(256 << 10);
      let err = imported(tight_repo, &bomb_dump).await.0.unwrap_err();
      assert!(
        matches!(err, LoadFailed::Budget { .. }),
        "RLE bomb exceeding pinched ShardBudget must refuse LoadFailed::Budget, got {err:?}"
      );
    });
  }

  /// W13.2-D1 R1 P1: Do: import a dump containing 120 empty revisions (no property section) plus
  /// 120 property-heavy revisions (1 KiB `svn:log` each, ZERO file texts so `batch.texts.is_empty()`)
  /// under an 8 KiB `TEXTS_BOUND`. Expect: wave cutoff fires cleanly across empty and metadata-only
  /// waves (`turns >= 20`, zero `LoadFailed::Budget`) and export matches the serial oracle.
  #[test]
  fn w13_2_d1_r1_p1_empty_and_metadata_only_multi_wave_dump() {
    let mut dump =
      b"SVN-fs-dump-format-version: 2\n\nUUID: 00000000-0000-4000-8000-00000000d204\n\n".to_vec();
    push_rev(&mut dump, 0);
    for rev in 1..=120u64 {
      dump.extend_from_slice(format!("Revision-number: {rev}\nContent-length: 0\n\n\n").as_bytes());
    }
    let big_log = "M".repeat(1024);
    for rev in 121..=240u64 {
      let props = format!("K 7\nsvn:log\nV {}\n{big_log}\nPROPS-END\n", big_log.len());
      dump.extend_from_slice(
        format!(
          "Revision-number: {rev}\nProp-content-length: {0}\nContent-length: {0}\n\n{props}\n",
          props.len()
        )
        .as_bytes(),
      );
    }
    let oracle = serial_oracle_export(&dump);
    stored(move || async move {
      let _bound = TextsBoundGuard::set(8192);
      let (repo, _) = subversion("w13-r1-p1-empty-meta").await;
      let (loaded, _) = imported(repo, &dump).await;
      let loaded = loaded.expect("metadata-only multi-wave import must succeed");
      assert_eq!(loaded.youngest, 240);
      assert!(
        loaded.turns >= 20,
        "empty/metadata-only dump must cut waves when batch.texts is empty, got {} turns",
        loaded.turns
      );
      let exported = history(repo).await.expect("metadata export");
      assert_eq!(exported, oracle);
    });
  }

  /// W13.2-D1 R1 P2: Do: (a) resume a dump whose skipped Rev 1 carries a `StreamingHuge` whole text
  /// with a corrupted `Text-content-md5` and another with a corrupted `Text-content-sha1`; (b) pinch
  /// shard `admittable()` below `2 * window` (`1.25 * window`) and import a whole text of size
  /// `0.75 * window` (`> admittable / 2`, `< window`). Expect: (a) both skipped-revision corrupt
  /// huge texts refuse with `MigrationRefusal::Stream(DumpError::ChecksumMismatch)`; (b) tight-budget
  /// text streams via `StreamingHuge` with zero double-charging and succeeds byte-identically.
  #[test]
  fn w13_2_d1_r1_p2_streaming_huge_skipped_checksum_and_tight_budget() {
    let huge_body = b"HUGE_SKIPPED_TEXT_PAYLOAD_LINE__\n".repeat(400);
    let (good_md5, good_sha1) = checksum_hex(&huge_body);
    let build_huge_dump = |md5: &str, sha1: &str| -> Vec<u8> {
      let mut d =
        b"SVN-fs-dump-format-version: 2\n\nUUID: 00000000-0000-4000-8000-00000000d205\n\n".to_vec();
      push_rev(&mut d, 0);
      push_rev(&mut d, 1);
      push_text_node(
        &mut d,
        ("huge.bin", "add", None),
        (false, None),
        (md5, sha1, &huge_body),
      );
      d
    };
    let valid_dump = build_huge_dump(&good_md5, &good_sha1);
    let bad_md5_dump = build_huge_dump("00000000000000000000000000000001", &good_sha1);
    let bad_sha1_dump = build_huge_dump(&good_md5, "0000000000000000000000000000000000000001");

    stored(move || async move {
      let (r_md5, _) = subversion("w13-r1-p2-skip-md5").await;
      assert_eq!(
        imported(r_md5, &valid_dump).await.0.map(|l| l.youngest),
        Ok(1)
      );
      let (r_sha1, _) = subversion("w13-r1-p2-skip-sha1").await;
      assert_eq!(
        imported(r_sha1, &valid_dump).await.0.map(|l| l.youngest),
        Ok(1)
      );

      {
        let _bound = TextsBoundGuard::set(4096);
        let err_md5 = imported(r_md5, &bad_md5_dump).await.0.unwrap_err();
        assert!(
          matches!(
            err_md5,
            LoadFailed::Refused {
              refusal: MigrationRefusal::Stream(DumpError::ChecksumMismatch {
                expected: Digest::Md5(_),
                actual: Digest::Md5(_),
              }),
              ..
            }
          ),
          "skipped StreamingHuge bad MD5 must refuse ChecksumMismatch, got {err_md5:?}"
        );
        let err_sha1 = imported(r_sha1, &bad_sha1_dump).await.0.unwrap_err();
        assert!(
          matches!(
            err_sha1,
            LoadFailed::Refused {
              refusal: MigrationRefusal::Stream(DumpError::ChecksumMismatch {
                expected: Digest::Sha1(_),
                actual: Digest::Sha1(_),
              }),
              ..
            }
          ),
          "skipped StreamingHuge bad SHA-1 must refuse ChecksumMismatch, got {err_sha1:?}"
        );
      }

      // Tight-budget (< 2 * window): text of 0.75 * window (> admittable / 2) must stream via
      // StreamingHuge and succeed without double-charge Budget refusal.
      let (tight_repo, _) = subversion("w13-r1-p2-tight-budget").await;
      let window = on(|state| {
        state
          .vcs_stores
          .content()
          .map_or(64 << 10, |store| store.window())
      });
      let body_len = (window * 3) / 4;
      let tight_body = vec![b'T'; body_len];
      let (tm, ts) = checksum_hex(&tight_body);
      let mut tight_dump =
        b"SVN-fs-dump-format-version: 2\n\nUUID: 00000000-0000-4000-8000-00000000d206\n\n".to_vec();
      push_rev(&mut tight_dump, 0);
      push_rev(&mut tight_dump, 1);
      push_text_node(
        &mut tight_dump,
        ("tight.bin", "add", None),
        (false, None),
        (&tm, &ts, &tight_body),
      );

      let target_room = u64::try_from(window + (window / 4)).expect("target room");
      let _pinch = RetentionPinchGuard::leave_room(target_room);
      let (tight_loaded, _) = imported(tight_repo, &tight_dump).await;
      assert_eq!(
        tight_loaded.map(|l| l.youngest),
        Ok(1),
        "tight-budget (< 2 * window) import must succeed via StreamingHuge"
      );
    });
  }

  /// Appends a minimal empty-revprop revision header (`Content-length: 0`) so many revisions pack
  /// into a single framed wave for cumulative wave-budget stress tests.
  fn push_bare_rev(dump: &mut Vec<u8>, rev: u64) {
    dump.extend_from_slice(format!("Revision-number: {rev}\nContent-length: 0\n\n\n").as_bytes());
  }

  /// Builds a tiny (~18 B) RLE svndiff v0 delta expanding from empty base to `target_len` copies of
  /// `fill`.
  fn rle_single_window_delta(target_len: u64, fill: u8) -> Vec<u8> {
    let mut enc = Encoder::new(Version::Zero);
    let mut delta = enc.header().to_vec();
    let win = Window {
      source_offset: 0,
      source_len: 0,
      target_len,
      instructions: vec![
        Instruction::New { length: 1 },
        Instruction::Target {
          offset: 0,
          length: target_len - 1,
        },
      ],
      new_data: vec![fill],
    };
    enc
      .window(&win, Compression::Stored, &mut delta)
      .expect("encode single rle window");
    delta
  }

  /// Builds a format-3 dump with `slots` revisions, each adding a file via an ~18 B RLE svndiff
  /// delta expanding to `slot_bytes` (so `slots * slot_bytes` vastly exceeds `wave_budget_bytes`
  /// while raw framed bytes fit inside 1-2 waves).
  fn multi_slot_rle_bomb_dump(slots: usize, slot_bytes: u64) -> Vec<u8> {
    let mut dump =
      b"SVN-fs-dump-format-version: 3\n\nUUID: 00000000-0000-4000-8000-00000000d401\n\n".to_vec();
    push_rev(&mut dump, 0);
    let target_len = usize::try_from(slot_bytes).expect("slot bytes");
    for idx in 0..slots {
      let rev = u64::try_from(idx + 1).expect("rev");
      let fill = b'A' + u8::try_from(idx % 26).expect("byte");
      let delta = rle_single_window_delta(slot_bytes, fill);
      let expanded = vec![fill; target_len];
      let (md5, sha1) = checksum_hex(&expanded);
      push_bare_rev(&mut dump, rev);
      push_text_node(
        &mut dump,
        (&format!("b{idx:03}.bin"), "add", None),
        (true, None),
        (&md5, &sha1, &delta),
      );
    }
    dump
  }

  /// Builds a single-revision format-3 dump with `slots` files, each an ~18 B RLE svndiff delta
  /// expanding to `slot_bytes` (uniform `'A'` when `distinct == 1` so `ContentStore` deduplicates
  /// to one 32 KiB object while un-capped wave expansion would retain `slots * slot_bytes`, or
  /// cycling `distinct` byte fills so unique content exceeds `256 KiB`).
  fn single_rev_multi_slot_rle_bomb_dump(
    slots: usize,
    slot_bytes: u64,
    distinct: usize,
  ) -> Vec<u8> {
    let mut dump =
      b"SVN-fs-dump-format-version: 3\n\nUUID: 00000000-0000-4000-8000-00000000d404\n\n".to_vec();
    push_rev(&mut dump, 0);
    push_bare_rev(&mut dump, 1);
    let target_len = usize::try_from(slot_bytes).expect("slot bytes");
    for idx in 0..slots {
      let fill = b'A' + u8::try_from(idx % distinct.max(1)).expect("byte");
      let delta = rle_single_window_delta(slot_bytes, fill);
      let expanded = vec![fill; target_len];
      let (md5, sha1) = checksum_hex(&expanded);
      push_text_node(
        &mut dump,
        (&format!("s{idx:03}.bin"), "add", None),
        (true, None),
        (&md5, &sha1, &delta),
      );
    }
    dump
  }

  /// Runs a 70-slot RLE bomb import under `TEXTS_BOUND = 64 KiB` (`wave_budget = 32 KiB`),
  /// asserting full import, strictly bounded cumulative `SVN_IMPORT_PARALLEL_BYTES`, and exact
  /// `Standalone` oracle parity.
  async fn assert_multi_slot_rle_bomb(
    name: &str,
    dump: &[u8],
    expected_youngest: u64,
    max_parallel_bytes: u64,
    oracle: &(u64, Vec<u8>),
  ) {
    let _bound = TextsBoundGuard::set(64 << 10);
    let before = on(|state| {
      state
        .refusals
        .get(SVN_IMPORT_PARALLEL_BYTES)
        .copied()
        .unwrap_or(0)
    });
    let (repo, _) = subversion(name).await;
    let (loaded, _) = imported(repo, dump).await;
    assert_eq!(
      loaded.map(|l| l.youngest),
      Ok(expected_youngest),
      "70-slot RLE expansion bomb must import cleanly under 64 KiB TEXTS_BOUND ({name})"
    );
    let delta = on(|state| {
      state
        .refusals
        .get(SVN_IMPORT_PARALLEL_BYTES)
        .copied()
        .unwrap_or(0)
    })
    .saturating_sub(before);
    assert!(
      delta <= max_parallel_bytes,
      "cumulative parallel expanded bytes must stay <= {max_parallel_bytes}, got {delta} ({name})"
    );
    let exported = history(repo).await.expect("rle bomb export");
    assert_eq!(
      &exported, oracle,
      "RLE bomb export must match oracle ({name})"
    );
  }

  /// Asserts a 70-slot uniform RLE bomb (`2.24 MiB` total expanded bytes, deduplicating to 32 KiB
  /// in `ContentStore`) under pinched `TEXTS_BOUND = 64 KiB` (`wave_budget = 32 KiB`) AND
  /// `admittable = 256 KiB` bounds off-shard expansion strictly `<= 32 KiB`, imports cleanly
  /// (`youngest == 1`), and matches the `Standalone` oracle byte-for-byte.
  async fn assert_pinched_uniform_rle_bomb_imports_bounded(
    name: &str,
    dump: &[u8],
    oracle: &(u64, Vec<u8>),
  ) {
    let _bound = TextsBoundGuard::set(64 << 10);
    let _pinch = RetentionPinchGuard::leave_room(256 << 10);
    let before = on(|state| {
      state
        .refusals
        .get(SVN_IMPORT_PARALLEL_BYTES)
        .copied()
        .unwrap_or(0)
    });
    let (repo, _) = subversion(name).await;
    let (loaded, _) = imported(repo, dump).await;
    assert_eq!(
      loaded.map(|l| l.youngest),
      Ok(1),
      "70-slot uniform RLE bomb must stream cleanly under pinched 256 KiB budget ({name})"
    );
    let delta = on(|state| {
      state
        .refusals
        .get(SVN_IMPORT_PARALLEL_BYTES)
        .copied()
        .unwrap_or(0)
    })
    .saturating_sub(before);
    assert!(
      delta <= (32 << 10),
      "pinched 70-slot RLE bomb must keep off-shard expansion <= 32 KiB, got {delta} ({name})"
    );
    let exported = history(repo).await.expect("pinched rle bomb export");
    assert_eq!(
      &exported, oracle,
      "pinched RLE bomb export must match oracle ({name})"
    );
  }

  /// Asserts a 70-slot distinct RLE bomb (`832 KiB` unique content > `256 KiB` pinched budget)
  /// refuses cleanly with `LoadFailed::Budget` while keeping off-shard expansion `<= 32 KiB`.
  async fn assert_pinched_distinct_rle_bomb_refuses_bounded(name: &str, dump: &[u8]) {
    let _bound = TextsBoundGuard::set(64 << 10);
    let _pinch = RetentionPinchGuard::leave_room(256 << 10);
    let before = on(|state| {
      state
        .refusals
        .get(SVN_IMPORT_PARALLEL_BYTES)
        .copied()
        .unwrap_or(0)
    });
    let (repo, _) = subversion(name).await;
    let err = imported(repo, dump).await.0.unwrap_err();
    assert!(
      matches!(err, LoadFailed::Budget { .. }),
      "832 KiB unique single-rev RLE bomb under 256 KiB must refuse Budget, got {err:?} ({name})"
    );
    let delta = on(|state| {
      state
        .refusals
        .get(SVN_IMPORT_PARALLEL_BYTES)
        .copied()
        .unwrap_or(0)
    })
    .saturating_sub(before);
    assert!(
      delta <= (32 << 10),
      "pinched distinct RLE bomb must keep off-shard expansion <= 32 KiB, got {delta} ({name})"
    );
  }

  /// W13.2-D1 R2 P1: Do: import 70 RLE delta slots each expanding ~18 B -> 32 KiB (`2.24 MiB` total
  /// expanded bytes) under pinched `TEXTS_BOUND = 64 KiB` (`wave_budget = 32 KiB`) and
  /// `admittable = 256 KiB` (both uniform-content 1-rev bomb that deduplicates cleanly under
  /// `256 KiB` only when wave expansion stays `<= 32 KiB`, and distinct-content 1-rev bomb that
  /// refuses `LoadFailed::Budget` while capping off-shard expansion `<= 32 KiB`), plus 70 distinct
  /// RLE slots across 70 revisions, on both live `BulkPool` and 0-worker inline fallback. Expect:
  /// cumulative wave ceiling holds strictly `<= wave_budget` per wave (never `2.24 MiB`) and every
  /// valid import matches the independent `Standalone` oracle byte-for-byte.
  #[test]
  fn w13_2_d1_r2_p1_multi_slot_rle_expansion_bomb_stays_within_wave_ceiling() {
    let uniform_dump = single_rev_multi_slot_rle_bomb_dump(70, 32 << 10, 1);
    let uniform_oracle = serial_oracle_export(&uniform_dump);
    let distinct_dump = single_rev_multi_slot_rle_bomb_dump(70, 32 << 10, 26);
    let multi_rev_dump = multi_slot_rle_bomb_dump(70, 32 << 10);
    let multi_rev_oracle = serial_oracle_export(&multi_rev_dump);

    // Run pinched distinct refusal on isolated shards first (zero deferred-free noise).
    let distinct_par = distinct_dump.clone();
    stored(move || async move {
      assert_pinched_distinct_rle_bomb_refuses_bounded("w13-r2-rle-distinct-par", &distinct_par)
        .await;
    });
    stored(move || async move {
      let _inline = crate::bulk_pool::TestInlineGuard::disable();
      assert_pinched_distinct_rle_bomb_refuses_bounded(
        "w13-r2-rle-distinct-inline",
        &distinct_dump,
      )
      .await;
    });

    stored(move || async move {
      assert_pinched_uniform_rle_bomb_imports_bounded(
        "w13-r2-rle-70-uniform-par",
        &uniform_dump,
        &uniform_oracle,
      )
      .await;
      assert_multi_slot_rle_bomb(
        "w13-r2-rle-70-par",
        &multi_rev_dump,
        70,
        64 << 10,
        &multi_rev_oracle,
      )
      .await;
      {
        let _inline = crate::bulk_pool::TestInlineGuard::disable();
        assert_pinched_uniform_rle_bomb_imports_bounded(
          "w13-r2-rle-70-uniform-inline",
          &uniform_dump,
          &uniform_oracle,
        )
        .await;
        assert_multi_slot_rle_bomb(
          "w13-r2-rle-70-inline",
          &multi_rev_dump,
          70,
          64 << 10,
          &multi_rev_oracle,
        )
        .await;
      }
    });
  }

  /// Builds `(prefix_rev1, full_dump)` where Rev 1 adds `base.bin` of `base_len` bytes and
  /// Revs `2..=fanout+1` each `add` with `copyfrom-rev: 1, copyfrom-path: base.bin` plus a tiny
  /// svndiff v0 delta copying `copy_len` bytes from `base.bin` and appending a 16-byte unique tag.
  fn fanout_delta_dumps(base_len: usize, copy_len: usize, fanout: usize) -> (Vec<u8>, Vec<u8>) {
    let base: Vec<u8> = (0..base_len)
      .map(|i| u8::try_from((i * 31 + 7) & 0xFF).expect("byte"))
      .collect();
    let (base_m, base_s) = checksum_hex(&base);
    let mut dump =
      b"SVN-fs-dump-format-version: 3\n\nUUID: 00000000-0000-4000-8000-00000000d402\n\n".to_vec();
    push_rev(&mut dump, 0);
    push_rev(&mut dump, 1);
    push_text_node(
      &mut dump,
      ("base.bin", "add", None),
      (false, None),
      (&base_m, &base_s, &base),
    );
    let prefix = dump.clone();

    let copy_u64 = u64::try_from(copy_len).expect("copy len");
    for idx in 0..fanout {
      let rev = u64::try_from(idx + 2).expect("rev");
      let suffix = format!("_fanout_tag_{idx:04}");
      let mut target = base[..copy_len].to_vec();
      target.extend_from_slice(suffix.as_bytes());
      let mut enc = Encoder::new(Version::Zero);
      let mut delta = enc.header().to_vec();
      let win = Window {
        source_offset: 0,
        source_len: copy_u64,
        target_len: copy_u64 + u64::try_from(suffix.len()).expect("suffix len"),
        instructions: vec![
          Instruction::Source {
            offset: 0,
            length: copy_u64,
          },
          Instruction::New {
            length: u64::try_from(suffix.len()).expect("suffix len"),
          },
        ],
        new_data: suffix.into_bytes(),
      };
      enc
        .window(&win, Compression::Stored, &mut delta)
        .expect("encode fanout window");
      let (tm, ts) = checksum_hex(&target);
      push_bare_rev(&mut dump, rev);
      push_text_node(
        &mut dump,
        (&format!("c{idx:03}.bin"), "add", Some((1, "base.bin"))),
        (true, Some(&base_m)),
        (&tm, &ts, &delta),
      );
    }
    (prefix, dump)
  }

  /// Verifies `finalize_wave_plan` bounds 1,000-slot committed-base fan-out (both an oversized
  /// 10 MiB base -> 0 fetched and a 4 KiB base -> 8 slots admitted / 992 degraded under 32 KiB).
  fn assert_finalize_wave_plan_bounds_fanout() {
    let huge_id = [0xAB; 32];
    let huge_plan = super::finalize_wave_plan(
      (0..1_000)
        .map(|_| {
          Some(super::SlotPlan::DeltaCommitted {
            identity: huge_id,
            len: 10 << 20,
          })
        })
        .collect(),
      32 << 10,
    );
    assert!(huge_plan.committed_bases.is_empty());
    assert!(
      huge_plan
        .plans
        .iter()
        .all(|p| matches!(p, super::SlotPlan::Fallback))
    );

    let small_id = [0xCD; 32];
    let fanout_plan = super::finalize_wave_plan(
      (0..1_000)
        .map(|_| {
          Some(super::SlotPlan::DeltaCommitted {
            identity: small_id,
            len: 4 << 10,
          })
        })
        .collect(),
      32 << 10,
    );
    assert_eq!(fanout_plan.committed_bases, vec![(small_id, 4 << 10, 8)]);
    assert_eq!(fanout_plan.remaining_base_budget, 0);
    let fallback_count = fanout_plan
      .plans
      .iter()
      .filter(|p| matches!(p, super::SlotPlan::Fallback))
      .count();
    assert_eq!(fallback_count, 992);
  }

  /// Imports `prefix` (committing `base.bin`), then resumes `full` (Revs `2..=expected_last`)
  /// under `TEXTS_BOUND = 64 KiB` (`wave_budget = 32 KiB`), asserting `SVN_IMPORT_PARALLEL_BYTES`
  /// stays inside `[min_parallel, max_parallel]` and export matches `oracle`.
  async fn assert_committed_fanout_regime(
    name: &str,
    (prefix, full): (&[u8], &[u8]),
    expected_last: u64,
    (min_parallel, max_parallel): (u64, u64),
    oracle: &(u64, Vec<u8>),
  ) {
    let (repo, _) = subversion(name).await;
    assert_eq!(imported(repo, prefix).await.0.map(|l| l.youngest), Ok(1));

    let _bound = TextsBoundGuard::set(64 << 10);
    let before = on(|state| {
      state
        .refusals
        .get(SVN_IMPORT_PARALLEL_BYTES)
        .copied()
        .unwrap_or(0)
    });
    let (loaded, _) = imported(repo, full).await;
    assert_eq!(
      loaded.map(|l| l.youngest),
      Ok(expected_last),
      "committed-base fan-out must import every revision cleanly ({name})"
    );
    let delta = on(|state| {
      state
        .refusals
        .get(SVN_IMPORT_PARALLEL_BYTES)
        .copied()
        .unwrap_or(0)
    })
    .saturating_sub(before);
    assert!(
      (min_parallel..=max_parallel).contains(&delta),
      "parallel bytes {delta} outside [{min_parallel}, {max_parallel}] ({name})"
    );
    let exported = history(repo).await.expect("fanout export");
    assert_eq!(
      &exported, oracle,
      "fanout export must match oracle ({name})"
    );
  }

  /// W13.2-D1 R2 P1: Do: verify `finalize_wave_plan` bounds 1,000-slot committed-base fan-out, then
  /// run three end-to-end base fan-out regimes under `TEXTS_BOUND = 64 KiB` (`wave_budget = 32 KiB`):
  /// (a) 40 `copyfrom`+delta slots targeting a committed 48 KiB base (`> wave_budget`); (b) 40
  /// `copyfrom`+delta slots targeting a committed 6 KiB base in one wave; (c) 30 intra-batch
  /// `DeltaInBatch` `copyfrom`+delta slots targeting a 4 KiB Wave-0 base in one wave. Expect:
  /// (a) 0 parallel bytes, (b) `(0, 32 KiB]` parallel bytes, (c) `(4 KiB, 32 KiB]` parallel bytes,
  /// and exact byte-for-byte `Standalone` oracle parity across every revision.
  #[test]
  fn w13_2_d1_r2_p1_committed_base_fanout_stays_within_wave_ceiling() {
    assert_finalize_wave_plan_bounds_fanout();
    let (oversized_prefix, oversized_full) = fanout_delta_dumps(48 << 10, 48 << 10, 40);
    let oversized_oracle = serial_oracle_export(&oversized_full);
    let (within_prefix, within_full) = fanout_delta_dumps(6 << 10, 6 << 10, 30);
    let within_oracle = serial_oracle_export(&within_full);
    let (_, in_batch_full) = fanout_delta_dumps(4 << 10, 2000, 30);
    let in_batch_oracle = serial_oracle_export(&in_batch_full);

    stored(move || async move {
      assert_committed_fanout_regime(
        "w13-r2-fanout-oversized",
        (&oversized_prefix, &oversized_full),
        41,
        (0, 0),
        &oversized_oracle,
      )
      .await;
      assert_committed_fanout_regime(
        "w13-r2-fanout-within",
        (&within_prefix, &within_full),
        31,
        (1, 32 << 10),
        &within_oracle,
      )
      .await;

      let _bound = TextsBoundGuard::set(64 << 10);
      let before = on(|state| {
        state
          .refusals
          .get(SVN_IMPORT_PARALLEL_BYTES)
          .copied()
          .unwrap_or(0)
      });
      let (repo, _) = subversion("w13-r2-fanout-inbatch").await;
      let (loaded, _) = imported(repo, &in_batch_full).await;
      assert_eq!(loaded.map(|l| l.youngest), Ok(31));
      let delta = on(|state| {
        state
          .refusals
          .get(SVN_IMPORT_PARALLEL_BYTES)
          .copied()
          .unwrap_or(0)
      })
      .saturating_sub(before);
      assert!(
        delta > (4 << 10) && delta <= (32 << 10),
        "DeltaInBatch fan-out parallel bytes {delta} must stay within (4 KiB, 32 KiB]"
      );
      let exported = history(repo).await.expect("in-batch fanout export");
      assert_eq!(exported, in_batch_oracle);
    });
  }

  /// W13.2-D1 R2 P3: Do: verify `has_dirty_ancestor` `O(depth)` boundary matching AND import a
  /// multi-wave open revision that deletes 25 committed files (no `Node-kind` header) alongside
  /// untouched sibling deltas under a 4 KiB `TEXTS_BOUND`. Expect: file deletes stay out of
  /// `open_rev_dir_dirty`, untouched siblings still parallel-hash (`SVN_IMPORT_PARALLEL_BYTES > 0`),
  /// and export matches the `Standalone` oracle byte-for-byte.
  #[test]
  fn w13_2_d1_r2_p3_file_deletes_stay_out_of_dir_dirty_and_preserve_oracle() {
    let dirty = std::collections::BTreeSet::from(["/trunk/dir".to_owned()]);
    assert!(super::has_dirty_ancestor(&dirty, "/trunk/dir"));
    assert!(super::has_dirty_ancestor(&dirty, "/trunk/dir/sub/f.txt"));
    assert!(!super::has_dirty_ancestor(&dirty, "/trunk/dir2/f.txt"));
    assert!(!super::has_dirty_ancestor(&dirty, "/trunk/other.txt"));

    let mut dump =
      b"SVN-fs-dump-format-version: 3\n\nUUID: 00000000-0000-4000-8000-00000000d403\n\n".to_vec();
    push_rev(&mut dump, 0);
    push_rev(&mut dump, 1);
    dump.extend_from_slice(
      b"Node-path: trunk\nNode-kind: dir\nNode-action: add\nProp-content-length: 10\nContent-length: 10\n\nPROPS-END\n\n",
    );
    let body = b"file-body-payload-0123456789abcdef\n".repeat(4);
    let (bm, bs) = checksum_hex(&body);
    for idx in 0..25usize {
      push_text_node(
        &mut dump,
        (&format!("trunk/del_{idx:02}.txt"), "add", None),
        (false, None),
        (&bm, &bs, &body),
      );
    }
    let keep1 = b"keep-sibling-rev1-content-bytes____\n".repeat(20);
    let keep2 = b"keep-sibling-rev2-delta-content____\n".repeat(20);
    let pad = b"pad-cross-wave-splitter-payload____\n".repeat(60);
    let (k1m, k1s) = checksum_hex(&keep1);
    let (k2m, k2s) = checksum_hex(&keep2);
    let (pm, ps) = checksum_hex(&pad);
    push_text_node(
      &mut dump,
      ("trunk/keep.txt", "add", None),
      (false, None),
      (&k1m, &k1s, &keep1),
    );

    // Rev 2: delete all 25 files (no Node-kind), emit pad to cross wave boundary, then delta keep.
    push_rev(&mut dump, 2);
    for idx in 0..25usize {
      dump.extend_from_slice(
        format!("Node-path: trunk/del_{idx:02}.txt\nNode-action: delete\n\n").as_bytes(),
      );
    }
    push_text_node(
      &mut dump,
      ("trunk/pad.txt", "add", None),
      (false, None),
      (&pm, &ps, &pad),
    );
    push_text_node(
      &mut dump,
      ("trunk/keep.txt", "change", None),
      (true, Some(&k1m)),
      (&k2m, &k2s, &svndiff_v2(&keep1, &keep2)),
    );

    let oracle = serial_oracle_export(&dump);
    stored(move || async move {
      let _bound = TextsBoundGuard::set(4096);
      let before = on(|state| {
        state
          .refusals
          .get(SVN_IMPORT_PARALLEL_BYTES)
          .copied()
          .unwrap_or(0)
      });
      let (repo, _) = subversion("w13-r2-p3-file-deletes").await;
      let (loaded, _) = imported(repo, &dump).await;
      assert_eq!(loaded.map(|l| l.youngest), Ok(2));
      let after = on(|state| {
        state
          .refusals
          .get(SVN_IMPORT_PARALLEL_BYTES)
          .copied()
          .unwrap_or(0)
      });
      assert!(after > before);
      assert_eq!(history(repo).await.expect("p3 export"), oracle);
    });
  }
}
