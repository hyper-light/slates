//! A git repository's versions admitted with no walk derived on the owner shard before a fetch reads them (A-614
//! amended, main's ruling (A) of 2026-11-21; `slates_git::store::Deriving`).
//!
//! **Why.** A create, a rewrite and a fast-forward over sets never walked are admitted with no walk, so git/git's whole
//! history, 1,027 refs mostly tags at old commits, is decided in time about its new objects rather than refs times
//! history. Their versions' sets (what each reaches, D(k)) are the closures of their heads, derived when a reader first
//! needs them. Upload-pack reads them for every fetch (its negotiation, its gather, its fragments), from the generation
//! a fetch holds, which copies the repository's memo of derived sets when it is made.
//!
//! **What it does.** Before a fetch holds its generation (beside the encoding of fragments, `super::git_encode`, which
//! reads D(k) too), the request drives [`turn`] until it answers [`Turned::Idle`]: each turn takes the repository's
//! derivation under way, or begins one of every version not yet known (`Repository::deriving_due`, the oldest heads
//! first, so each derivation's search back finds the one before as its base), and runs it for the shard's quantum on its
//! clock, at least one unit, keeping each version's sets as it comes (`Repository::keep_derived`), and goes on so while
//! nobody else waits on the shard, to the step's ceiling (A-783's pace, as a push's build runs): a clone of git/git's
//! branches derived 8 versions in 3,024,021 turns, a few units each, each paying the shard's lend, its settle and a
//! yield (r52, 465 s). The request yields between turns. Unlike an encoding, a derivation is never left behind a fetch: the fetch's answer is made from these
//! sets, so it waits for them, a unit a turn, the shard free between.
//!
//! **Bounds.** One derivation a repository, kept between turns, so the derivations under way are bounded by the
//! partition's repositories; each holds its queue of versions (the versions' own count bounds it) and its walk (a
//! history's objects at most). The derived values are content, charged to the shard as the content store's puts are,
//! and refused past its room, typed: a refusal drops the derivation, counted ([`REFUSED`]), and the fetch answers what
//! it can (a version still unknown refuses it, typed).
//!
//! **Cancellation.** The derivation lives in the map, keyed by its repository; a request dropped between turns leaks
//! nothing, the next fetch carries it on, and freeing the repository drops it ([`abandon`]).

use std::collections::BTreeMap;
use std::fmt;

use slates_db::catalog::RepositoryId;
use slates_git::store::hook_view::Quantum;
use slates_git::store::{Derived, Deriving};

use super::upload::ShardClock;
use crate::state::ShardState;

/// Counter: a version's sets derived and kept. Format: a counter name.
pub(crate) const DERIVED: &str = "vcs_store.git_derive.derived";
/// Counter: the nanoseconds a derivation's turns took on the shard's clock, each turn that turned one (main 01a20182's
/// order of 2026-11-25: what a first clone's first pack byte spends deriving its tags, measured rather than told by
/// difference). Format: a counter name.
pub(crate) const NS: &str = "vcs_store.git_derive.ns";
/// Counter: a derivation's turns: those that turned one, never a call that found nothing to derive (every encoding turn
/// asks first). Format: a counter name.
pub(crate) const TURNS: &str = "vcs_store.git_derive.turns";
/// Counter: a derivation refused (the content store's room, a damaged record), dropped. Format: a counter name.
pub(crate) const REFUSED: &str = "vcs_store.git_derive.refused";
/// Counter: a derivation's turns that ended early because someone else waited on the shard (A-783's pace: it runs to the
/// step's ceiling only while nobody waits). Read beside [`TURNS`], what tells turns the work's time took from turns its
/// shard's other work asked for. Format: a counter name.
pub(crate) const TURNS_YIELDED: &str = "vcs_store.git_derive.turns_yielded";
/// Counter: of those, a reader's ([`READ_TURNS`]): what tells a request's turns its own work's ceiling ended from those
/// it gave the shard's other tasks, which a slow host's tasks ask more of. Format: a counter name.
pub(crate) const READ_TURNS_YIELDED: &str = "vcs_store.git_derive.read_turns_yielded";

