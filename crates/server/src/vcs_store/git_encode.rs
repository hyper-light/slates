//! A git repository's versions encoded as their fragments once each, on the owner shard, before a fetch streams them
//! (A-718; §4.17.2 "A push" item 8, "the new versions' pack fragments encoded off the answer's path"; A-614 part 2's
//! fragments; A-653 continued (2)'s turns).
//!
//! **Why.** upload-pack's stream (A-639) copies a version's kept fragments, deltas and all, and searches deltas only for
//! the objects of a version not yet encoded (`slates_git::store::Upload`, "What it sends" 3). Nothing encoded a pushed
//! version, so every clone searched every object again: on the Mac Studio a clone of git/git cut at v1.0.0 (12,233
//! objects) spent about 72% of the daemon's CPU in `slates_git::store::deltas::Search::step` and took 2.816 s against
//! `git daemon`'s 0.300 s (BENCHMARKS.md, A-699's git row). git's own server sends the deltas its pack already holds.
//!
//! **What it does.** Before a fetch's answer is made, the request drives [`turn`] until it answers [`Turned::Idle`]
//! (or its wait ends, "A bounded wait" below): each turn takes the repository's first version whose fragments are not kept (`Repository::first_unencoded`, by green
//! and then version), begins its encoding if none is under way, and advances it one turn (`Encoding::advance`, paced
//! by A-783: to the quantum while someone waits on the shard, on to its ceiling while no one does): units of work, each
//! sized by its measured cost within the shard's quantum (§4.3's step budget; A-718, main's ruling of 2026-11-21 07:30),
//! at least one, lent every byte the
//! shard could admit now, then the arena grown by what the turn kept and the charge trued up, as the map's every step is
//! (`super::lend`, `super::settle`). The request yields between turns. A version is encoded once; every fetch after it
//! copies its fragments. So the first fetch after a push pays the search once, and the result is kept with the objects
//! as content, charged to the shard as everything the content store holds is.
//!
//! **Bounds.** One encoding a repository at a time, kept in the map between turns, so the encodings under way are
//! bounded by the partition's repositories; each holds what `Encoding` holds between its turns (its order, the walk's
//! bases, the part's bytes so far, charged, and its encoder's recent entries), a version's objects at most. Two fetches of one
//! repository drive the same encoding, whichever turn comes first.
//!
//! **Cancellation.** The encoding lives in the map, keyed by its repository, and a request that drives it holds the key
//! alone, so a request dropped between turns leaks nothing: the next fetch of the repository carries the encoding on,
//! and freeing the repository drops it ([`abandon`]).
//!
//! **Refused.** An encoding refused (the content store's room, a damaged record) is dropped, the version left
//! unencoded and counted ([`REFUSED`]); the fetch goes on and its stream searches that version's objects as before, so
//! a refusal costs time, never an answer. A refused version is offered again by the next fetch.
//!
//! **A bounded wait** (A-718 continued). A fetch waits for the encoding at most one liveness window (`encode_for_fetch`);
//! past it the answer begins, its stream searching what is still unencoded, and a task finishes the encoding behind it
//! (`encode_behind`), one a repository, so a long history pushed whole never holds a fetch's first byte past the window.
//!
//! **Made ahead only for a client, within a budget** (A-856, main's ruling of 2026-11-22 00:30: derived data made ahead
//! is charged to the repository's learned budget, and nothing grows while no client is connected; clients measured
//! git/git's clone at 917 MiB as it ended and 1,695 MiB 90 s later with no client). The task behind a fetch turns the
//! encoding only while a fetch of the repository is answered and what the repository holds is within its learned grant
//! (`crate::vcs_share::budget`: its working-set curve's share of the shard, aged); past either it stops, counted
//! [`AHEAD_STOPPED`], and nothing is made ahead until a fetch asks again (that fetch's wait encodes, its stream searching
//! the rest). As a repository goes idle (its last fetch ending, or the task stopping with none answered) its encoding
//! under way is dropped and its kept fragments past its grant are given back by §4.11's cost model ([`give_back_idle`],
//! counted [`GIVEN_BACK_IDLE`]). An encoding's parts are charged to the content store as they grow
//! (`slates_git::store::Encoding::held_bytes`) and given back as they are kept or the encoding is dropped.
//!
//! **Owed** (GAPS' §4.17 entry). Each object's deflate makes a fresh state (clients' table: 97 GB made over one git/git
//! clone), owed next: one a shard, reset. A push's own intake could record each object's delta as it arrives, so a pushed
//! version needs no search at all (git's pack reuse; w-git's sliced intake). The base pack is not made again here: a
//! clone is every version's fragments, in order, until the rebuild rule makes one. Kept fragments are not durable: a
//! recovery makes the store again from the log without them, and the next fetch encodes again.

use std::collections::BTreeMap;
use std::fmt;

use slates_db::catalog::RepositoryId;
use slates_git::store::learn::{Clock, Exchange};
use slates_git::store::{Encoding, Progress, StoreRefused, Turn};

use slates_vcs::{Prices, Rebuildable, amount_of, choose, whole_units};

use super::upload::{ShardClock, exchange};
use crate::state::ShardState;

/// Counter: a version's encoding begun. Format: a counter name.
pub(crate) const BEGUN: &str = "vcs_store.git_encode.begun";
/// Counter: a version's fragments kept. Format: a counter name.
pub(crate) const ENCODED: &str = "vcs_store.git_encode.encoded";
/// Counter: an encoding's turns. Format: a counter name.
pub(crate) const TURNS: &str = "vcs_store.git_encode.turns";
/// Counter: fetches that stopped waiting for their repository's encoding and answered, a task finishing it behind them.
pub(crate) const BEHIND: &str = "vcs_store.git_encode.behind";

/// How long a fetch waits for its repository's encoding before it answers (A-718 continued): one liveness window, the
/// time the daemon allows any step's work before it is presumed stuck, so a client sees its answer begin within it
/// however many versions a push left unencoded. Past it the fetch's stream searches what is still unencoded, a turn's
/// object at a time as before A-718, and a task finishes the encoding for the fetches after it.
const FETCH_WAIT_NS: u64 = crate::daemon::LIVENESS_BUDGET_NS;
/// Counter: a unit of an encoding (a pair of trees walked, a window of rows read, an object encoded, the parts kept)
/// that alone took longer than its turn's quantum, the step budget (A-718: a turn may overrun its quantum by its last
/// unit, and no unit may outgrow the quantum). Format: a counter name.
pub(crate) const UNITS_PAST_BUDGET: &str = "vcs_store.git_encode.units_past_budget";
/// Counters: [`UNITS_PAST_BUDGET`] by the stage the unit was in (`slates_git::store::EncodingCounters`'s order: the
/// walk, the gather, the encoding, the keeping), so the unit to split is named. Format: counter names.
pub(crate) const UNITS_PAST_BUDGET_BY_STAGE: [&str; 4] = [
  "vcs_store.git_encode.units_past_budget.walk",
  "vcs_store.git_encode.units_past_budget.gather",
  "vcs_store.git_encode.units_past_budget.encode",
  "vcs_store.git_encode.units_past_budget.keep",
];
/// Counter: objects a finished encoding sent on as their pushed entry lies, whole (A-859, git's pack reuse). Format: a
/// counter name.
pub(crate) const REUSED_WHOLE: &str = "vcs_store.git_encode.reused_whole";
/// Counter: objects a finished encoding sent on as their pushed delta (A-859). Format: a counter name.
pub(crate) const REUSED_DELTAS: &str = "vcs_store.git_encode.reused_deltas";
/// Counter: objects whose pushed entry failed its check and were encoded instead (A-859). Format: a counter name.
pub(crate) const REUSE_REFUSED: &str = "vcs_store.git_encode.reuse_refused";
/// Counter: objects a finished encoding found in no pack the store holds, encoded with no entry to reuse (A-859).
/// Format: a counter name.
pub(crate) const REUSE_NO_ENTRY: &str = "vcs_store.git_encode.reuse_no_entry";
/// Counter: objects whose pushed entry a finished encoding could not read, encoded instead (A-859). Format: a counter
/// name.
pub(crate) const REUSE_UNREAD: &str = "vcs_store.git_encode.reuse_unread";
/// Counter: objects whose pushed entry a finished encoding found not to match the CRC32 its row keeps, read and judged
/// instead (A-864). Format: a counter name.
pub(crate) const REUSE_CRC_MISSED: &str = "vcs_store.git_encode.reuse_crc_missed";

