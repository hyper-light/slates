//! The one door to a green's content (P2, main's ruling of 2026-11-21 05:12; w-git's request,
//! inbox/w-rewrite-ops-from-w-git-p2.md): a green may owe a push (`slates_merge::push::DeferredPush`, a created ref's
//! tree not yet built), and every request that reaches a green's content comes through [`green_ready`] first.
//!
//! **Why.** A git create composed its ref's whole tree at the push: git/git's history push makes 1,027 greens of a
//! 4,876-file tree each, which could not land. A created green now owes its push instead (`BranchChange::CreateDeferred`),
//! and its tree is built only when the green is first reached: derived data, built a unit a turn (A-647).
//!
//! **What.**
//! - [`green_ready`] answers [`Ready`](GreenReady::Ready) for a green that holds its content, and for one that owes a
//!   push starts (or joins) its materialization and answers [`Materializing`](GreenReady::Materializing).
//! - The materialization is a task of the shard: the owed push's `Building` advanced a turn at a time over the objects
//!   the green's tool gives ([`PushObjects`], lent from the tool's store by [`with_objects`]; git's over its store,
//!   Mercurial's over the line's trees laid out before its first turn, A-929), then
//!   `Green::materialize` commits the built work as the owed version. It is today's eager create, deferred: one builder
//!   over one input.
//! - A recorded request on an owing green, or on a work over one, parks (`verbs::run_recorded` through
//!   [`park_request`]); an owner's step of a submit parks too (`verbs::owner_judge`). Each runs again, in the order they
//!   came, once the green is materialized. A request no answer can wait on (no route, a bare dispatch) is answered
//!   `Overloaded`, unrecorded, so its retry finds the green made.
//! - `Greens::get` / `get_mut` lend no owing green (counted, `Greens::owing_reached`): nothing reads its content
//!   around this door, and a background caller (a checkpoint, a fold) does nothing to it.
//!
//! **Bounds.** The parked requests of the shard are bounded by its client seats, as a whole build's are; a request past
//! that is refused `Overloaded`. A materialization's turn runs under half the shard's step quantum.
//!
//! **Room** (A-857). A build runs within the room its repository has as it is built (`crate::vcs_share::room`), never one
//! recorded when its push began: a small push's learned demand recorded about 180 KB, past which git/git's v2.0.0 tree
//! listing went, and its branch and tag pushes were refused. A build past its room waits for room
//! (`crate::vcs_share::wait`, the one wait git and hg share), its parked requests held, and is begun again within the
//! room that came, counted [`MATERIALIZE_WAITED`]; refused `ContentUnavailable` only past the wait's patience, or at once
//! past all its repository could ever be lent.
//!
//! **Retention.** A build's work is secured against the green's retention room before it commits, as a submit's
//! admission secures one: past it the green keeps owing, counted [`MATERIALIZE_OVER_ROOM`], its requests answered
//! `BudgetExceeded`. Settled after.

use std::collections::BTreeMap;

use slates_db::catalog::{RepositoryId, VolumeId as DbVolumeId};
use slates_ipc::protocol::{Refusal, ReplyBody, RequestBody};
use slates_merge::push::{Building, PushObjects};

use crate::state::ShardState;
use crate::verbs::ParkedSubmit;

/// Counter: a green materialized (its owed push built and committed). Format: a counter name in the status report.
pub(crate) const MATERIALIZED: &str = "merge.green.materialized";
/// Counter: a materialization whose build or commit was refused, the green left owing. Format: a counter name.
pub(crate) const MATERIALIZE_REFUSED: &str = "merge.green.materialize_refused";
/// Counter: a materialization refused at the green's retention room before it committed (its history and change index
/// secured as a submit's admission secures them), the green left owing and its requests answered `BudgetExceeded`.
/// Format: a counter name.
pub(crate) const MATERIALIZE_OVER_ROOM: &str = "merge.green.materialize_over_room";
/// Counter: a materialization whose build ran past its room and waited for room (A-857), made again once room came or
/// refused past the wait's patience (`crate::vcs_share::wait`). Format: a counter name.
pub(crate) const MATERIALIZE_WAITED: &str = "merge.green.materialize_waited";
/// Counter: a window of a git repository's pack let go that a materialization's build read, brought back from the
/// node's store before the build took its unit again (goal 93 item 2b). Format: a counter name.
pub(crate) const MATERIALIZE_BROUGHT_BACK: &str = "merge.green.materialize_brought_back";
/// Counter: a materialization refused because a window its build read could not be brought back from the node's store
/// (`vcs_store::read_through::ReadThroughRefused`), its parked requests answered `ContentUnavailable`. Format: a
/// counter name.
pub(crate) const MATERIALIZE_UNREAD: &str = "merge.green.materialize_unread";
/// Counter: a file revision's text a Mercurial line's owed build waited for, read from the node's changeset store and
/// brought back into the content store before the build took its unit again (P2 for Mercurial, main's ruling (A) of
/// 2026-11-26). Format: a counter name.
pub(crate) const MATERIALIZE_TEXTS_ASKED: &str = "merge.green.materialize_texts_asked";
/// Counter: an ask of the node's changeset store a Mercurial line's owed build made, its texts a batch of the line's
/// let-go file revisions (`slates_hg::push::held::FilesAsk`; goal 93, main 01a20182's ruling of 2026-11-28 03:47):
/// fewer than [`MATERIALIZE_TEXTS_ASKED`] where batches hold more than a text. Format: a counter name.
pub(crate) const MATERIALIZE_TEXT_ASKS: &str = "merge.green.materialize_text_asks";
/// Counted most: the nanoseconds from a green's materialization's start, its first read's, to its commit, by the
/// runtime's clock: how long a new line's first read waited for its build (P2's rule), main's release probe's size of it.
/// Format: a counter name.
pub(crate) const MATERIALIZE_WAIT_NS_MOST: &str = "merge.green.materialize_wait_ns_most";
/// Counter: a request parked on a green's materialization. Format: a counter name.
pub(crate) const PARKED: &str = "merge.green.materialize_parked";
/// Counter: a request refused `Overloaded` at the parked bound, or with no route to park on. Format: a counter name.
pub(crate) const PARK_REFUSED: &str = "merge.green.materialize_park_refused";
/// Counter: a materialized green nobody wrote to, dropped back to owing its push ([`keep_within_bound`]). Format: a
/// counter name.
pub(crate) const DEMATERIALIZED: &str = "merge.green.dematerialized";