/// Lifecycle state of the single background [`derive_behind`] task for one repository.
struct BehindRun {
  /// Monotonic generation identifying this task instance so an abandoned task never clobbers or
  /// shares state with a subsequent [`derive_behind`] spawn.
  generation: u64,
  /// Waker registered while parked behind live fetch generation forks (`git_forks`).
  waker: Option<std::task::Waker>,
}

/// The derivations under way, one a repository (the module doc's bounds), the repositories a task
/// derives behind a push ([`derive_behind`]), and active foreground readers.
#[derive(Default)]
pub(crate) struct Derivings {
  /// In-progress derivation state per repository.
  under_way: BTreeMap<RepositoryId, Deriving>,
  /// Active background [`derive_behind`] task per repository (generation + optional park waker).
  behind: BTreeMap<RepositoryId, BehindRun>,
  /// Reference count of active foreground [`derive_for_read`] readers per repository.
  readers: BTreeMap<RepositoryId, u64>,
  /// Monotonic generator for [`BehindRun::generation`].
  next_behind: u64,
}

/// Counter: background [`derive_behind`] runs parked event-driven while a live fetch held a
/// generation fork on the same repository, preventing shard contention on cold clones.
/// Format: a counter name.
pub(crate) const BEHIND_DEFERRED: &str = "vcs_store.git_derive.behind_deferred";

/// Counter: a derivation behind a push that stopped because a reader came to drive it ([`derive_behind`]): the reader
/// turns the derivation kept under way alone. Format: a counter name.
pub(crate) const BEHIND_HANDED: &str = "vcs_store.git_derive.behind_handed";

/// Counter: a derivation begun behind a push as it ended ([`derive_behind`]), so the repository's first fetch after it
/// finds its versions' sets known. Format: a counter name.
pub(crate) const BEHIND: &str = "vcs_store.git_derive.behind";

impl fmt::Debug for Derivings {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter
      .debug_set()
      .entries(self.under_way.keys())
      .finish()
  }
}

/// What a turn of a repository's derivation came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Turned {
  /// A derivation is under way, or versions are still unknown: the caller yields and turns again.
  More,
  /// Every version's sets are known (or the store is not a git store held here, or its derivation was refused).
  Idle,
  /// A read met a window let go (goal 93 item 2b): the caller brings it back ([`super::read_through::bring_back`]) and
  /// turns again. The derivation under way is kept in place and resumed at the exact unit that met the away window
  /// without restarting the version's walk from scratch.
  Waiting(slates_git::store::packed::Waited),
}

/// Counter: a derivation's turns a reader drove (a request's [`derive_for_read`], an encoding's turn): what a request
/// waited on. Format: a counter name.
pub(crate) const READ_TURNS: &str = "vcs_store.git_derive.read_turns";
/// Counter: a derivation's turns the task behind a push drove ([`derive_behind`]), each a quantum at most. Format: a
/// counter name.
pub(crate) const BEHIND_TURNS: &str = "vcs_store.git_derive.behind_turns";
/// Counters: the nanoseconds and the versions a reader's turns took and derived, and the task behind's, beside [`NS`] and
/// [`DERIVED`] (main 01a20182's order of 2026-11-25: whether the clone's slower units were a reader's or the task behind's,
/// and its turns' before or after the hand-over). Format: counter names, in the order read ns, read derived, behind ns,
/// behind derived.
pub(crate) const BY_DRIVER: [&str; 4] = [
  "vcs_store.git_derive.read_ns",
  "vcs_store.git_derive.read_derived",
  "vcs_store.git_derive.behind_ns",
  "vcs_store.git_derive.behind_derived",
];
/// Counter: a reader's derivation that ended with versions still due (a window it could not bring back, or a turn that
/// found none to take while others remained): the reader went on without them. Format: a counter name.
pub(crate) const READ_LEFT_DUE: &str = "vcs_store.git_derive.read_left_due";

/// One turn of repository `id`'s derivation (the module doc), within the shard's quantum on its clock, as a reader turns
/// it.
pub(crate) fn turn(state: &mut ShardState, id: RepositoryId) -> Turned {
  turn_as(state, id, Driver::Reader)
}