/// Shape: the encoding's reuse counters, each counted on its shard as an encoding ends, in the order its counts are read
/// (`EncodingCounters`' `reused_whole`, `reused_deltas`, `reuse_refused`, `reuse_no_entry`, `reuse_unread`,
/// `reuse_crc_missed`): one name a count.
const REUSE_COUNTED: [&str; 6] = [
  REUSED_WHOLE,
  REUSED_DELTAS,
  REUSE_REFUSED,
  REUSE_NO_ENTRY,
  REUSE_UNREAD,
  REUSE_CRC_MISSED,
];
/// Counter: an encoding refused, its version left unencoded. Format: a counter name.
pub(crate) const REFUSED: &str = "vcs_store.git_encode.refused";

/// One repository's version encoding under way, owning the bounded read pins retained across
/// consecutive [`Turned::Waiting`] stops of one uncompleted unit
/// (`encoding.progress_epoch() == pins_epoch`).
struct ActiveEncoding {
  encoding: Encoding,
  at: (u64, usize),
  pins: Vec<(slates_vcs::ContentId, super::read_through::Reading)>,
  pins_epoch: u64,
}

impl ActiveEncoding {
  /// Starts an active encoding slot anchored at `encoding.progress_epoch()`.
  fn new(encoding: Encoding, at: (u64, usize)) -> Self {
    let pins_epoch = encoding.progress_epoch();
    Self {
      encoding,
      at,
      pins: Vec::new(),
      pins_epoch,
    }
  }

  /// Clears retained pins whenever forward progress occurred (`progress_epoch` advanced) or the
  /// turn did not pause on a let-go wait.
  fn sync_pins(&mut self, waiting: bool) {
    let epoch = self.encoding.progress_epoch();
    if !waiting || epoch != self.pins_epoch {
      self.pins.clear();
      self.pins_epoch = epoch;
    }
  }
}

/// Pre-encoding wait phase before an [`ActiveEncoding`] exists in [`Encodings::active`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PrePhase {
  /// Waiting on a let-go window inside `git_derive::turn`.
  Derive,
  /// Waiting on a let-go window inside [`begin_encoding`] (`Encoding::fragments`).
  Begin,
}

/// Bounded read pins owned by a repository's pre-encoding wait ([`PrePhase::Derive`] or
/// [`PrePhase::Begin`]), cleared whenever `phase` changes or `epoch` advances.
struct PrePins {
  phase: PrePhase,
  pins: Vec<(slates_vcs::ContentId, super::read_through::Reading)>,
  epoch: u64,
}

/// Active bring-back claim entry for one repository in [`Encodings::claimed`]: pairs a monotonic
/// sequence number (preventing stale guard drops after `abandon` from releasing a newer claim)
/// with the bounded list of sibling task wakers parked until claim release.
struct ClaimEntry {
  seq: u64,
  waiters: Vec<std::task::Waker>,
}

/// The encodings under way, one a repository (the module doc's bounds).
#[derive(Default)]
pub(crate) struct Encodings {
  /// Active version encodings keyed by repository, each owning its bounded per-unit read pins.
  active: BTreeMap<RepositoryId, ActiveEncoding>,
  /// Repositories whose encoding a background task finishes behind a fetch that stopped waiting.
  behind: std::collections::BTreeSet<RepositoryId>,
  /// Repositories whose encoding is awaiting a let-go pack window bring-back, mapped to the
  /// claim's monotonic sequence and bounded sibling task [`std::task::Waker`]s parked until claim
  /// release.
  claimed: BTreeMap<RepositoryId, ClaimEntry>,
  /// Monotonic sequence allocator for [`ClaimEntry::seq`].
  next_claim_seq: u64,
  /// Bounded read pins held while `git_derive` or `begin_encoding` awaits a let-go window before
  /// an [`ActiveEncoding`] exists in `active`.
  pre_pins: BTreeMap<RepositoryId, PrePins>,
  /// Unfetched let-go window handed off when a driver is cancelled mid-bring-back, encounters a
  /// transient bring-back failure before retrying, or cannot spawn/register `encode_behind`,
  /// consumed by the next [`turn`] without tripping `Encoding::stopped_at`.
  pending_waits: BTreeMap<RepositoryId, slates_git::store::packed::Waited>,
}

impl Encodings {
  /// Ensures `pre_pins` tracks `(phase, epoch)` for `id`, clearing retained pins whenever the
  /// phase changes, `epoch` advances, or `force_clear` signals completed progress.
  fn sync_pre_phase(&mut self, id: RepositoryId, phase: PrePhase, epoch: u64, force_clear: bool) {
    match self.pre_pins.get_mut(&id) {
      Some(pre) if pre.phase == phase && pre.epoch == epoch && !force_clear => {}
      Some(pre) => {
        pre.phase = phase;
        pre.epoch = epoch;
        pre.pins.clear();
      }
      None => {
        self.pre_pins.insert(
          id,
          PrePins {
            phase,
            pins: Vec::new(),
            epoch,
          },
        );
      }
    }
  }

  /// Drops `pre_pins` for `id` when its tracked phase matches `phase`.
  fn clear_pre_phase(&mut self, id: RepositoryId, phase: PrePhase) {
    if self.pre_pins.get(&id).is_some_and(|pre| pre.phase == phase) {
      self.pre_pins.remove(&id);
    }
  }
}

impl fmt::Debug for Encodings {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter.debug_set().entries(self.active.keys()).finish()
  }
}

/// What a turn of a repository's encoding came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Turned {
  /// A version is under way, or another is still unencoded: the caller yields and turns again.
  More,
  /// Every version's fragments are kept (or the store is not a git store held here): nothing to do.
  Idle,
  /// A read met a let-go pack window (A-864 piece 2): the caller brings it back
  /// ([`super::upload::brought_back_own`]) and turns again, owning this wait per task rather than
  /// through the shared `Repository::waiting` cell.
  Waiting(slates_git::store::packed::Waited),
  /// Another task on this shard holds the bring-back claim (`Encodings::claimed`) for `id`:
  /// sibling drivers park on [`wait_for_claim`] without disturbing the active encoding's pins.
  Claimed,
}

/// Runs one `git_derive` pre-step for `id`, clearing `Encodings::pre_pins` whenever derivation
/// advances a unit (`Deriving::progress_epoch`), finishes a version (`DERIVED`), or leaves
/// waiting, and returning `Some(Turned)` while derivation is in progress or paused on a let-go
/// window.
fn turn_derive(state: &mut ShardState, id: RepositoryId) -> Option<Turned> {
  let derived_before = state
    .refusals
    .get(super::git_derive::DERIVED)
    .copied()
    .unwrap_or(0);
  match super::git_derive::turn(state, id) {
    super::git_derive::Turned::More => {
      state.vcs_stores.encodings.pre_pins.remove(&id);
      Some(Turned::More)
    }
    super::git_derive::Turned::Waiting(waited) => {
      let derived_after = state
        .refusals
        .get(super::git_derive::DERIVED)
        .copied()
        .unwrap_or(0);
      let epoch = super::git_derive::progress_epoch(state, id).unwrap_or(0);
      state.vcs_stores.encodings.sync_pre_phase(
        id,
        PrePhase::Derive,
        epoch,
        derived_after != derived_before,
      );
      Some(Turned::Waiting(waited))
    }
    super::git_derive::Turned::Idle => {
      state
        .vcs_stores
        .encodings
        .clear_pre_phase(id, PrePhase::Derive);
      None
    }
  }
}

/// One turn of repository `id`'s encoding (the module doc), within the shard's quantum on its clock.
pub(crate) fn turn(state: &mut ShardState, id: RepositoryId) -> Turned {
  if state.vcs_stores.encodings.claimed.contains_key(&id) {
    return Turned::Claimed;
  }
  if let Some(waited) = state.vcs_stores.encodings.pending_waits.remove(&id) {
    return Turned::Waiting(waited);
  }
  // A-614 amended: a version's D(k), which its fragments are encoded from, derived first where it is not known, so an
  // encoding turned by any path (a fetch's wait, the task behind it) never meets a version left for its first reader.
  if let Some(derived) = turn_derive(state, id) {
    return derived;
  }
  let began = slates_rt::futures::now_ns();
  let (turned, kept) = turn_uncounted(state, id);
  // A-724 piece 4: the turn's time and, once a version's fragments are kept, their bytes, on the repository's usage row,
  // so what making a byte of fragments again costs is learned from this repository's own encodings.
  let now = slates_rt::futures::now_ns();
  if !matches!(turned, Turned::Idle) || kept > 0 {
    state
      .vcs_usage
      .derived(&id, (now.saturating_sub(began), kept), now);
  }
  turned
}