#[cfg(test)]
thread_local! {
  /// A test's rooms for a materialization's builds, given first, in order, in place of its repository's room (A-857), so
  /// a test makes a build's room short and then grow as other works ending would.
  pub(crate) static TEST_ROOMS: std::cell::RefCell<std::collections::VecDeque<u64>> =
    const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
}

#[cfg(test)]
thread_local! {
  /// A test's bound on the untouched greens kept materialized, in place of the derived one.
  pub(crate) static TEST_KEEP_BOUND: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
thread_local! {
  /// A test's objects for owed pushes, read in place of the tools' (`vcs_store::owed_push_objects`).
  pub(crate) static TEST_OBJECTS: std::cell::Cell<Option<TestObjects>> = const { std::cell::Cell::new(None) };
}

/// A test's objects for owed pushes: where they come from, for any repository.
#[cfg(test)]
pub(crate) type TestObjects = fn() -> Box<dyn PushObjects>;

/// Hands `read` the objects a green's owed push reads: the tool's store, for the repository the green is a member of
/// (`vcs_store::with_owed_push_objects`; git's lands with w-git's half of P2), or a test's. Handed over rather than
/// returned, so a view that borrows the shard's state and its own empty push outlives nothing (w-git's ask). Whether
/// there were any.
fn with_objects(
  state: &ShardState,
  owed: (
    Option<RepositoryId>,
    Option<&mut slates_hg::push::tree::Layout>,
  ),
  read: &mut dyn FnMut(&dyn PushObjects),
) -> bool {
  #[cfg(test)]
  if let Some(objects) = TEST_OBJECTS.with(std::cell::Cell::get) {
    read(&*objects());
    return true;
  }
  crate::vcs_store::with_owed_push_objects(state, owed, read)
}

/// The shard's materializations: the builds under way and the requests parked on each green.
#[derive(Default)]
pub(crate) struct Materializations {
  /// The build under way for each green that owes a push and has been reached.
  building: BTreeMap<DbVolumeId, Building>,
  /// The requests parked on each green, in the order they came.
  parked: BTreeMap<DbVolumeId, Vec<ParkedSubmit>>,
  /// The greens materialized here, least recently read first: those nobody wrote to since may be dropped back to owing
  /// ([`keep_within_bound`]).
  kept: std::collections::VecDeque<DbVolumeId>,
  /// The greens whose build ran past its room and waits for room (A-857): their materialization is under way, its
  /// task holding the wait, so a request reaching one parks on it rather than starting another.
  waiting: std::collections::BTreeSet<DbVolumeId>,
  /// A Mercurial line's owed push's trees, laid out once at its materialization's start (`hg_push::owed_layout`), each
  /// lent its build's turns (`vcs_store::with_owed_push_objects`); dropped when the materialization ends, whichever way.
  layouts: BTreeMap<DbVolumeId, slates_hg::push::tree::Layout>,
  /// When each materialization under way began, by the runtime's clock: its first read's wait, counted most at its commit
  /// ([`MATERIALIZE_WAIT_NS_MOST`]).
  began: BTreeMap<DbVolumeId, u64>,
  /// The greens a command made through the door and holds until it ends ([`Pinned`]), each with how many hold it: never
  /// dropped back to owing meanwhile ([`keep_within_bound`]), so a push that moves more lines than the bound keeps every
  /// one it built on until its landing judges them.
  pinned: BTreeMap<DbVolumeId, u32>,
}

/// The greens a command made through the door and holds while it runs ([`made_for`]): unpinned when it is dropped,
/// whichever way the command ends, and each then dropped back to owing by the bound as any other materialized green.
#[derive(Default)]
pub(crate) struct Pinned(Vec<DbVolumeId>);

impl Drop for Pinned {
  fn drop(&mut self) {
    let greens = core::mem::take(&mut self.0);
    let _ = crate::state::with_state(|state| {
      for green in greens {
        if let Some(holds) = state.materializations.pinned.get_mut(&green) {
          *holds = holds.saturating_sub(1);
          if *holds == 0 {
            state.materializations.pinned.remove(&green);
          }
        }
      }
    });
  }
}

/// Holds `green` pinned for `pinned`'s command, then waits until it holds its content (P2's door for a command that
/// reaches a green from a task: a Mercurial push moving a line that owes its push, main's ruling (A) of 2026-11-26): its
/// materialization started the first time and awaited a turn at a time. Whether it holds its content now: false where
/// the build it waited for ended without making it (refused, counted there), so the command is refused rather than
/// start the build again every turn; none when the shard's state went away.
pub(crate) async fn made_for(green: DbVolumeId, pinned: &mut Pinned) -> Option<bool> {
  crate::state::with_state(|state| {
    let holds = state.materializations.pinned.entry(green).or_default();
    *holds = holds.saturating_add(1);
  })?;
  pinned.0.push(green);
  let mut started = false;
  loop {
    let ready = crate::state::with_state(|state| {
      if !state.greens.is_owing(&green) {
        return Some(true);
      }
      if is_building(state, green) {
        return None;
      }
      if started {
        return Some(false);
      }
      green_ready(state, green);
      None
    })?;
    if let Some(ready) = ready {
      return Some(ready);
    }
    started = true;
    slates_rt::futures::yield_now().await;
  }
}

/// Whether a green's content can be read now ([`green_ready`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GreenReady {
  /// It holds its content (or is not a green here): go on.
  Ready,
  /// It owes a push, whose build is under way: wait for it.
  Materializing,
}