/// [`turn`], driven by `driver`: a reader's runs while nobody else waits, to the step's ceiling (A-783); the task behind a
/// push's one quantum at most, since no client waits on it (main 01a20182's ruling of 2026-11-25), so whatever comes to
/// the shard meets it within a quantum. Counted [`READ_TURNS`] or [`BEHIND_TURNS`] beside [`TURNS`].
fn turn_as(state: &mut ShardState, id: RepositoryId, driver: Driver) -> Turned {
  let has_work = state.vcs_stores.derivings.under_way.contains_key(&id)
    || state
      .vcs_stores
      .git_ref(id)
      .is_some_and(|(_, store)| store.repository.derivations_due());
  if !has_work {
    return Turned::Idle;
  }
  let quantum_ns = state.config.step_quantum_ns();
  let began = slates_rt::futures::now_ns();
  crate::content_holder::charge_held(state);
  super::lend(&mut state.store, &mut state.vcs_stores, 0);
  let outcome = super::lent_state(state, |state| turn_lent(state, id, (quantum_ns, driver)));
  super::settle(state);
  let Some((turned, derived, refused)) = outcome else {
    // Nothing to derive: no turn of a derivation, and none counted (main 01a20182, 2026-11-25: every encoding turn asks
    // here first, so counting these read as a derivation spinning, 63,153 turns deriving nothing in one clone).
    return Turned::Idle;
  };
  state.count(TURNS, 1);
  state.count(
    match driver {
      Driver::Reader => READ_TURNS,
      Driver::Behind(_) => BEHIND_TURNS,
    },
    1,
  );
  let took = slates_rt::futures::now_ns().saturating_sub(began);
  state.count(NS, took);
  let [ns, kept] = match driver {
    Driver::Reader => [BY_DRIVER[0], BY_DRIVER[1]],
    Driver::Behind(_) => [BY_DRIVER[2], BY_DRIVER[3]],
  };
  state.count(ns, took);
  if derived > 0 {
    state.count(kept, derived);
  }
  if YIELDED.with(|yielded| yielded.replace(false)) {
    state.count(TURNS_YIELDED, 1);
    if driver == Driver::Reader {
      state.count(READ_TURNS_YIELDED, 1);
    }
  }
  if derived > 0 {
    state.count(DERIVED, derived);
  }
  if refused {
    state.count(REFUSED, 1);
  }
  turned
}

/// Re-inserts `deriving` for `id` when unfinished so the next turn resumes in place.
fn keep_if_unfinished(derivings: &mut Derivings, id: RepositoryId, deriving: Deriving) {
  if !deriving.is_done() {
    derivings.under_way.insert(id, deriving);
  }
}

/// [`turn`]'s work inside its lend: what it came to, the versions it kept, and whether it was refused; none where there
/// was no derivation to turn (no git store of `id` here, or every version's sets known).
fn turn_lent(
  state: &mut ShardState,
  id: RepositoryId,
  (quantum_ns, driver): (u64, Driver),
) -> Option<(Turned, u64, bool)> {
  let stores = &mut state.vcs_stores;
  let (Some(content), Some(super::RepositoryStore::Git(store))) =
    (stores.content.as_mut(), stores.entries.get_mut(&id))
  else {
    return None;
  };
  let repository = &store.repository;
  let deriving = match stores.derivings.under_way.remove(&id) {
    Some(deriving) => deriving,
    None if repository.derivations_due() => repository.deriving_due(content),
    None => return None,
  };
  let mut deriving = deriving;
  let scope = super::WaitingScope::enter(repository);
  let (outcome, derived) = paced(repository, content, &mut deriving, (quantum_ns, driver));
  let answer = match outcome {
    Ok(Turned::More) => {
      keep_if_unfinished(&mut stores.derivings, id, deriving);
      (Turned::More, derived, false)
    }
    Ok(Turned::Idle) => (Turned::Idle, derived, false),
    Ok(Turned::Waiting(waited)) => {
      keep_if_unfinished(&mut stores.derivings, id, deriving);
      (Turned::Waiting(waited), derived, false)
    }
    // A read that met a window let go: waited for, never refused. `walk_unit` and `derive_unit`
    // leave `deriving` positioned at the exact object that met the away window, so keep `deriving`
    // in place and resume without restarting the version's walk from scratch.
    Err(_) => match scope.take() {
      Some(waited) => {
        keep_if_unfinished(&mut stores.derivings, id, deriving);
        (Turned::Waiting(waited), derived, false)
      }
      None => (Turned::Idle, derived, true),
    },
  };
  Some(answer)
}