/// [`turn`]'s work: what it came to, and the bytes of the fragments it kept (zero unless a version was finished).
fn turn_uncounted(state: &mut ShardState, id: RepositoryId) -> (Turned, u64) {
  let has_work = state.vcs_stores.encodings.active.contains_key(&id)
    || state
      .vcs_stores
      .git_ref(id)
      .is_some_and(|(_, store)| store.repository.first_unencoded().is_some());
  if !has_work {
    state.vcs_stores.encodings.pre_pins.remove(&id);
    return (Turned::Idle, 0);
  }
  let quantum_ns = state.config.step_quantum_ns();
  let exchange = exchange(state);
  let mut clock = ShardClock;
  let clock: &mut dyn Clock = &mut clock;
  crate::content_holder::charge_held(state);
  super::lend(&mut state.store, &mut state.vcs_stores, 0);
  let outcome = super::lent_state(state, |state| {
    turn_lent(state, id, clock, quantum_ns, exchange)
  });
  super::settle(state);
  outcome
}

/// Outcome of ensuring an encoding is under way at the start of [`turn_lent`].
enum Begun {
  /// A new encoding was started and inserted.
  Started,
  /// An encoding was already under way.
  Existing,
  /// Nothing unencoded (or not a git store held here).
  Idle,
  /// Starting the encoding met a let-go pack window.
  Waiting(slates_git::store::packed::Waited),
  /// Starting the encoding was refused for a reason other than a let-go window.
  Refused,
}

/// Outcome of advancing one encoding turn inside [`turn_lent`].
struct Advanced {
  /// Progress returned by `Encoding::advance`.
  progress: Result<Progress, StoreRefused>,
  /// Let-go pack window noted by `encoding` or `repository`, drained synchronously on turn exit.
  waited: Option<slates_git::store::packed::Waited>,
  /// Units past quantum observed during this turn.
  past: u64,
  /// Per-stage breakdown of [`Self::past`].
  past_by_stage: [u64; UNITS_PAST_BUDGET_BY_STAGE.len()],
}

/// Per-turn metrics applied to `ShardState` once an encoding turn finishes.
struct TurnCounts {
  /// Whether this turn began a new version's encoding.
  begun: bool,
  /// Pack-reuse counters from a finished version's encoding (all zero while in progress).
  reused: [u64; REUSE_COUNTED.len()],
  /// Units past quantum observed during this turn.
  past: u64,
  /// Per-stage breakdown of [`Self::past`].
  past_by_stage: [u64; UNITS_PAST_BUDGET_BY_STAGE.len()],
}

/// Ensures repository `id` has an encoding under way when an unencoded version exists, running
/// [`Encoding::fragments`] inside `reading_quietly` so any let-go window (whether `fragments`
/// returned `Err` or a degraded `Ok` with skipped tree walk) returns [`Begun::Waiting`] instead
/// of counting [`REFUSED`] or inserting a degraded encoding.
fn begin_encoding(stores: &mut super::VcsStores, id: RepositoryId) -> Begun {
  if stores.encodings.active.contains_key(&id) {
    stores.encodings.pre_pins.remove(&id);
    return Begun::Existing;
  }
  let (Some(content), Some(super::RepositoryStore::Git(store))) =
    (stores.content.as_ref(), stores.entries.get(&id))
  else {
    stores.encodings.pre_pins.remove(&id);
    return Begun::Idle;
  };
  let Some((green, version)) = store.repository.first_unencoded() else {
    stores.encodings.pre_pins.remove(&id);
    return Begun::Idle;
  };
  let (made, met) = store
    .repository
    .reading_quietly(|| Encoding::fragments(&store.repository, content, green, version));
  if let Some(waited) = met {
    stores
      .encodings
      .sync_pre_phase(id, PrePhase::Begin, 0, false);
    return Begun::Waiting(waited);
  }
  stores.encodings.pre_pins.remove(&id);
  match made {
    Ok(encoding) => {
      stores
        .encodings
        .active
        .insert(id, ActiveEncoding::new(encoding, (green, version)));
      Begun::Started
    }
    Err(_) => Begun::Refused,
  }
}

/// Runs paced [`Encoding::advance`] units for one turn inside a [`super::WaitingScope`], clearing
/// any stale wait on entry and draining both `encoding.waiting()` and `repository.waiting()`
/// synchronously on exit so no let-go wait is ever stranded across an `.await`.
fn advance_encoding(
  encoding: &mut Encoding,
  repository: &mut slates_git::store::Repository,
  content: &mut slates_vcs::ContentStore,
  (clock, quantum_ns, exchange): (&mut dyn Clock, u64, Exchange),
) -> Advanced {
  let mut waiting = super::WaitingScope::enter(repository);
  let before = encoding.counters().units_past_quantum;
  let before_by_stage = encoding.counters().units_past_quantum_by_stage;
  // A-783: advances of a quantum each, to the quantum while someone waits on the shard, on to its ceiling while
  // no one does, so units sized within the quantum (A-718) are not each a turn of their own.
  let mut costs = super::TurnCosts::ZERO;
  let mut paced = super::paced_turn(quantum_ns, slates_rt::futures::now_ns());
  let progress = loop {
    if !paced.more(super::ANSWER_STEP, &mut costs) {
      break Ok(Progress::More);
    }
    match encoding.advance(
      waiting.repository_mut(),
      content,
      Turn {
        clock: &mut *clock,
        exchange,
        quantum_ns,
      },
    ) {
      // A-864 piece 2: a unit stopped at a let-go window ends the turn; its driver brings the window back.
      Ok(Progress::More) if encoding.stopped() => break Ok(Progress::More),
      Ok(Progress::More) => {}
      other => break other,
    }
  };
  paced.close(slates_rt::futures::now_ns(), &mut costs);
  let encoding_waited = encoding.waiting();
  let repo_waited = waiting.take();
  let waited = encoding_waited.or(repo_waited);
  let counters = encoding.counters();
  let past = counters.units_past_quantum.saturating_sub(before);
  let mut past_by_stage = [0_u64; UNITS_PAST_BUDGET_BY_STAGE.len()];
  for ((now, was), into) in counters
    .units_past_quantum_by_stage
    .iter()
    .zip(before_by_stage)
    .zip(&mut past_by_stage)
  {
    *into = now.saturating_sub(was);
  }
  Advanced {
    progress,
    waited,
    past,
    past_by_stage,
  }
}

/// Extracts [`REUSE_COUNTED`]-ordered counts from a finished encoding's counters.
fn reuse_counts(counted: slates_git::store::EncodingCounters) -> [u64; REUSE_COUNTED.len()] {
  [
    counted.reused_whole,
    counted.reused_deltas,
    counted.reuse_refused,
    counted.reuse_no_entry,
    counted.reuse_unread,
    counted.reuse_crc_missed,
  ]
}

/// Removes an aborted encoding inside a lend and discharges what it charged the content store
/// without settling (`turn_uncounted` settles strictly outside `lent_state`).
fn drop_encoding_lent(state: &mut ShardState, id: RepositoryId) {
  let stores = &mut state.vcs_stores;
  if let Some(mut active) = stores.encodings.active.remove(&id)
    && let Some(content) = stores.content.as_mut()
  {
    active.encoding.release(content);
  }
  stores.encodings.pre_pins.remove(&id);
  stores.encodings.pending_waits.remove(&id);
}

/// Applies the outcome of [`advance_encoding`] to `state`'s encoding table, syncing retained pins
/// against `Encoding::progress_epoch()`, and returns `(turned, kept_bytes, reused_counts)`.
fn finish_turn(
  state: &mut ShardState,
  id: RepositoryId,
  encoding_at: Option<(u64, usize)>,
  progress: Option<Result<Progress, StoreRefused>>,
  waited: Option<slates_git::store::packed::Waited>,
) -> (Turned, u64, [u64; REUSE_COUNTED.len()]) {
  let mut kept = 0;
  let mut reused = [0_u64; REUSE_COUNTED.len()];
  let turned = match (progress, waited) {
    (Some(Ok(Progress::More)), Some(waited)) => {
      if let Some(active) = state.vcs_stores.encodings.active.get_mut(&id) {
        active.sync_pins(true);
      }
      Turned::Waiting(waited)
    }
    (Some(Ok(Progress::More)), None) => {
      if let Some(active) = state.vcs_stores.encodings.active.get_mut(&id) {
        active.sync_pins(false);
      }
      Turned::More
    }
    (Some(Ok(Progress::Done)), _) => {
      if let Some(active) = state.vcs_stores.encodings.active.remove(&id) {
        reused = reuse_counts(active.encoding.counters());
      }
      kept = encoded_bytes(&state.vcs_stores, id, encoding_at);
      state.count(ENCODED, 1);
      Turned::More
    }
    (Some(Err(_)), Some(waited)) => {
      drop_encoding_lent(state, id);
      state
        .vcs_stores
        .encodings
        .sync_pre_phase(id, PrePhase::Begin, 0, true);
      Turned::Waiting(waited)
    }
    (Some(Err(_)), None) | (None, _) => {
      drop_encoding_lent(state, id);
      state.count(REFUSED, 1);
      Turned::Idle
    }
  };
  (turned, kept, reused)
}