/// The door (module docs): [`GreenReady::Ready`] for a green that holds its content or is no green here; for one that
/// owes a push, its materialization started where none runs, and [`GreenReady::Materializing`].
pub(crate) fn green_ready(state: &mut ShardState, green: DbVolumeId) -> GreenReady {
  if !state.greens.is_owing(&green) {
    // Read now: the most recently read of the greens kept materialized.
    let kept = &mut state.materializations.kept;
    if let Some(at) = kept.iter().position(|held| *held == green) {
      kept.remove(at);
      kept.push_back(green);
    }
    return GreenReady::Ready;
  }
  if !is_building(state, green) {
    start(state, green);
  }
  GreenReady::Materializing
}

/// Whether `green`'s materialization is under way: started by [`green_ready`] and neither made nor refused yet.
pub(crate) fn is_building(state: &ShardState, green: DbVolumeId) -> bool {
  state.materializations.building.contains_key(&green)
    || state.materializations.waiting.contains(&green)
}

/// The repository whose member `green` is, if any.
fn repository_of(state: &ShardState, green: DbVolumeId) -> Option<RepositoryId> {
  state
    .db
    .partition()
    .repositories()
    .member(green)
    .map(|member| member.repository)
}

/// The room `green`'s build is made within now (A-857): its repository's room on this shard as it is built
/// (`crate::vcs_share::room`), never one recorded when its push began; all the shard could admit for a green no
/// repository holds.
fn build_room(state: &mut ShardState, green: DbVolumeId) -> u64 {
  #[cfg(test)]
  if let Some(room) = TEST_ROOMS.with(|rooms| rooms.borrow_mut().pop_front()) {
    return room;
  }
  match repository_of(state, green) {
    Some(repository) => crate::vcs_share::room(state, repository).bytes,
    None => state.store.admittable(),
  }
}

/// `green`'s build begun within `room`, kept under way: whether there was one to begin.
fn begin_build(state: &mut ShardState, green: DbVolumeId, room: u64) -> bool {
  let pace = slates_merge::pace::Pace::new(slates_rt::futures::now_ns);
  let Some(building) = state
    .greens
    .lend(&green)
    .and_then(|engine| engine.materializing(pace, room))
  else {
    return false;
  };
  state.materializations.building.insert(green, building);
  true
}

/// The green owing a push that `body` reaches, if any: its volume when that is such a green, or the green of the work it
/// names; for a branch made from another, the green it is made from, named by its repository and branch (a git ref's
/// or a Mercurial line's: each tool's create owes its push, A-823, A-929).
pub(crate) fn owing_green_of(state: &ShardState, body: &RequestBody) -> Option<DbVolumeId> {
  if let RequestBody::CreateBranch {
    repository, from, ..
  } = body
  {
    let repositories = state.db.partition().repositories();
    let green = repositories
      .repository_named(repository)
      .and_then(|record| repositories.branch(record.id, from))?;
    return state.greens.is_owing(&green).then_some(green);
  }
  let volume = crate::verbs::to_db_volume(body.volume()?);
  let green = state.works.get(&volume).map_or(volume, |work| work.green);
  state.greens.is_owing(&green).then_some(green)
}

/// Parks `parked` on `green`'s materialization, which [`green_ready`] has started; refused `Overloaded` at the bound.
pub(crate) fn park(
  state: &mut ShardState,
  green: DbVolumeId,
  parked: ParkedSubmit,
) -> Result<(), Refusal> {
  let shard = state.shard;
  let bound = state
    .config
    .clients_per_shard
    .saturating_mul(usize::try_from(state.config.region.slots).unwrap_or(1));
  if let Some(joined) = state
    .materializations
    .parked
    .get_mut(&green)
    .and_then(|parked_here| {
      parked_here
        .iter_mut()
        .find(|held| held.key() == parked.key())
    })
  {
    *joined = parked;
    return Ok(());
  }
  let held: usize = state.materializations.parked.values().map(Vec::len).sum();
  if held >= bound {
    state.count(PARK_REFUSED, 1);
    return Err(Refusal::Overloaded { shard });
  }
  state
    .materializations
    .parked
    .entry(green)
    .or_default()
    .push(parked);
  state.count(PARKED, 1);
  Ok(())
}

/// The running recorded request `body`, by `principal`, parked on `green`'s materialization (`verbs::run_recorded`): no
/// reply now, the request run again and answered on its route once the green is made. `Overloaded` with no recorded
/// request to park, or at the bound.
pub(crate) fn park_request(
  state: &mut ShardState,
  green: DbVolumeId,
  (client_id, principal, body): (u32, &slates_db::catalog::Principal, RequestBody),
) -> Option<ReplyBody> {
  let shard = state.shard;
  let Some((origin, id)) = state.current_request else {
    state.count(PARK_REFUSED, 1);
    return Some(crate::verbs::refused(Refusal::Overloaded { shard }));
  };
  let route = state.reply_route.take();
  let parked = crate::verbs::parked_request(
    (origin, id),
    route,
    (client_id, principal.clone(), body),
    state,
  );
  match park(state, green, parked) {
    Ok(()) => None,
    Err(refusal) => Some(crate::verbs::refused(refusal)),
  }
}