thread_local! {
  /// Whether this shard's turn under way ended early because someone else waited ([`TURNS_YIELDED`]), read and cleared
  /// by [`turn`] once its lend ends.
  static YIELDED: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// Turns of `deriving` while nobody else waits on the shard, to the step's ceiling (A-783's pace, the module doc), each
/// version kept as it comes: what came of it, and the versions kept.
fn paced(
  repository: &slates_git::store::Repository,
  content: &mut slates_vcs::ContentStore,
  deriving: &mut Deriving,
  (quantum_ns, driver): (u64, Driver),
) -> (Result<Turned, slates_git::store::StoreRefused>, u64) {
  let began = slates_rt::futures::now_ns();
  // The task behind a push turns one quantum (a ceiling of the quantum ends it after its first); a reader to the ceiling.
  let ceiling = match driver {
    Driver::Behind(_) => quantum_ns,
    Driver::Reader => slates_rt::futures::step_ceiling_ns()
      .unwrap_or(quantum_ns)
      .max(quantum_ns),
  };
  let go_on = || {
    if slates_rt::futures::others_waiting() {
      YIELDED.with(|yielded| yielded.set(true));
      return false;
    }
    slates_rt::futures::now_ns().saturating_sub(began) < ceiling.saturating_sub(quantum_ns)
  };
  let mut clock = ShardClock;
  let mut derived = 0u64;
  loop {
    let quantum = Quantum {
      clock: &mut clock,
      ns: quantum_ns,
    };
    match repository.derive_turn(content, deriving, quantum) {
      Ok(Derived::More) if go_on() => {}
      Ok(Derived::More) => return (Ok(Turned::More), derived),
      Ok(Derived::Sets {
        green,
        version,
        sets,
      }) => {
        if let Err(refused) = repository.keep_derived(content, (green, version), &sets) {
          return (Err(refused), derived);
        }
        derived = derived.saturating_add(1);
        if !go_on() {
          return (Ok(Turned::More), derived);
        }
      }
      // Done with the versions it queued; a push meanwhile may have left more, which the next turn queues.
      Ok(Derived::Done) => {
        let due = repository.derivations_due();
        return (Ok(if due { Turned::More } else { Turned::Idle }), derived);
      }
      Err(refused) => return (Err(refused), derived),
    }
  }
}

/// Where repository `id`'s derivation behind a push stands (a test's look, for a read that must arrive mid-derivation):
/// whether the task behind still runs ([`derive_behind`]), and whether a derivation is kept under way between its turns.
#[cfg(test)]
pub(crate) fn behind_and_under_way(state: &ShardState, id: RepositoryId) -> (bool, bool) {
  let derivings = &state.vcs_stores.derivings;
  (
    derivings.behind.contains_key(&id),
    derivings.under_way.contains_key(&id),
  )
}

/// Monotonic count of completed derivation units for repository `id`'s derivation under way, if any.
pub(crate) fn progress_epoch(state: &ShardState, id: RepositoryId) -> Option<u64> {
  state
    .vcs_stores
    .derivings
    .under_way
    .get(&id)
    .map(Deriving::progress_epoch)
}

/// Wakes a background [`derive_behind`] task parked while a live fetch held a generation fork on
/// `id`.
pub(crate) fn wake_behind(state: &mut ShardState, id: RepositoryId) {
  if let Some(waker) = state
    .vcs_stores
    .derivings
    .behind
    .get_mut(&id)
    .and_then(|run| run.waker.take())
  {
    waker.wake();
  }
}

/// Drops repository `id`'s derivation under way, if any, and retires any parked [`derive_behind`]
/// task so it wakes and exits cleanly without waiting for active fetch forks.
pub(crate) fn abandon(state: &mut ShardState, id: RepositoryId) {
  state.vcs_stores.derivings.under_way.remove(&id);
  if let Some(run) = state.vcs_stores.derivings.behind.remove(&id)
    && let Some(waker) = run.waker
  {
    waker.wake();
  }
}

/// Gives back the repository's delta-base cache populated by [`derive_behind`] once the background
/// derivation parks or ends with no active foreground reader, encoding, or push intake on `id`,
/// preventing idle `reading.recent` memory from inflating peak RSS on live or subsequent clones.
fn release_behind_recent(state: &mut ShardState, id: RepositoryId) {
  if state.vcs_stores.derivings.readers.contains_key(&id)
    || super::git_encode::ahead_under_way(state, id)
    || super::git_encode::claim_under_way(state, id)
    || crate::vcs_share::intakes_live(id) > 0
  {
    return;
  }
  let recent = state.vcs_stores.git(id).map_or(0, |(content, store)| {
    store.repository.let_go_recent(content)
  });
  if recent > 0 {
    state.count(super::git_encode::GIVEN_BACK_IDLE, recent);
  }
  super::settle(state);
}

/// Whether `generation` is still the active background [`derive_behind`] task for `id`.
fn is_live_behind(state: &ShardState, id: RepositoryId, generation: u64) -> bool {
  state
    .vcs_stores
    .derivings
    .behind
    .get(&id)
    .is_some_and(|run| run.generation == generation)
}

/// Derives repository `id`'s versions behind a push of it as the push ends (main 01a20182's order of 2026-11-25: a first
/// clone after git/git's push spent about a third of its wait for its first pack byte deriving the 1,027 tags' versions
/// the push left unknown): a task of the shard turning [`derive_for_read`], so the derivation is sliced as a fetch's is,
/// each turn yielding to whoever waits on the shard. A fetch that arrives meanwhile turns the same derivation (it is kept
/// under way between turns, one a repository): it picks up where the task stopped, never derives a version again, and
/// waits no longer than it would have alone. None begun where every version is known, or one already derives it;
/// counted [`BEHIND`].
/// It pays where the gap between a push and its first fetch covers the derivation: on git/git about 14 s of it (main
/// 01a20182's A/B of 2026-11-25: 1,027 versions in 14.2-14.8 s); a fetch a few seconds after still derives most of it
/// itself (about 90 % there), handed the derivation at no cost against deriving alone.
pub(crate) fn derive_behind(state: &mut ShardState, id: RepositoryId) {
  let due = state
    .vcs_stores
    .git(id)
    .is_some_and(|(_, store)| store.repository.derivations_due());
  if !due || state.vcs_stores.derivings.behind.contains_key(&id) {
    return;
  }
  let generation = state.vcs_stores.derivings.next_behind;
  state.vcs_stores.derivings.next_behind = generation.wrapping_add(1);
  state.vcs_stores.derivings.behind.insert(
    id,
    BehindRun {
      generation,
      waker: None,
    },
  );
  state.count(BEHIND, 1);
  let behind = async move {
    let mut brought = super::read_through::BroughtBack::default();
    derive_bringing_back(id, &mut brought, Driver::Behind(generation)).await;
    brought.let_go();
    let _ = crate::state::with_state_counted(|state| {
      if is_live_behind(state, id, generation) {
        state.vcs_stores.derivings.behind.remove(&id);
      }
      release_behind_recent(state, id);
      super::release_excess_extents(state);
    });
  };
  match slates_rt::futures::spawn(behind) {
    Ok(task) => {
      let _ = slates_rt::futures::detach(task);
    }
    // No task to spare: the first fetch derives, as before.
    Err(_) => {
      state.vcs_stores.derivings.behind.remove(&id);
    }
  }
}

/// Turns repository `id`'s derivation until every version's sets are known, yielding between turns (the module doc):
/// what a fetch's request runs before it holds its generation. Returns at once where the shard's state is not lent.
/// The windows it brought back are let go again once it ends, whichever way (`read_through::BroughtBack`). While it
/// runs the repository is marked read-driven, so a derivation behind a push stops and leaves it the derivation kept
/// under way ([`derive_behind`]): two tasks turning one derivation each yield to the other at every unit (`paced` stops
/// where someone else waits), a sliver a turn (main 01a20182's git leg of 2026-11-25: 721,260 turns, 22.69 s, for what
/// one reader alone derives in 338 turns, 12.15 s).
pub(crate) async fn derive_for_read(id: RepositoryId) {
  let _ = crate::state::with_state_counted(|state| {
    let readers = state.vcs_stores.derivings.readers.entry(id).or_default();
    *readers = readers.saturating_add(1);
    wake_behind(state, id);
  });
  let mut brought = super::read_through::BroughtBack::default();
  derive_bringing_back(id, &mut brought, Driver::Reader).await;
  brought.let_go();
  let _ = crate::state::with_state_counted(super::release_excess_extents);
  let _ = crate::state::with_state_counted(|state| {
    let due = state
      .vcs_stores
      .git(id)
      .is_some_and(|(_, store)| store.repository.derivations_due());
    if due {
      state.count(READ_LEFT_DUE, 1);
    }
  });
  let _ = crate::state::with_state_counted(|state| {
    let readers = &mut state.vcs_stores.derivings.readers;
    let left = readers.get(&id).map_or(0, |count| count.saturating_sub(1));
    if left == 0 {
      readers.remove(&id);
    } else {
      readers.insert(id, left);
    }
  });
}

/// Who turns a derivation: a reader (a fetch's request, [`derive_for_read`]) or the task behind a push
/// ([`derive_behind`]), identified by its [`BehindRun::generation`], which stops wherever a reader
/// drives or the run is abandoned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Driver {
  /// A reader, which turns to the end.
  Reader,
  /// The task behind a push (with its generation), which leaves the derivation to a reader or
  /// exits if abandoned.
  Behind(u64),
}