/// Records the per-turn encoding counters on `state`.
fn record_turn_counts(state: &mut ShardState, counts: TurnCounts) {
  if counts.begun {
    state.count(BEGUN, 1);
  }
  for (name, by) in REUSE_COUNTED.iter().zip(counts.reused) {
    if by > 0 {
      state.count(name, by);
    }
  }
  if counts.past > 0 {
    state.count(UNITS_PAST_BUDGET, counts.past);
    for (name, by) in UNITS_PAST_BUDGET_BY_STAGE.iter().zip(counts.past_by_stage) {
      state.count(name, by);
    }
  }
  state.count(TURNS, 1);
}

/// [`turn_uncounted`]'s work inside its lend (settled strictly outside `lent_state` by the caller).
fn turn_lent(
  state: &mut ShardState,
  id: RepositoryId,
  clock: &mut dyn Clock,
  quantum_ns: u64,
  exchange: Exchange,
) -> (Turned, u64) {
  let begun = match begin_encoding(&mut state.vcs_stores, id) {
    Begun::Started => true,
    Begun::Existing => false,
    Begun::Idle => return (Turned::Idle, 0),
    Begun::Waiting(waited) => return (Turned::Waiting(waited), 0),
    Begun::Refused => {
      state.count(REFUSED, 1);
      return (Turned::Idle, 0);
    }
  };
  let encoding_at = state
    .vcs_stores
    .encodings
    .active
    .get(&id)
    .map(|active| active.at);
  let advanced = {
    let stores = &mut state.vcs_stores;
    match (
      stores.content.as_mut(),
      stores.entries.get_mut(&id),
      stores.encodings.active.get_mut(&id),
    ) {
      (Some(content), Some(super::RepositoryStore::Git(store)), Some(active)) => {
        Some(advance_encoding(
          &mut active.encoding,
          &mut store.repository,
          content,
          (clock, quantum_ns, exchange),
        ))
      }
      _ => None,
    }
  };
  let (progress, waited, past, past_by_stage) = match advanced {
    Some(advanced) => (
      Some(advanced.progress),
      advanced.waited,
      advanced.past,
      advanced.past_by_stage,
    ),
    None => (None, None, 0, [0_u64; UNITS_PAST_BUDGET_BY_STAGE.len()]),
  };
  let (turned, kept, reused) = finish_turn(state, id, encoding_at, progress, waited);
  record_turn_counts(
    state,
    TurnCounts {
      begun,
      reused,
      past,
      past_by_stage,
    },
  );
  (turned, kept)
}

/// The bytes repository `id`'s version at `at` keeps as its fragments (`Repository::version_fragments_bytes`), once encoded.
fn encoded_bytes(stores: &super::VcsStores, id: RepositoryId, at: Option<(u64, usize)>) -> u64 {
  let (Some(at), Some(content), Some(super::RepositoryStore::Git(store))) =
    (at, stores.content.as_ref(), stores.entries.get(&id))
  else {
    return 0;
  };
  store.repository.version_fragments_bytes(content, at)
}

/// Counter: a version's kept fragments dropped for its repository's overrun (A-724 piece 4). Format: a counter name.
pub(crate) const DROPPED: &str = "vcs_store.git_encode.dropped";

/// The bytes repository `id`'s kept fragments give back if dropped (`Repository::kept_fragment_bytes`): O(1), what of
/// its holding is derived and can be made again (A-724 piece 4). Zero for a store not a git store held here.
pub(crate) fn kept_bytes(state: &ShardState, id: RepositoryId) -> u64 {
  match state.vcs_stores.entries.get(&id) {
    Some(super::RepositoryStore::Git(store)) => store.repository.kept_fragment_bytes(),
    _ => 0,
  }
}

/// Gives back up to `overrun` bytes of repository `id`'s kept fragments, chosen by §4.11's cost model at `pressure`
/// (`slates_vcs::cold::choose`, A-724 piece 4): each version's fragments priced at their bytes against their making
/// again, at the time a byte of this repository's fragments took to make (its usage row's `derive_ns / derive_bytes`)
/// on each read its row says to expect before the next push (its fetches over its answered intakes). The bytes given
/// back. Nothing is dropped while the repository's encoding is under way (it may read a dropped version's entries as a
/// base) or before any of its encodings was measured (nothing to price a rebuild by).
pub(crate) fn relieve(
  state: &mut ShardState,
  id: RepositoryId,
  overrun: u64,
  pressure: f64,
) -> u64 {
  if overrun == 0 || state.vcs_stores.encodings.active.contains_key(&id) {
    return 0;
  }
  let Some(row) = state.vcs_usage.usage(&id) else {
    return 0;
  };
  if row.derive_bytes == 0 {
    return 0;
  }
  let per_byte_ns = amount_of(row.derive_ns) / amount_of(row.derive_bytes);
  let reads = amount_of(row.fetch.begun) / amount_of(row.intake.answered.max(1));
  let price = exchange(state);
  let prices = Prices {
    ns_per_byte: amount_of(price.ns) / amount_of(price.bytes.max(1)),
    pressure,
  };
  let kept: Vec<((u64, usize), u64)> = {
    let stores = &state.vcs_stores;
    match (stores.content.as_ref(), stores.entries.get(&id)) {
      (Some(_), Some(super::RepositoryStore::Git(store))) => store.repository.kept_fragments(),
      _ => return 0,
    }
  };
  let candidates: Vec<Rebuildable> = kept
    .iter()
    .map(|(_, bytes)| Rebuildable {
      bytes: *bytes,
      rebuild_ns: whole_units(amount_of(*bytes) * per_byte_ns),
      reads,
    })
    .collect();
  let chosen = choose(overrun, &candidates, prices);
  if chosen.is_empty() {
    return 0;
  }
  crate::content_holder::charge_held(state);
  super::lend(&mut state.store, &mut state.vcs_stores, 0);
  let mut given = 0u64;
  let mut dropped = 0u64;
  {
    let lent = super::Lent::new(&mut state.store, &mut state.vcs_stores);
    let stores = &mut *lent.stores;
    if let (Some(content), Some(super::RepositoryStore::Git(store))) =
      (stores.content.as_mut(), stores.entries.get_mut(&id))
    {
      for (at, bytes) in chosen.iter().filter_map(|index| kept.get(*index)) {
        if let Ok(true) = store.repository.drop_fragments(content, *at) {
          given = given.saturating_add(*bytes);
          dropped = dropped.saturating_add(1);
        }
      }
    }
  }
  super::settle(state);
  state.count(DROPPED, dropped);
  given
}

/// Drops repository `id`'s encoding under way, if any, and wakes any sibling tasks parked on its
/// bring-back claim: its repository is freed.
pub(crate) fn abandon(state: &mut ShardState, id: RepositoryId) {
  drop_under_way(state, id);
  state.vcs_stores.encodings.behind.remove(&id);
  let wakers = take_claim_wakers(state, id);
  wake_all(wakers);
}

/// Drops repository `id`'s encoding under way (and its retained pins / pending waits), discharging
/// what it charged the content store first (A-856).
fn drop_under_way(state: &mut ShardState, id: RepositoryId) {
  let stores = &mut state.vcs_stores;
  if let Some(mut active) = stores.encodings.active.remove(&id)
    && let Some(content) = stores.content.as_mut()
  {
    active.encoding.release(content);
  }
  stores.encodings.pre_pins.remove(&id);
  stores.encodings.pending_waits.remove(&id);
  super::settle(state);
}

/// Counter: a turn of encoding ahead (the task behind a fetch that stopped waiting) not taken, its repository having no
/// fetch answered now or holding its learned grant already (A-856). Format: a counter name.
pub(crate) const AHEAD_STOPPED: &str = "vcs_store.git_encode.ahead_stopped";