/// Runs every materialization under way to its end now, a turn at a time, as its task would: for a test that drives a
/// push or a read synchronously and holds the shard, so the task cannot run until it returns. The task, run later,
/// finds its build done.
#[cfg(test)]
pub(crate) fn make_building_now(state: &mut ShardState) {
  let greens: Vec<DbVolumeId> = state.materializations.building.keys().copied().collect();
  for green in greens {
    let mut wait = None;
    loop {
      let turned = turn(state, green);
      // A build past its room is made again at once where room has come; one that would wait is refused here, a
      // synchronous test holding the shard so that no room could come.
      let step = match turned {
        Turned::More => continue,
        // A test holding the shard cannot bring a window back from the node's store: the build is refused with it.
        Turned::Waiting(met) => {
          unread(
            state,
            green,
            &crate::vcs_store::read_through::ReadThroughRefused::Missing { at: met.offset },
          );
          break;
        }
        // Nor ask the node's changeset store for a Mercurial text.
        Turned::Asked(..) => {
          unread(
            state,
            green,
            &crate::vcs_store::read_through::ReadThroughRefused::Missing { at: 0 },
          );
          break;
        }
        Turned::Done => break,
        Turned::PastRoom { asked, room } => waited(state, green, &mut wait, (asked, room)),
      };
      match step {
        Step::Yield => {}
        Step::Wait(_) => {
          give_up(state, green);
          break;
        }
        Step::End | Step::BringBack(_) | Step::Ask(..) => break,
      }
    }
  }
}

/// `green` reached through the door and, if it owed its push, made now ([`make_building_now`]): for a test that reads
/// it synchronously.
#[cfg(test)]
pub(crate) fn made_now(state: &mut ShardState, green: DbVolumeId) {
  if green_ready(state, green) == GreenReady::Materializing {
    make_building_now(state);
  }
}

/// Starts `green`'s materialization: its owed push's build within its repository's room now ([`build_room`]), driven by a
/// task of the shard a turn at a time.
fn start(state: &mut ShardState, green: DbVolumeId) {
  let room = build_room(state, green);
  if !begin_build(state, green, room) {
    return;
  }
  state
    .materializations
    .began
    .insert(green, slates_rt::futures::now_ns());
  let started = slates_rt::futures::spawn(materialize(green))
    .and_then(slates_rt::futures::detach)
    .is_ok();
  if !started {
    state.materializations.building.remove(&green);
    refuse_parked(state, green, Refusal::ContentUnavailable);
  }
}

/// What a turn of a materialization's build came to.
enum Turned {
  /// More of it to build.
  More,
  /// Built and committed, or refused, its parked requests run again or answered.
  Done,
  /// Run past its room (A-857): what it asked and the room it had; it waits for room, its parked requests held.
  PastRoom { asked: u64, room: u64 },
  /// Stopped at a window of its repository's pack let go (goal 93 item 2b; `slates_merge::push::Unavailable::NotYet`
  /// from git's views): the window to bring back from the node's store before the build takes the unit again.
  Waiting(slates_git::store::packed::Waited),
  /// Stopped at a Mercurial file revision whose text was let go once landed (`NotYet` from the line's trees): the ask of
  /// the node's changeset store for it and the line's other let-go revisions a batch holds
  /// (`slates_hg::push::tree::Layout::waited_batch`), their texts brought back into the content store before the build
  /// takes the unit again, of its repository.
  Asked(slates_hg::push::held::FilesAsk, RepositoryId),
}

/// Refuses `green`'s build, a window it read not brought back (`refused`): logged and counted
/// [`MATERIALIZE_UNREAD`], its parked requests answered `ContentUnavailable`, the green still owing, so a retry starts
/// it again.
fn unread(
  state: &mut ShardState,
  green: DbVolumeId,
  refused: &crate::vcs_store::read_through::ReadThroughRefused,
) {
  state.materializations.building.remove(&green);
  state.count(MATERIALIZE_UNREAD, 1);
  slates_machine::log_line!(
    "slates-server: partition {}: a green's owed push was refused building: a window it read could not be brought \
     back: {refused:?}",
    state.partition
  );
  refuse_parked(state, green, Refusal::ContentUnavailable);
}

/// What the materialization's task does next.
enum Step {
  /// Turns again after the shard's next turn.
  Yield,
  /// Waits this many nanoseconds for room, then asks again.
  Wait(u64),
  /// Brings back the window of its repository's pack the build stopped at, then turns again.
  BringBack(slates_git::store::packed::Waited),
  /// Asks the node's changeset store for the Mercurial file revision the build stopped at, brings its text back, then
  /// turns again.
  Ask(slates_hg::push::held::FilesAsk, RepositoryId),
  /// Is done.
  End,
}

/// [`start`]'s task: a turn of the build at each of the shard's turns until it is done, then the commit; a build past its
/// room waits for room and is made again within it ([`waited`], A-857). The windows it brought back are let go again once
/// it ends, whichever way (`read_through::BroughtBack`).
async fn materialize(green: DbVolumeId) {
  let mut brought = crate::vcs_store::read_through::BroughtBack::default();
  if laid_out(green).await {
    materialize_bringing_back(green, &mut brought).await;
  }
  brought.let_go();
  // Ended, whichever way: what it laid out and when it began go with it; a refused one names nothing, and the next read
  // begins it again.
  let _ = crate::state::with_state(|state| {
    state.materializations.layouts.remove(&green);
    state.materializations.began.remove(&green);
  });
}