/// Whether `derive_behind` (`generation`) should release its resident windows and park behind live
/// fetch forks (`git_forks`) or any active shard foreground turn (`foreground_gate`).
fn should_park_for_live_fetches(id: RepositoryId, generation: u64) -> bool {
  crate::state::with_state_counted(|state| {
    let handed = state
      .vcs_stores
      .derivings
      .readers
      .get(&id)
      .is_some_and(|readers| *readers > 0);
    is_live_behind(state, id, generation)
      && !handed
      && state.vcs_stores.git_ref(id).is_some()
      && (state.vcs_stores.git_forks.contains_key(&id) || super::foreground_active())
  })
  .unwrap_or(false)
}

/// Clears `behind`'s parked waker for `id` when `generation` still owns the entry.
fn clear_behind_waker(state: &mut ShardState, id: RepositoryId, generation: u64) {
  if let Some(run) = state.vcs_stores.derivings.behind.get_mut(&id)
    && run.generation == generation
  {
    run.waker = None;
  }
}

/// Evaluates whether `derive_behind` (`generation`) may resume or must stay parked behind live
/// fetch forks or shard foreground turns, registering both waker paths as needed.
fn poll_behind_defer(
  state: &mut ShardState,
  (id, generation): (RepositoryId, u64),
  counted: &mut bool,
  fg_waiter: &mut super::foreground_gate::WaiterRegistration,
  waker: &std::task::Waker,
) -> bool {
  let handed = state
    .vcs_stores
    .derivings
    .readers
    .get(&id)
    .is_some_and(|readers| *readers > 0);
  if !is_live_behind(state, id, generation) || handed || state.vcs_stores.git_ref(id).is_none() {
    clear_behind_waker(state, id, generation);
    fg_waiter.clear();
    return true;
  }
  let fg_active = super::foreground_active();
  if !state.vcs_stores.git_forks.contains_key(&id) && !fg_active {
    clear_behind_waker(state, id, generation);
    fg_waiter.clear();
    return true;
  }
  if !*counted {
    state.count(BEHIND_DEFERRED, 1);
    *counted = true;
  }
  if let Some(run) = state.vcs_stores.derivings.behind.get_mut(&id) {
    run.waker = Some(waker.clone());
  }
  if fg_active {
    fg_waiter.register(waker);
  } else {
    fg_waiter.clear();
  }
  false
}