/// Counter: bytes of a repository's derived values given back as it went idle (A-856): its encoding under way's parts
/// and its kept fragments past its learned grant. Format: a counter name.
pub(crate) const GIVEN_BACK_IDLE: &str = "vcs_store.git_encode.given_back_idle";

/// Whether repository `id`'s encoding may be turned ahead of any fetch waiting on it (A-856, main's ruling of
/// 2026-11-22 00:30: derived data made ahead is charged to the repository's learned budget, and nothing grows while no
/// client is connected): only while a fetch of it is answered now, and only while what it holds is within its learned
/// grant (`crate::vcs_share::budget`); none before a grant is learned, so nothing is made ahead without a budget.
fn ahead_allowed(state: &mut ShardState, id: RepositoryId) -> bool {
  if crate::vcs_share::fetches_live(id) == 0 {
    return false;
  }
  let held = crate::vcs_share::held(state, id);
  crate::vcs_share::budget(state, id).is_some_and(|grant| held < grant)
}

/// Gives back what repository `id` holds of derived values as it goes idle (A-856, "given back when idle"): its
/// encoding under way dropped (releasing its retained read pins before pack let-go runs, and its parts' charge with it;
/// the next fetch begins that version again), the objects its reads keep let go (A-860), and its kept
/// fragments past its learned grant given back by §4.11's cost model ([`relieve`]); counted [`GIVEN_BACK_IDLE`]. A
/// repository with no grant learned yet keeps its fragments: nothing tells what they are worth.
pub(crate) fn give_back_idle(state: &mut ShardState, id: RepositoryId) {
  let under_way = state
    .vcs_stores
    .encodings
    .active
    .get(&id)
    .map_or(0, |active| active.encoding.held_bytes());
  drop_under_way(state, id);
  // Goal 93 item 2b: the landed packs it owes a let-go, and any landed pack windows brought back by reads
  // (derivations, encodings, ls-refs tag peels), now that no fetch of it is answered.
  super::let_go_owed(state, id);
  super::let_go_resident_packs(state, id, 0);
  // A-860: what its reads keep (the objects read lately, git's delta base cache) is given back too, its budget kept.
  let recent = state.vcs_stores.git(id).map_or(0, |(content, store)| {
    store.repository.let_go_recent(content)
  });
  let mut given = under_way.saturating_add(recent);
  // A-868: the deflate states the shard's thread keeps are let go too, and what it made and took again counted.
  slates_git::store::deflaters::let_go();
  super::upload::count_deflaters(state);
  if let Some(grant) = crate::vcs_share::budget(state, id) {
    let held = crate::vcs_share::held(state, id);
    if held > grant {
      let pressure = slates_vcs::amount_of(held) / slates_vcs::amount_of(grant.max(1));
      given = given.saturating_add(relieve(state, id, held.saturating_sub(grant), pressure));
    }
  }
  if given > 0 {
    state.count(GIVEN_BACK_IDLE, given);
  }
  super::release_excess_extents(state);
}

/// Whether a task is making repository `id`'s encoding ahead now ([`encode_behind`]).
pub(crate) fn ahead_under_way(state: &ShardState, id: RepositoryId) -> bool {
  state.vcs_stores.encodings.behind.contains(&id)
}

/// Whether a task currently holds the bring-back claim (`Encodings::claimed`) for repository `id`.
pub(crate) fn claim_under_way(state: &ShardState, id: RepositoryId) -> bool {
  state.vcs_stores.encodings.claimed.contains_key(&id)
}

/// Removes `id`'s bring-back claim from `state` and returns any registered sibling waiters to wake.
fn take_claim_wakers(state: &mut ShardState, id: RepositoryId) -> Vec<std::task::Waker> {
  state
    .vcs_stores
    .encodings
    .claimed
    .remove(&id)
    .map_or_else(Vec::new, |entry| entry.waiters)
}

/// Removes `id`'s bring-back claim from `state` only when its monotonic sequence matches `seq`,
/// returning its parked sibling wakers (`None` when absent or sequence mismatches).
fn remove_matching_claim(
  state: &mut ShardState,
  id: RepositoryId,
  seq: u64,
) -> Option<Vec<std::task::Waker>> {
  let encodings = &mut state.vcs_stores.encodings;
  if !encodings
    .claimed
    .get(&id)
    .is_some_and(|entry| entry.seq == seq)
  {
    return None;
  }
  Some(
    encodings
      .claimed
      .remove(&id)
      .map_or_else(Vec::new, |entry| entry.waiters),
  )
}

/// Stashes `pending` into [`Encodings::pending_waits`] whenever an active encoding or pre-encoding
/// wait still exists for `id`.
fn stash_pending_if_active(
  encodings: &mut Encodings,
  id: RepositoryId,
  pending: Option<slates_git::store::packed::Waited>,
) {
  if let Some(waited) = pending
    && (encodings.active.contains_key(&id) || encodings.pre_pins.contains_key(&id))
  {
    encodings.pending_waits.insert(id, waited);
  }
}

/// Releases `id`'s bring-back claim only when its monotonic sequence matches `seq`; when matched
/// and `pending` is still set while an active encoding or pre-encoding wait remains for `id`,
/// stashes `pending` into [`Encodings::pending_waits`] before returning parked sibling wakers.
fn release_claim_if_seq(
  state: &mut ShardState,
  id: RepositoryId,
  seq: u64,
  pending: Option<slates_git::store::packed::Waited>,
) -> Vec<std::task::Waker> {
  let Some(wakers) = remove_matching_claim(state, id, seq) else {
    return Vec::new();
  };
  stash_pending_if_active(&mut state.vcs_stores.encodings, id, pending);
  wakers
}

/// Releases `id`'s bring-back claim on unexpected cancellation (`EncodeWaitGuard::drop`): gives
/// back idle holdings immediately (`A-856`) when zero sibling waiters, zero live fetches, and no
/// background `encode_ahead` task remain so no read pins linger while idle; otherwise preserves
/// `pending` in [`Encodings::pending_waits`] while active and returns parked sibling wakers.
fn release_claim_on_cancel(
  state: &mut ShardState,
  id: RepositoryId,
  seq: u64,
  pending: Option<slates_git::store::packed::Waited>,
) -> Vec<std::task::Waker> {
  let Some(wakers) = remove_matching_claim(state, id, seq) else {
    return Vec::new();
  };
  let lone_idle = wakers.is_empty()
    && crate::vcs_share::fetches_live(id) == 0
    && !state.vcs_stores.encodings.behind.contains(&id);
  if lone_idle {
    give_back_idle(state, id);
    return Vec::new();
  }
  stash_pending_if_active(&mut state.vcs_stores.encodings, id, pending);
  wakers
}

/// Wakes every waiter in `wakers`.
fn wake_all(wakers: Vec<std::task::Waker>) {
  for waker in wakers {
    waker.wake();
  }
}

/// RAII claim marking `id` in [`Encodings::claimed`] while the owning encoding task awaits
/// bring-back. Explicit non-cancel releases ([`Self::release_clean`],
/// [`Self::release_keeping_pending`]) verify the monotonic claim sequence and wake parked sibling
/// drivers strictly outside `with_state_counted` without invoking idle give-back; unexpected
/// cancellation (`Drop`) gives back idle holdings immediately when lone and idle (`A-856`), or
/// stashes `pending_on_cancel` into [`Encodings::pending_waits`] before waking siblings.
struct EncodeWaitGuard {
  id: RepositoryId,
  seq: u64,
  pending_on_cancel: Option<slates_git::store::packed::Waited>,
  armed: bool,
}

impl EncodeWaitGuard {
  /// Claims in-flight bring-back ownership for `id` on `state` if no task already holds it.
  fn claim(
    state: &mut ShardState,
    id: RepositoryId,
    pending: Option<slates_git::store::packed::Waited>,
  ) -> Option<Self> {
    let encodings = &mut state.vcs_stores.encodings;
    if encodings.claimed.contains_key(&id) {
      return None;
    }
    let seq = encodings.next_claim_seq.wrapping_add(1);
    encodings.next_claim_seq = seq;
    encodings.claimed.insert(
      id,
      ClaimEntry {
        seq,
        waiters: Vec::new(),
      },
    );
    Some(Self {
      id,
      seq,
      pending_on_cancel: pending,
      armed: true,
    })
  }