/// A Mercurial line's owed push's trees laid out before its build's first turn (P2 for Mercurial, main's ruling (A) of
/// 2026-11-26; `hg_push::owed_layout`): its base's and its head's, a turn each, a text let go once landed awaited from
/// the node's changeset store. Kept for the build's turns. Whether the build may go on: true for a green of any other
/// tool, which lays nothing out; false where the layout was refused, the build dropped and its parked requests answered
/// `ContentUnavailable`, the green still owing, so a retry starts it again.
async fn laid_out(green: DbVolumeId) -> bool {
  let owed = crate::state::with_state(|state| {
    let repository = crate::vcs_store::hg_made::mercurial_repository_of(state, green)?;
    let owed = state.greens.lend(&green)?.deferred()?.clone();
    Some((repository, owed))
  })
  .flatten();
  let Some((repository, owed)) = owed else {
    return true;
  };
  match crate::repository::hg_push::owed_layout(repository, &owed).await {
    Some(Ok(layout)) => crate::state::with_state(|state| {
      state.materializations.layouts.insert(green, layout);
    })
    .is_some(),
    Some(Err(words)) => {
      let _ = crate::state::with_state(|state| {
        state.materializations.building.remove(&green);
        slates_machine::log_line!(
          "slates-server: partition {}: a Mercurial line's owed push was refused laying out its trees: {}",
          state.partition,
          String::from_utf8_lossy(&words)
        );
        refuse_parked(state, green, Refusal::ContentUnavailable);
      });
      false
    }
    None => false,
  }
}

/// [`materialize`]'s turns, each window brought back kept in `brought`.
async fn materialize_bringing_back(
  green: DbVolumeId,
  brought: &mut crate::vcs_store::read_through::BroughtBack,
) {
  let mut past: Option<(u64, u64)> = None;
  let mut held = None;
  // The window the last bring-back put back, pinned until the next turn has read it (`read_through::Reading`).
  let mut reading = crate::vcs_store::read_through::Reading::default();
  loop {
    let step = crate::state::with_state(|state| {
      if let Some(refused) = past {
        return waited(state, green, &mut held, refused);
      }
      match turn(state, green) {
        Turned::More => Step::Yield,
        Turned::Waiting(waited) => Step::BringBack(waited),
        Turned::Asked(ask, repository) => Step::Ask(ask, repository),
        Turned::Done => Step::End,
        Turned::PastRoom { asked, room } => {
          past = Some((asked, room));
          waited(state, green, &mut held, (asked, room))
        }
      }
    });
    reading.read();
    match step {
      Some(Step::Yield) => {
        if held.is_none() {
          past = None;
        }
        slates_rt::futures::yield_now().await;
      }
      Some(Step::Wait(ns)) => {
        // A sleep the runtime refuses ends the wait early: the next turn asks again.
        let _ = slates_rt::futures::sleep(ns).await;
      }
      // The window the build stopped at brought back (bounded by its patience, `read_through::PATIENCE_NS`), then the
      // unit taken again; refused, the build is: a window that cannot come back is never read again in a loop.
      Some(Step::BringBack(waited)) => {
        match brought.keep(crate::vcs_store::read_through::bring_back_window(waited).await) {
          Ok(held) => {
            reading.hold(held);
            let _ = crate::state::with_state(|state| state.count(MATERIALIZE_BROUGHT_BACK, 1));
          }
          Err(refused) => {
            let _ = crate::state::with_state(|state| unread(state, green, &refused));
            return;
          }
        }
      }
      // The file revision the line's build stopped at asked of the node's changeset store and its text brought back into
      // the content store, then the unit taken again; refused, the build is, as a window that cannot come back is.
      Some(Step::Ask(mut ask, repository)) => {
        let answered = crate::vcs_store::hg_view::answer_store_wants(&mut ask, repository).await;
        let brought =
          crate::state::with_state(|state| texts_brought(state, repository, ask, answered))
            .flatten();
        if brought.is_none() {
          let _ = crate::state::with_state(|state| {
            unread(
              state,
              green,
              &crate::vcs_store::read_through::ReadThroughRefused::Missing { at: 0 },
            );
          });
          return;
        }
      }
      Some(Step::End) | None => return,
    }
  }
}

/// `ask`'s texts, `answered` by the node's changeset store, brought back into repository `repository`'s content store
/// (`hg_push::files_brought_back`), each counted [`MATERIALIZE_TEXTS_ASKED`] and the ask [`MATERIALIZE_TEXT_ASKS`];
/// none where the store answered no text, or one would not come back.
fn texts_brought(
  state: &mut ShardState,
  repository: RepositoryId,
  ask: slates_hg::push::held::FilesAsk,
  answered: bool,
) -> Option<()> {
  let brought = crate::repository::hg_push::files_brought_back(state, repository, (ask, answered))?;
  state.count(MATERIALIZE_TEXT_ASKS, 1);
  state.count(MATERIALIZE_TEXTS_ASKED, brought);
  Some(())
}

/// A turn of `green`'s build's wait for room, past its room (`asked` of `room`; A-857, `crate::vcs_share::wait`): its
/// build begun again within the room that came, or waiting on, or given up past the wait's patience (or past all its
/// repository could ever be lent), its parked requests answered `ContentUnavailable` as before. Counted
/// [`MATERIALIZE_WAITED`] as it begins to wait.
fn waited(
  state: &mut ShardState,
  green: DbVolumeId,
  held: &mut Option<crate::vcs_share::wait::RoomWait>,
  (asked, room): (u64, u64),
) -> Step {
  let now = slates_rt::futures::now_ns();
  let Some(repository) = repository_of(state, green) else {
    give_up(state, green);
    return Step::End;
  };
  if held.is_none() {
    state.count(MATERIALIZE_WAITED, 1);
    state.materializations.waiting.insert(green);
  }
  let wait = held.get_or_insert_with(|| crate::vcs_share::wait::RoomWait::new(room, now));
  match wait.turn(
    state,
    repository,
    (Some(asked), now, crate::daemon::HEARTBEAT_NS),
  ) {
    crate::vcs_share::wait::Waited::Again(room) => {
      *held = None;
      state.materializations.waiting.remove(&green);
      if begin_build(state, green, room) {
        Step::Yield
      } else {
        give_up(state, green);
        Step::End
      }
    }
    crate::vcs_share::wait::Waited::Wait(ns) => Step::Wait(ns),
    crate::vcs_share::wait::Waited::GiveUp | crate::vcs_share::wait::Waited::PastCeiling => {
      *held = None;
      give_up(state, green);
      Step::End
    }
  }
}