/// Releases `derive_behind`'s pinned `reading` window, `brought` windows, and idle `reading.recent`
/// delta-base cache before parking event-driven behind live fetch forks (`git_forks`) or active
/// shard foreground turns (`foreground_gate`) so a parked background task holds zero unnecessary
/// RSS during live clones or pushes.
async fn park_behind_for_fetches(
  id: RepositoryId,
  generation: u64,
  reading: &mut super::read_through::Reading,
  brought: &mut super::read_through::BroughtBack,
) {
  if !should_park_for_live_fetches(id, generation) {
    return;
  }
  // Drop the active `ReadPin` before letting go tracked windows so `let_go_read` can reclaim them.
  reading.read();
  brought.let_go_all();
  let _ = crate::state::with_state_counted(|state| {
    release_behind_recent(state, id);
    super::release_excess_extents(state);
  });
  wait_for_live_fetches(id, generation).await;
}

/// Parks a background [`derive_behind`] task event-driven while any live fetch holds a generation
/// fork (`git_forks`) on `id` OR any interactive VCS foreground turn is active on this shard,
/// waking via [`wake_behind`] (fork drop, foreground [`derive_for_read`], or [`abandon`]) or via
/// `foreground_gate` when the last foreground turn drops.
async fn wait_for_live_fetches(id: RepositoryId, generation: u64) {
  let mut counted = false;
  let mut fg_waiter = super::foreground_gate::WaiterRegistration::default();
  std::future::poll_fn(|cx| {
    let ready = crate::state::with_state_counted(|state| {
      poll_behind_defer(
        state,
        (id, generation),
        &mut counted,
        &mut fg_waiter,
        cx.waker(),
      )
    })
    .unwrap_or(true);
    if ready {
      fg_waiter.clear();
      std::task::Poll::Ready(())
    } else {
      std::task::Poll::Pending
    }
  })
  .await;
}