  /// Explicitly releases the bring-back claim without stashing `pending_on_cancel` (used after
  /// `BringOutcome::Ready` or `BringOutcome::PinCapRefused`), waking parked siblings strictly
  /// outside `with_state_counted`.
  fn release_clean(mut self) {
    if !self.armed {
      return;
    }
    self.armed = false;
    self.pending_on_cancel = None;
    let (id, seq) = (self.id, self.seq);
    let wakers =
      crate::state::with_state_counted(|state| release_claim_if_seq(state, id, seq, None))
        .unwrap_or_default();
    wake_all(wakers);
  }

  /// Explicitly releases the bring-back claim while preserving `pending_on_cancel` in
  /// [`Encodings::pending_waits`] (when `active` or `pre_pins` exists), waking parked siblings
  /// strictly outside `with_state_counted` without running cancel-time `give_back_idle`.
  fn release_keeping_pending(mut self) {
    if !self.armed {
      return;
    }
    self.armed = false;
    let (id, seq) = (self.id, self.seq);
    let pending = self.pending_on_cancel.take();
    let wakers =
      crate::state::with_state_counted(|state| release_claim_if_seq(state, id, seq, pending))
        .unwrap_or_default();
    wake_all(wakers);
  }

  /// Releases the claim synchronously while `state` is already borrowed mutably in unit tests.
  #[cfg(test)]
  fn release_in(mut self, state: &mut ShardState) {
    if self.armed {
      self.armed = false;
      self.pending_on_cancel = None;
      let wakers = release_claim_if_seq(state, self.id, self.seq, None);
      wake_all(wakers);
    }
  }
}

impl Drop for EncodeWaitGuard {
  fn drop(&mut self) {
    if !self.armed {
      return;
    }
    self.armed = false;
    let (id, seq) = (self.id, self.seq);
    let pending = self.pending_on_cancel.take();
    let wakers =
      crate::state::with_state_counted(|state| release_claim_on_cancel(state, id, seq, pending))
        .unwrap_or_default();
    wake_all(wakers);
  }
}

/// Result of registering a sibling task's waker on an active bring-back claim.
enum ClaimWait {
  /// The claim is no longer held (or the shard state is absent): caller resumes immediately.
  Released,
  /// The waker was registered in [`Encodings::claimed`] and will wake on claim release.
  Registered,
  /// The per-shard waiter cap (`requests_in_flight_per_shard`) is saturated: caller yields once.
  Capped,
}

/// Registers `waker` (updating `previous` in place when re-polled) on `id`'s active claim entry,
/// bounded by `state.config.requests_in_flight_per_shard` (`AGENTS.md` §2 #8).
fn register_claim_waiter(
  state: &mut ShardState,
  id: RepositoryId,
  previous: Option<&std::task::Waker>,
  waker: &std::task::Waker,
) -> ClaimWait {
  let Some(entry) = state.vcs_stores.encodings.claimed.get_mut(&id) else {
    return ClaimWait::Released;
  };
  let waiters = &mut entry.waiters;
  if let Some(prev) = previous
    && let Some(slot) = waiters.iter_mut().find(|existing| existing.will_wake(prev))
  {
    if !slot.will_wake(waker) {
      *slot = waker.clone();
    }
    return ClaimWait::Registered;
  }
  if waiters.iter().any(|existing| existing.will_wake(waker)) {
    return ClaimWait::Registered;
  }
  if waiters.len() >= state.config.requests_in_flight_per_shard.max(1) {
    return ClaimWait::Capped;
  }
  waiters.push(waker.clone());
  ClaimWait::Registered
}

/// Single-shard future awaiting release of `id`'s bring-back claim via [`Encodings::claimed`].
/// Removes its own registered waker on drop so cancelled or timed-out waiters never linger.
struct WaitForClaim {
  id: RepositoryId,
  registered: Option<std::task::Waker>,
}

impl std::future::Future for WaitForClaim {
  type Output = bool;

  fn poll(
    mut self: std::pin::Pin<&mut Self>,
    cx: &mut std::task::Context<'_>,
  ) -> std::task::Poll<bool> {
    let id = self.id;
    let waker = cx.waker();
    let previous = self.registered.as_ref();
    match crate::state::with_state_counted(|state| {
      register_claim_waiter(state, id, previous, waker)
    }) {
      Some(ClaimWait::Registered) => {
        self.registered = Some(waker.clone());
        std::task::Poll::Pending
      }
      Some(ClaimWait::Capped) => {
        self.registered = None;
        std::task::Poll::Ready(true)
      }
      Some(ClaimWait::Released) | None => {
        self.registered = None;
        std::task::Poll::Ready(false)
      }
    }
  }
}

impl Drop for WaitForClaim {
  fn drop(&mut self) {
    let Some(waker) = self.registered.take() else {
      return;
    };
    let id = self.id;
    let _ = crate::state::with_state_counted(|state| {
      if let Some(entry) = state.vcs_stores.encodings.claimed.get_mut(&id) {
        entry.waiters.retain(|existing| !existing.will_wake(&waker));
      }
    });
  }
}

/// Awaits release of `id`'s bring-back claim via its registered waker (allowing the shard to park
/// with zero `yield_now` spin), falling back to a single cooperative yield only if the per-shard
/// waiter bound is saturated.
async fn wait_for_claim(id: RepositoryId) {
  let capped = WaitForClaim {
    id,
    registered: None,
  }
  .await;
  if capped {
    slates_rt::futures::yield_now().await;
  }
}

/// Awaits [`wait_for_claim`] for at most `remaining_ns`, returning `true` when the claim released
/// and `false` when the caller's wait deadline expired first.
async fn wait_for_claim_within(id: RepositoryId, remaining_ns: u64) -> bool {
  if remaining_ns == 0 {
    return false;
  }
  matches!(
    slates_rt::futures::within(remaining_ns, wait_for_claim(id)).await,
    Ok(Some(()))
  )
}

/// RAII registration keeping `id` in [`Encodings::behind`] while an [`encode_behind`] task lives
/// so normal exit or cancellation removes `id`, lets future fetches spawn a fresh background task,
/// and gives back idle holdings when no fetch or bring-back claim remains active.
struct EncodeBehindGuard {
  id: RepositoryId,
}

impl Drop for EncodeBehindGuard {
  fn drop(&mut self) {
    let id = self.id;
    let _ = crate::state::with_state_counted(|state| {
      state.vcs_stores.encodings.behind.remove(&id);
      if crate::vcs_share::fetches_live(id) == 0
        && !state.vcs_stores.encodings.claimed.contains_key(&id)
      {
        give_back_idle(state, id);
      }
    });
  }
}

/// Initial waited window handed from a timed-out [`encode_within`] to a newly spawned
/// [`encode_ahead`] task along with its in-flight wait claim.
type PendingEncodeWait = (slates_git::store::packed::Waited, EncodeWaitGuard);

/// Derived: whether one uncompleted unit already holding `pinned_so_far` distinct windows may
/// retain one more simultaneous read pin across consecutive [`Turned::Waiting`] stops
/// (`AGENTS.md` §2 #8, R3).
///
/// The first pin of a unit is always permitted so a unit is never starved. Retaining a 2nd or
/// subsequent simultaneous pin requires staying within git's maximum delta chain plus its base and
/// one boundary crossing (`slates_git::store::learn::DEPTH_LIMIT + 2`, 4,097 windows — a derived
/// delta-chain safety ceiling applied uniformly across phases) and keeping at least one full
/// content window of admittable shard headroom after bringing the window back
/// (`admittable_room(state).bytes() >= window`) so one unit cannot exhaust room needed for output
/// fragment bytes or concurrent fetches.
fn can_retain_unit_pin(state: &mut ShardState, pinned_so_far: usize) -> bool {
  if pinned_so_far == 0 {
    return true;
  }
  // Shape: base object plus one window-boundary crossing beyond git's `DEPTH_LIMIT`.
  let chain_cap =
    usize::try_from(slates_git::store::learn::DEPTH_LIMIT.saturating_add(2)).unwrap_or(usize::MAX);
  let next_len = pinned_so_far.saturating_add(1);
  if next_len > chain_cap {
    return false;
  }
  let window = state.vcs_stores.content().map_or(1_u64, |content| {
    u64::try_from(content.window()).unwrap_or(u64::MAX).max(1)
  });
  super::admittable_room(state).bytes() >= window
}

/// Owner of a repository's current uncompleted unit pin list.
#[derive(Clone, Copy)]
enum PinOwner {
  /// Pins owned by [`ActiveEncoding`] in [`Encodings::active`].
  Active,
  /// Pins owned by [`PrePins`] in [`Encodings::pre_pins`].
  Pre,
}