/// Gives up `green`'s materialization past its room: logged, its parked requests answered `ContentUnavailable`, the
/// green still owing, so a retry starts it again.
fn give_up(state: &mut ShardState, green: DbVolumeId) {
  state.materializations.waiting.remove(&green);
  slates_machine::log_line!(
    "slates-server: partition {}: a green's owed push was refused building: past its room after waiting for room",
    state.partition
  );
  refuse_parked(state, green, Refusal::ContentUnavailable);
}

/// Runs one lent advance turn of `building` over `green`'s repository, keeping any let-go git pack
/// wait isolated from shared `Repository::waiting` via `Repository::reading_quietly`.
fn advance_turn(
  state: &mut ShardState,
  green: DbVolumeId,
  owed: (
    Option<RepositoryId>,
    Option<&mut slates_hg::push::tree::Layout>,
  ),
  building: &mut Building,
) -> (
  Option<Result<slates_merge::push::Built, Failed>>,
  Option<slates_git::store::packed::Waited>,
) {
  let repository = owed.0;
  crate::vcs_store::with_room(state, |state| {
    let run = move || match state.greens.lend(&green) {
      Some(engine) => {
        let mut turned = None;
        let found = with_objects(state, owed, &mut |objects| {
          turned = Some(building.advance(&engine, objects));
        });
        match turned {
          Some(advanced) if found => advanced.map(|built| built.map_err(Failed::of)),
          _ => Some(Err(Failed::Other(
            "no objects for the green's repository".to_owned(),
          ))),
        }
      }
      None => Some(Err(Failed::Other("the green is not here".to_owned()))),
    };
    match repository.and_then(|id| state.vcs_stores.git_ref(id)) {
      Some((_, store)) => store.repository.reading_quietly(run),
      None => (run(), None),
    }
  })
}

/// One turn of `green`'s build, under half the shard's step quantum: what it came to ([`Turned`]).
fn turn(state: &mut ShardState, green: DbVolumeId) -> Turned {
  let Some(mut building) = state.materializations.building.remove(&green) else {
    return Turned::Done;
  };
  let repository = repository_of(state, green);
  // A Mercurial line's trees, laid out once (`laid_out`), lent this turn and kept for the next.
  let mut layout = state.materializations.layouts.remove(&green);
  let quantum = state.config.step_quantum_ns() / 2;
  building
    .pace()
    .turn(slates_rt::futures::now_ns().saturating_add(quantum.max(1)));
  // The build's turn over the green and its tool's objects; why it cannot run, where it cannot. Read with the stores
  // lent room and the shard's chunk store, as a push's build reads them: a tool's objects lie in windows that chunk
  // store keeps, and a settled content store admits no parse.
  let (advanced, met) = advance_turn(state, green, (repository, layout.as_mut()), &mut building);
  // The line's trees kept for the build's next turn, whatever this one came to: a build begun again past its room reads
  // them too, and the materialization's end drops them.
  let asked = match (&advanced, layout.as_mut(), repository) {
    (None, Some(layout), Some(repository)) => {
      let most = crate::vcs_share::room(state, repository).bytes;
      let batch = crate::vcs_store::hg_view::text_bytes_a_step(state);
      state
        .vcs_stores
        .mercurial_ref(repository)
        .and_then(|(content, store)| {
          layout.waited_batch(&building, (&store.index, content), (batch, most))
        })
        .map(|(ask, batched)| {
          crate::repository::hg_push::batch_noted(state, batched);
          Turned::Asked(ask, repository)
        })
    }
    _ => None,
  };
  if let Some(layout) = layout {
    state.materializations.layouts.insert(green, layout);
  }
  match advanced {
    None => {
      // A unit that met a window let go: captured quietly for this build alone without touching
      // shared `Repository::waiting`; a Mercurial line's, its file revision asked of the node store.
      let waited = met.filter(|_| building.waiting().is_some());
      state.materializations.building.insert(green, building);
      match (waited, asked) {
        (Some(waited), _) => Turned::Waiting(waited),
        (None, Some(asked)) => asked,
        (None, None) => Turned::More,
      }
    }
    Some(Ok(built)) => {
      // Secured before it commits, as a submit's admission secures a work's history and change index
      // (`verbs::judge_submission`): a materialization past the green's room is refused, typed, never committed over it.
      let reserved = state.greens.lend(&green).map_or(0, |engine| {
        engine
          .history_reservation(&built.increment)
          .saturating_add(engine.changes_reservation(&built.increment))
      });
      let secured = u64::try_from(reserved).unwrap_or(u64::MAX);
      if let Err(available) = crate::verbs::secure_retention(state, green, secured) {
        state.count(MATERIALIZE_OVER_ROOM, 1);
        refuse_parked(state, green, Refusal::BudgetExceeded { available });
        return Turned::Done;
      }
      let made = state
        .greens
        .lend_mut(&green)
        .map(|mut engine| engine.materialize(&built.increment));
      if let Some(Ok(_)) = made {
        state.count(MATERIALIZED, 1);
        if let Some(began) = state.materializations.began.remove(&green) {
          let waited = slates_rt::futures::now_ns().saturating_sub(began);
          state.count_max(MATERIALIZE_WAIT_NS_MOST, waited);
        }
        let _ = crate::merge_service::settle_green_retention(state, green);
        // Its tool's derived data follows its first read (P2): a git green's map of paths, in the whole build's slices.
        crate::vcs_store::paths::derive_once_made(state, green);
        let parked = state
          .materializations
          .parked
          .remove(&green)
          .unwrap_or_default();
        crate::verbs::resume_all(state, parked);
        state.materializations.kept.push_back(green);
        keep_within_bound(state);
      } else {
        slates_machine::log_line!(
          "slates-server: partition {}: a green's owed push did not commit: {made:?}",
          state.partition
        );
        refuse_parked(state, green, Refusal::ContentUnavailable);
      }
      Turned::Done
    }
    // A-857: a build past its room waits for room, its parked requests held, never refused while room may come.
    Some(Err(Failed::PastRoom { asked, room })) => Turned::PastRoom { asked, room },
    Some(Err(Failed::Other(refused))) => {
      slates_machine::log_line!(
        "slates-server: partition {}: a green's owed push was refused building: {refused}",
        state.partition
      );
      refuse_parked(state, green, Refusal::ContentUnavailable);
      Turned::Done
    }
  }
}