/// Advances one derivation turn for `driver`, stopping a [`Driver::Behind`] task cleanly when
/// abandoned or handed off to a foreground reader (`BEHIND_HANDED`).
fn next_turn(state: &mut ShardState, id: RepositoryId, driver: Driver) -> Option<Turned> {
  if let Driver::Behind(generation) = driver {
    if !is_live_behind(state, id, generation) {
      return None;
    }
    if state
      .vcs_stores
      .derivings
      .readers
      .get(&id)
      .is_some_and(|readers| *readers > 0)
    {
      state.count(BEHIND_HANDED, 1);
      return None;
    }
  }
  Some(turn_as(state, id, driver))
}

/// [`derive_for_read`]'s and [`derive_behind`]'s turns, each window brought back kept in `brought`; the task behind a push
/// stopping before a turn where a reader drives the repository, counted [`BEHIND_HANDED`], and releasing resident windows
/// before parking event-driven while a live fetch holds a generation fork on the repository.
async fn derive_bringing_back(
  id: RepositoryId,
  brought: &mut super::read_through::BroughtBack,
  driver: Driver,
) {
  // The window the last bring-back put back, pinned until the next turn has read it (`read_through::Reading`).
  let mut reading = super::read_through::Reading::default();
  loop {
    if let Driver::Behind(generation) = driver {
      park_behind_for_fetches(id, generation, &mut reading, brought).await;
    }
    let step = crate::state::with_state_counted(|state| next_turn(state, id, driver)).flatten();
    reading.read();
    match step {
      Some(Turned::More) => slates_rt::futures::yield_now().await,
      // A window brought back, turned again, held for that turn's read and let go again once this derivation ends;
      // one that brought nothing back (back already, or refused) would only meet the same miss again, so the
      // derivation stops there as a refused one does.
      Some(Turned::Waiting(waited)) => {
        match brought.keep(super::read_through::bring_back_window(waited).await) {
          Ok(held) if held.holds() => reading.hold(held),
          _ => return,
        }
      }
      Some(Turned::Idle) | None => return,
    }
  }
}