/// Returns `(owner, pinned_so_far)` when `window` needs to be inserted into `id`'s pin list, or
/// `None` when `window` is already pinned (deduplicated) or no encoding/pre-encoding state exists.
///
/// Checks [`Encodings::pre_pins`] before [`Encodings::active`] because [`turn`] runs `git_derive`
/// ahead of `ActiveEncoding`: a concurrent push landing unwalked versions while an encoding is
/// paused enters [`PrePhase::Derive`], so its read pins must route to `pre_pins` (cleared on
/// `Deriving::progress_epoch` / `DERIVED`) rather than leaking into the paused `ActiveEncoding`.
fn pin_target(
  encodings: &Encodings,
  id: RepositoryId,
  window: slates_vcs::ContentId,
) -> Option<(PinOwner, usize)> {
  if let Some(pre) = encodings.pre_pins.get(&id) {
    return (!pre.pins.iter().any(|(pinned, _)| *pinned == window))
      .then_some((PinOwner::Pre, pre.pins.len()));
  }
  let active = encodings.active.get(&id)?;
  (!active.pins.iter().any(|(pinned, _)| *pinned == window))
    .then_some((PinOwner::Active, active.pins.len()))
}

/// Fails closed when retaining another simultaneous unit pin exceeds [`can_retain_unit_pin`].
/// Dropping a `PrePhase::Derive` pre-pin also abandons the stalled derivation without touching an
/// unrelated paused [`ActiveEncoding`].
fn refuse_pin_cap(state: &mut ShardState, id: RepositoryId, owner: PinOwner) {
  match owner {
    PinOwner::Active => drop_under_way(state, id),
    PinOwner::Pre => {
      if let Some(pre) = state.vcs_stores.encodings.pre_pins.remove(&id)
        && pre.phase == PrePhase::Derive
      {
        super::git_derive::abandon(state, id);
      }
    }
  }
  state.count(REFUSED, 1);
}

/// Appends `pin` to `id`'s active encoding or pre-encoding pin list.
fn push_unit_pin(
  encodings: &mut Encodings,
  id: RepositoryId,
  owner: PinOwner,
  pin: (slates_vcs::ContentId, super::read_through::Reading),
) {
  match owner {
    PinOwner::Active => {
      if let Some(active) = encodings.active.get_mut(&id) {
        active.pins.push(pin);
      }
    }
    PinOwner::Pre => {
      if let Some(pre) = encodings.pre_pins.get_mut(&id) {
        pre.pins.push(pin);
      }
    }
  }
}

/// Attaches a brought-back or concurrently resident `(window, held)` pin to repository `id`'s
/// active encoding (or pre-encoding wait), deduplicating by `window` and enforcing
/// [`can_retain_unit_pin`]. Fails closed (dropping the encoding and counting [`REFUSED`]) if a
/// single uncompleted unit exceeds the derived bound.
fn store_brought_pin(
  state: &mut ShardState,
  id: RepositoryId,
  window: slates_vcs::ContentId,
  held: super::read_through::Reading,
) -> bool {
  let Some((owner, pinned_so_far)) = pin_target(&state.vcs_stores.encodings, id, window) else {
    return true;
  };
  if !can_retain_unit_pin(state, pinned_so_far) {
    refuse_pin_cap(state, id, owner);
    return false;
  }
  push_unit_pin(&mut state.vcs_stores.encodings, id, owner, (window, held));
  true
}

/// Whether `waited`'s pack window is currently resident (not away) in the shard's content store.
fn window_resident(waited: slates_git::store::packed::Waited) -> bool {
  crate::state::with_state(|state| {
    let content = state.vcs_stores.content()?;
    let (window, _, _) = content.window_holding(&waited.pack, waited.len, waited.offset)?;
    Some(!content.is_away(&window))
  })
  .flatten()
  .unwrap_or(false)
}

/// Resolves `waited`'s window identity in the shard's content store and acquires an upfront
/// [`super::read_through::Reading`] pin before awaiting bring-back so a concurrently restored
/// window cannot be evicted before it is attached to [`Encodings`].
fn pre_pin_waited(
  waited: slates_git::store::packed::Waited,
) -> Option<(slates_vcs::ContentId, super::read_through::Reading)> {
  let window = crate::state::with_state(|state| {
    let content = state.vcs_stores.content()?;
    let (window, _, _) = content.window_holding(&waited.pack, waited.len, waited.offset)?;
    Some(window)
  })
  .flatten()?;
  let pin = super::named_objects::pin_windows(vec![window]);
  Some((window, super::read_through::Reading::pin(pin)))
}

/// Outcome of bringing back a waited pack window and attaching its read pin to [`Encodings`].
enum BringOutcome {
  /// Window is resident and pinned on [`Encodings`]: resume turning.
  Ready,
  /// Retaining the pin exceeded [`can_retain_unit_pin`] (encoding dropped and counted [`REFUSED`]).
  PinCapRefused,
  /// Window could not be brought back and remains away: retry once, then stop via `last_failed`.
  Unavailable,
}

/// Settles the result of `brought_back_own` against the upfront `pre_pin`, storing either `held`
/// or the pre-acquired pin (when the window became resident concurrently) on `Encodings`.
fn settle_brought_pin(
  id: RepositoryId,
  waited: slates_git::store::packed::Waited,
  held: super::read_through::Reading,
  pre_pin: Option<(slates_vcs::ContentId, super::read_through::Reading)>,
) -> BringOutcome {
  let pin = if held.holds() {
    pre_pin.map(|(window, _)| (window, held))
  } else if window_resident(waited) {
    pre_pin
  } else {
    return BringOutcome::Unavailable;
  };
  let Some((window, reading)) = pin else {
    return BringOutcome::Ready;
  };
  match crate::state::with_state_counted(|state| store_brought_pin(state, id, window, reading)) {
    Some(true) => BringOutcome::Ready,
    Some(false) | None => BringOutcome::PinCapRefused,
  }
}

/// Handles a [`Turned::Waiting`] turn result for [`encode_ahead`] and [`encode_within`], holding
/// `claim` across `brought_back_own`, pre-pinning `waited`'s window so concurrently resident
/// windows stay pinned on [`ActiveEncoding`] / [`PrePins`] within [`can_retain_unit_pin`],
/// retrying once on [`BringOutcome::Unavailable`] while preserving `pending_waits` across both
/// attempts so `Encoding::stopped_at` and `pending_waits` never diverge, and stopping cleanly when
/// the retry also fails or the per-unit pin bound refuses.
async fn await_waited(
  id: RepositoryId,
  waited: slates_git::store::packed::Waited,
  claim: EncodeWaitGuard,
  last_failed: &mut Option<slates_git::store::packed::Waited>,
) -> bool {
  let pre_pin = pre_pin_waited(waited);
  let held = super::upload::brought_back_own(Some(waited))
    .await
    .unwrap_or_default();
  let outcome = settle_brought_pin(id, waited, held, pre_pin);
  match outcome {
    BringOutcome::Ready => {
      claim.release_clean();
      *last_failed = None;
      true
    }
    BringOutcome::PinCapRefused => {
      claim.release_clean();
      false
    }
    BringOutcome::Unavailable => {
      let already_retried = *last_failed == Some(waited);
      claim.release_keeping_pending();
      if already_retried {
        return false;
      }
      *last_failed = Some(waited);
      slates_rt::futures::yield_now().await;
      true
    }
  }
}

/// Outcome of one guarded encoding turn on a shard, pairing [`Turned::Waiting`] with its
/// non-optional [`EncodeWaitGuard`] claim.
enum ClaimedTurn {
  /// More turns remain: yield and turn again.
  More,
  /// Every version's fragments are kept (or ahead encoding stopped).
  Idle,
  /// A read met a let-go pack window and this task holds the bring-back claim.
  Waiting(slates_git::store::packed::Waited, EncodeWaitGuard),
  /// Another task on this shard holds the bring-back claim for this repository.
  Claimed,
}

/// Runs one encoding turn on `state` and atomically claims [`Encodings::claimed`] when the turn
/// pauses on a let-go pack window so sibling drivers await claim release.
fn claimed_turn(state: &mut ShardState, id: RepositoryId) -> ClaimedTurn {
  match turn(state, id) {
    Turned::More => ClaimedTurn::More,
    Turned::Idle => ClaimedTurn::Idle,
    Turned::Claimed => ClaimedTurn::Claimed,
    Turned::Waiting(waited) => match EncodeWaitGuard::claim(state, id, Some(waited)) {
      Some(claim) => ClaimedTurn::Waiting(waited, claim),
      None => ClaimedTurn::Claimed,
    },
  }
}