/// Why a turn of a build failed: past its room (A-857: it waits for room), or any other refusal, named for the log.
enum Failed {
  /// The work would keep `asked` bytes past the `room` it was given.
  PastRoom { asked: u64, room: u64 },
  /// Any other refusal, as the log names it.
  Other(String),
}

impl Failed {
  /// `refused`, as a build's turn failed.
  fn of(refused: slates_merge::push::PushRefused) -> Failed {
    match refused {
      slates_merge::push::PushRefused::PastRoom { asked, room } => Failed::PastRoom { asked, room },
      other => Failed::Other(format!("{other:?}")),
    }
  }
}

/// Answers every request parked on `green` `refusal`, unrecorded, its materialization refused: the green still owes,
/// and a retry starts it again.
fn refuse_parked(state: &mut ShardState, green: DbVolumeId, refusal: Refusal) {
  state.count(MATERIALIZE_REFUSED, 1);
  let parked = state
    .materializations
    .parked
    .remove(&green)
    .unwrap_or_default();
  for submit in parked {
    crate::verbs::answer_refused(state, submit, refusal.clone());
  }
}

/// Drops the least recently read greens kept materialized back to owing their push while more are kept than the bound
/// (main's memory-sizing rule for P2: derived content is never kept unbounded). The bound is one green a client seat the
/// shard serves (its `clients_per_shard` across its region's slots), the same derivation that bounds its parked requests:
/// a client reads one green at a time. A green written to since it was made (a version past the owed one, a checkpoint,
/// a work over it) or that cannot be branched again from its origin is kept, and leaves the queue.
fn keep_within_bound(state: &mut ShardState) {
  let derived = state
    .config
    .clients_per_shard
    .saturating_mul(usize::try_from(state.config.region.slots).unwrap_or(1));
  #[cfg(test)]
  let derived = TEST_KEEP_BOUND
    .with(std::cell::Cell::get)
    .unwrap_or(derived);
  // A pinned green stays materialized and in the queue: its command still builds on it ([`Pinned`]).
  let mut held = Vec::new();
  while state.materializations.kept.len() > derived {
    let Some(green) = state.materializations.kept.pop_front() else {
      break;
    };
    if state.materializations.pinned.contains_key(&green) {
      held.push(green);
      continue;
    }
    if dematerialize(state, green) {
      state.count(DEMATERIALIZED, 1);
    }
  }
  state.materializations.kept.extend(held);
}

/// `green` dropped back to owing the push its chain records, its content let go: where nobody wrote to it since it was
/// made (its chain is that push's record alone, with no checkpoint, no work over it, nothing parked or building on it)
/// and its origin can be branched again (`from` held, materialized, and reconstructing `version`). Whether it was.
fn dematerialize(state: &mut ShardState, green: DbVolumeId) -> bool {
  let partition = state.db.partition();
  let chain = partition.green_chain(green);
  let push = match chain {
    [record] => slates_merge::push::DeferredPush::decode(record),
    _ => None,
  };
  let Some(push) = push else {
    return false;
  };
  let Some(slates_db::catalog::MemberOrigin::Branch { from, version }) = partition
    .repositories()
    .member(green)
    .map(|member| member.origin)
  else {
    return false;
  };
  let untouched = partition.green_checkpoint(green).is_none()
    && !state.works.values().any(|work| work.green == green)
    && !state.materializations.building.contains_key(&green)
    && !state.materializations.parked.contains_key(&green)
    && state
      .greens
      .get(&green)
      .is_some_and(|engine| engine.head() == push.version());
  let branchable = state.greens.get(&from).is_some_and(|engine| {
    engine.folded_below().max(engine.mappable_from()) <= version && version <= engine.head()
  });
  if !untouched || !branchable {
    return false;
  }
  if let Some((repository, Ok(mut release))) = state.greens.retire(&green) {
    state.greens.release_whole(repository, &mut release);
  } else {
    return false;
  }
  state.greens.branch(&from, version, green).is_ok() && state.greens.defer(&green, push).is_some()
}

#[cfg(test)]
mod tests {
  use slates_git::store::packed::Waited;

  use super::*;

  /// Shape: synthetic stale wait planted on shared `Repository::waiting` before `green_ready::turn`.
  const STALE_PACK_LEN: u64 = 96;
  /// Shape: synthetic byte offset for the stale wait planted on shared `Repository::waiting`.
  const STALE_WAIT_OFFSET: u64 = 12;
  /// Shape: generous upper bound on cooperative turns to finish a 1-file materialization build.
  const MAX_BUILD_TURNS: usize = 4096;