/// Returns whether [`encode_ahead`] may continue for `id`, counting [`AHEAD_STOPPED`] when not
/// allowed (`A-856`).
fn check_ahead_allowed(state: &mut ShardState, id: RepositoryId) -> bool {
  if ahead_allowed(state, id) {
    return true;
  }
  state.count(AHEAD_STOPPED, 1);
  false
}

/// One guarded turn of [`encode_ahead`], stopping when ahead encoding is no longer allowed
/// (`EncodeBehindGuard::drop` runs [`give_back_idle`] on exit when idle and unclaimed; `A-856`).
fn ahead_turn(state: &mut ShardState, id: RepositoryId) -> ClaimedTurn {
  if !check_ahead_allowed(state, id) {
    return ClaimedTurn::Idle;
  }
  claimed_turn(state, id)
}

/// Runs one async step of [`encode_ahead`], returning whether the loop should keep turning.
async fn ahead_step(
  id: RepositoryId,
  turned: Option<ClaimedTurn>,
  last_failed: &mut Option<slates_git::store::packed::Waited>,
) -> bool {
  match turned {
    Some(ClaimedTurn::More) => {
      *last_failed = None;
      slates_rt::futures::yield_now().await;
      true
    }
    Some(ClaimedTurn::Claimed) => {
      wait_for_claim(id).await;
      true
    }
    Some(ClaimedTurn::Waiting(waited, claim)) => await_waited(id, waited, claim, last_failed).await,
    Some(ClaimedTurn::Idle) | None => false,
  }
}

/// Turns repository `id`'s encoding ahead, behind a fetch that stopped waiting (A-718 continued, A-856), yielding
/// between turns: while [`ahead_allowed`] allows it, until every version's fragments are kept. Checks
/// [`ahead_allowed`] before awaiting any handed-off `initial` wait so no disk bring-back runs while idle or past
/// grant; `EncodeBehindGuard::drop` gives back idle holdings (`give_back_idle`) on exit whenever no fetch or claim
/// remains active. Returns at once where the shard's state is not lent.
async fn encode_ahead(id: RepositoryId, initial: Option<PendingEncodeWait>) {
  let mut last_failed = None;
  if let Some((waited, claim)) = initial {
    let allowed =
      crate::state::with_state_counted(|state| check_ahead_allowed(state, id)).unwrap_or(false);
    if !allowed {
      claim.release_keeping_pending();
      return;
    }
    if !await_waited(id, waited, claim, &mut last_failed).await {
      return;
    }
  }
  loop {
    let turned = crate::state::with_state_counted(|state| ahead_turn(state, id));
    if !ahead_step(id, turned, &mut last_failed).await {
      return;
    }
  }
}

/// A fetch's encoding (A-718 continued): repository `id`'s encoding turned a turn at a time, yielding between, for at most
/// [`FETCH_WAIT_NS`]; past it the fetch answers, and a task finishes the encoding behind it ([`encode_behind`]).
/// Skips pre-encoding when every object in the repository already lies packed (`!has_unpacked_objects`): A-859/A-864's
/// streaming upload reuses those packed entries directly in pack order with bounded window look-ahead, avoiding
/// duplicating landed packs into un-evictable in-RAM fragments or starving live fetches.
pub(crate) async fn encode_for_fetch(id: RepositoryId) {
  #[cfg(test)]
  if NO_FETCH_WAIT.with(core::cell::Cell::get) {
    return;
  }
  let needs_encode = crate::state::with_state(|state| {
    state
      .vcs_stores
      .git_ref(id)
      .is_some_and(|(_, store)| store.repository.has_unpacked_objects())
  })
  .unwrap_or(false);
  if !needs_encode {
    return;
  }
  encode_within(id, FETCH_WAIT_NS).await;
}

#[cfg(test)]
thread_local! {
  /// Whether a fetch on this shard answers without waiting for its repository's encoding (a test's shard, set through
  /// `crate::daemon::observe_at`): its stream then sends what is unencoded through its loose stage, as a fetch of a
  /// history too long to encode within [`FETCH_WAIT_NS`] does (git/git's r130).
  pub(crate) static NO_FETCH_WAIT: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// Next step after one turn of [`encode_within`].
enum WithinStep {
  /// Keep driving turns.
  Continue,
  /// Return this idle boolean to the caller.
  Return(bool),
}

/// Executes one async step of [`encode_within`] against its remaining wait budget `remaining_ns`.
async fn within_step(
  id: RepositoryId,
  turned: Option<ClaimedTurn>,
  remaining_ns: u64,
  last_failed: &mut Option<slates_git::store::packed::Waited>,
) -> WithinStep {
  match turned {
    Some(ClaimedTurn::More | ClaimedTurn::Claimed) if remaining_ns == 0 => {
      encode_behind(id, None);
      WithinStep::Return(false)
    }
    Some(ClaimedTurn::Waiting(waited, claim)) if remaining_ns == 0 => {
      encode_behind(id, Some((waited, claim)));
      WithinStep::Return(false)
    }
    Some(ClaimedTurn::More) => {
      *last_failed = None;
      slates_rt::futures::yield_now().await;
      WithinStep::Continue
    }
    Some(ClaimedTurn::Claimed) => {
      if wait_for_claim_within(id, remaining_ns).await {
        WithinStep::Continue
      } else {
        encode_behind(id, None);
        WithinStep::Return(false)
      }
    }
    Some(ClaimedTurn::Waiting(waited, claim)) => {
      if await_waited(id, waited, claim, last_failed).await {
        WithinStep::Continue
      } else {
        WithinStep::Return(false)
      }
    }
    Some(ClaimedTurn::Idle) | None => WithinStep::Return(true),
  }
}

/// [`encode_for_fetch`] with the wait `wait_ns` long: whether the encoding was idle when it returned.
pub(crate) async fn encode_within(id: RepositoryId, wait_ns: u64) -> bool {
  let began = slates_rt::futures::now_ns();
  let mut last_failed = None;
  loop {
    let turned = crate::state::with_state_counted(|state| claimed_turn(state, id));
    let elapsed = slates_rt::futures::now_ns().saturating_sub(began);
    let remaining_ns = wait_ns.saturating_sub(elapsed);
    if let WithinStep::Return(idle) = within_step(id, turned, remaining_ns, &mut last_failed).await
    {
      return idle;
    }
  }
}

/// Starts a task finishing repository `id`'s encoding behind a fetch that stopped waiting, unless
/// one is at it already; counted [`BEHIND`]. Duplicate registration and spawn refusal are
/// non-destructive: the active encoding and its retained pins remain intact, any handed-off
/// `waited` window is preserved in [`Encodings::pending_waits`], and `initial`'s
/// [`EncodeWaitGuard`] is released strictly outside `with_state_counted` so running tasks wake and
/// continue cleanly.
fn encode_behind(id: RepositoryId, initial: Option<PendingEncodeWait>) {
  let registered = crate::state::with_state_counted(|state| {
    state.count(BEHIND, 1);
    state.vcs_stores.encodings.behind.insert(id)
  })
  .unwrap_or(false);
  if !registered {
    if let Some((_, claim)) = initial {
      claim.release_keeping_pending();
    }
    return;
  }
  let behind = async move {
    let _behind_guard = EncodeBehindGuard { id };
    encode_ahead(id, initial).await;
  };
  match slates_rt::futures::spawn(behind) {
    Ok(task) => {
      let _ = slates_rt::futures::detach(task);
    }
    // No task to spare: `behind` (and any `EncodeWaitGuard`) has already dropped outside
    // `with_state_counted` while `id` was still in `behind`, stashing any pending wait before
    // waking siblings.
    Err(_) => {
      let _ = crate::state::with_state_counted(|state| {
        state.vcs_stores.encodings.behind.remove(&id);
      });
    }
  }
}

/// The units repository `id`'s encoding under way has done (none when none is under way): a test's sign that its turns
/// progress (`vcs_store::upload::tests`'s judge of a drive).
#[cfg(test)]
pub(crate) fn units_done(state: &ShardState, id: RepositoryId) -> Option<u64> {
  state
    .vcs_stores
    .encodings
    .active
    .get(&id)
    .map(|active| active.encoding.counters().units)
}

#[cfg(test)]
#[path = "git_encode/tests.rs"]
mod tests;