  /// Marks every window of `pack` landed and lets it go (`away`), returning the stored pack id.
  fn evict_repo_packs(
    state: &mut ShardState,
    repository: RepositoryId,
  ) -> Vec<(slates_vcs::ContentId, Vec<u8>)> {
    let packs: Vec<(slates_vcs::ContentId, u64)> = state
      .vcs_stores
      .git_ref(repository)
      .map(|(_, store)| store.repository.packs().collect())
      .unwrap_or_default();
    crate::vcs_store::within_budget(state, 0, |stores| {
      let (content, store) = stores.git(repository).expect("git store");
      let window_len = content.window();
      let mut saved = Vec::new();
      for (pack_id, len) in packs {
        let bytes = content.object_bytes(&pack_id, len).expect("pack bytes");
        for window in bytes.chunks(window_len).map(slates_vcs::ContentId::of) {
          assert!(content.mark_landed(&window));
          content.let_go_landed(&window, None).unwrap();
        }
        saved.push((pack_id, bytes));
      }
      store.repository.let_go_recent(content);
      saved
    })
  }

  /// Restores `waited`'s window from `saved` back into `state`'s content store.
  fn restore_pack_window(
    state: &mut ShardState,
    saved: &[(slates_vcs::ContentId, Vec<u8>)],
    waited: Waited,
  ) {
    let (_, bytes) = saved
      .iter()
      .find(|(id, _)| *id == waited.pack)
      .expect("saved pack");
    crate::vcs_store::within_budget(state, 0, |stores| {
      let content = stores.content_mut().expect("content store");
      let (window, start, len) = content
        .away_window(&waited.pack, waited.len, waited.offset)
        .expect("away window");
      let from = usize::try_from(start).unwrap();
      let to = from + usize::try_from(len).unwrap();
      content.bring_back(&window, &bytes[from..to]).unwrap();
    });
  }

  /// Drives `turn(state, green)` past any `Turned::More` steps until it hits `Turned::Waiting`,
  /// returning the waited window.
  fn drive_green_until_waiting(state: &mut ShardState, green: DbVolumeId) -> Waited {
    for _ in 0..64 {
      match turn(state, green) {
        Turned::Waiting(waited) => return waited,
        Turned::More => {}
        Turned::Done | Turned::PastRoom { .. } | Turned::Asked(_, _) => {
          panic!("expected Turned::Waiting on away pack");
        }
      }
    }
    panic!("green_ready::turn did not reach Turned::Waiting within 64 turns");
  }

  /// Drives `turn(state, green)` until `Turned::Done`, asserting no turn inherits `stale`.
  fn finish_green_build(
    state: &mut ShardState,
    green: DbVolumeId,
    saved: &[(slates_vcs::ContentId, Vec<u8>)],
    stale: Waited,
  ) -> bool {
    for _ in 0..MAX_BUILD_TURNS {
      match turn(state, green) {
        Turned::Done => return true,
        Turned::More => {}
        Turned::Waiting(other) => {
          assert_ne!(other, stale, "must not inherit stale wait after restore");
          restore_pack_window(state, saved, other);
        }
        Turned::PastRoom { .. } | Turned::Asked(_, _) => {
          panic!("unexpected outcome while finishing green_ready::turn");
        }
      }
    }
    false
  }

  /// A-943 (`rt-git-waiting`, §4.17.2): proves `green_ready::turn` reads git objects through
  /// `Repository::reading_quietly`, so a stale wait on shared `Repository::waiting` is never
  /// inherited or clobbered and a let-go pack hit during materialization returns `Turned::Waiting`
  /// without leaking onto shared `Repository::waiting`.
  #[test]
  fn t_rt_git_green_ready_turn_isolates_shared_repository_waiting() {
    let (_store, daemon) = crate::test_store::audit_daemon_stored();
    crate::test_store::keep_landed(&daemon);
    let repository = crate::git_push::tests::git_repository_on(&daemon, "green-ready-wait");
    let (create_req, _commit) =
      crate::git_push::tests::create_of_file(b"green-ready isolation payload\n".to_vec());
    let received = crate::git_push::tests::pushed_on(&daemon, repository, &create_req);
    assert!(
      received
        .outcomes
        .iter()
        .all(|outcome| matches!(outcome, slates_git::receive::Outcome::Ok(_)))
    );

    crate::daemon::observe_first(&daemon, move |state| {
      let green = state
        .db
        .partition()
        .repositories()
        .branch(repository, "main")
        .expect("main green");
      assert!(
        state.greens.is_owing(&green),
        "non-vacuity: newly created green owes its push"
      );
      let saved = evict_repo_packs(state, repository);
      let stale = Waited {
        pack: slates_vcs::ContentId::of(b"stale-green-ready-wait"),
        len: STALE_PACK_LEN,
        offset: STALE_WAIT_OFFSET,
      };
      state
        .vcs_stores
        .git_ref(repository)
        .expect("git store")
        .1
        .repository
        .wait_for(stale);
      let room = build_room(state, green);
      assert!(begin_build(state, green, room));

      let waited = drive_green_until_waiting(state, green);
      let after_wait = state
        .vcs_stores
        .git_ref(repository)
        .expect("git store")
        .1
        .repository
        .peek_waiting();
      assert_ne!(waited, stale, "must not inherit stale Repository::waiting");
      assert_eq!(
        after_wait,
        Some(stale),
        "reading_quietly leaves shared Repository::waiting untouched"
      );

      restore_pack_window(state, &saved, waited);
      let finished = finish_green_build(state, green, &saved, stale);
      let after_done = state
        .vcs_stores
        .git_ref(repository)
        .expect("git store")
        .1
        .repository
        .peek_waiting();
      assert_eq!(
        (finished, state.greens.is_owing(&green), after_done),
        (true, false, Some(stale))
      );
    });
    daemon.stop();
  }
}
