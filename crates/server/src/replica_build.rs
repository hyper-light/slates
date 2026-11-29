//! A holder's replica of a green that owes its push, made when a later version needs it (A-813's limit; main 01a20182's
//! ruling of 2026-11-23 20:00, after w-chaos's `v3_takeover` frame).
//!
//! **Why.** A created ref's green owes its push (P2, A-812), and so does a holder's replica of it (A-813). A version after
//! the owed one is an increment the holder judges on its replica before it accepts the version's record (§4.16 "Apply
//! on holders"); a replica that owes cannot judge one, so the record was refused for good
//! (`merge_service::REPLICA_OWES`) and the version never placed at `f > 0`: a branch's second push was never held at
//! `f + 1`, and a takeover lost it.
//!
//! **What.** When such a record finds the replica owing ([`wanted`]), the holder makes it through the same door the
//! owner makes its green (`crate::green_ready`): the owed push's `Building` advanced a turn at a time over the
//! repository's objects, then `Green::materialize`, which is the eager create's green by construction, so its head
//! identity is the owner's. A Mercurial line's objects are its trees, laid out before the build's first turn over the
//! repository's store here as its owner lays them out (`hg_push::owed_layout`) and lent each turn through the same
//! `vcs_store::with_owed_push_objects` git's are (A-929's replica half); a file text let go is asked of the node's
//! changeset store and brought back between turns. The objects are the repository's replica store on this node (`vcs_store::replica`), made
//! first from the names log's parts its acceptors hold. The record is refused meanwhile and shipped again by its owner,
//! and is judged once the replica is made. Lazily: a holder makes nothing for a branch that never moves again.
//!
//! **Bounds.** One build a green, driven by a task of the shard a turn at a time under half the shard's step quantum, as
//! a materialization is; the store it reads is charged and refused typed past the shard's room
//! (`vcs_store::replica::ReplicaRefused`), which ends the build counted ([`REFUSED`]); the record then waits as before.
//!
//! **Counted** (the non-vacuity counters of `v3_takeover` and the fleet's double pushes): builds begun ([`BEGUN`]),
//! their turns ([`SLICES`]), replicas made ([`MADE`]), and the records that waited on one ([`VERSIONS_WAITED`]).

use std::collections::BTreeMap;

use slates_db::catalog::{RepositoryId, RepositoryRecord};
use slates_db::register::ObjectId;

use crate::state::ShardState;

/// Counter: replica builds begun on a holder. Format: a counter name.
pub(crate) const BEGUN: &str = "merge.replica_build.begun";
/// Counter: turns of replica builds. Format: a counter name.
pub(crate) const SLICES: &str = "merge.replica_build.slices";
/// Counter: replicas made. Format: a counter name.
pub(crate) const MADE: &str = "merge.replica_build.made";
/// Counter: the longest a replica build took from its beginning to its replica made, nanoseconds (main 01a20182: this
/// number decides whether a build starts at placement rather than when a later version needs it). Format: a counter
/// name, a peak, not a sum.
pub(crate) const MADE_NS: &str = "merge.replica_build.made_ns";
/// Counter: merge records refused because their green's replica owed its push, each waiting on its build. Format: a
/// counter name.
pub(crate) const VERSIONS_WAITED: &str = "merge.replica_build.versions_waited";
/// Counter: replica builds that could not run (no repository held here, its store refused past the shard's room, or
/// the owed push's build refused). Format: a counter name.
pub(crate) const REFUSED: &str = "merge.replica_build.refused";
/// Counter: an ask of the node's changeset store a Mercurial line's replica build made, its texts a batch of the line's
/// let-go file revisions (`slates_hg::push::held::FilesAsk`; goal 93, main 01a20182's ruling of 2026-11-28 04:44, the
/// owner's owed build's sibling). Format: a counter name.
pub(crate) const TEXT_ASKS: &str = "merge.replica_build.text_asks";
/// Counter: a file revision's text a Mercurial line's replica build read back from the node's changeset store. Format:
/// a counter name.
pub(crate) const TEXTS_READ: &str = "merge.replica_build.texts_read";

/// The shard's replica builds under way, by green (one field of `ShardState`).
#[derive(Default)]
pub(crate) struct ReplicaBuilds {
  building: BTreeMap<ObjectId, Under>,
  /// The repositories a replica's build over their store was refused (A-921 part 4): at the next build wanted, a store
  /// made from fewer push records than this node now holds is made again ([`wanted`]). Bounded by the repositories this
  /// node holds a replica store of; one leaves at that next build.
  refused_over: std::collections::BTreeSet<RepositoryId>,
}

/// One replica build under way: its repository, and the owed push's build once the repository's store is whole.
struct Under {
  repository: RepositoryId,
  building: Option<slates_merge::push::Building>,
  /// The most of its repository's store's replay this build saw while it waited on it ([`note_replay`]): counted with its
  /// turns in the work done it reports.
  replayed: u64,
  /// The turns done, rising while it runs: what a waiting record's answer reports
  /// (`slates_cluster::content::ContentMessage::ReplicaBuilding`).
  slices_done: u64,
  /// When it began, on the shard's clock: its time is counted once it is made ([`MADE_NS`]).
  began_ns: u64,
  /// A Mercurial line's owed push's trees, laid out before the build's first turn over the repository's store here
  /// (`hg_push::owed_layout`, A-929) and lent each turn (`vcs_store::with_owed_push_objects`), as its owner's are.
  layout: Option<slates_hg::push::tree::Layout>,
}

/// The turns `green`'s replica build under way has done, if one is under way.
pub(crate) fn slices_done(state: &ShardState, green: ObjectId) -> Option<u64> {
  state
    .replica_builds
    .building
    .get(&green)
    .map(|under| under.slices_done.saturating_add(under.replayed))
}

/// Notes `green`'s build's repository's store's replay progress (`VcsStores::rebuild_steps`) while the build waits on it
/// (A-936's replay half, main 01a20182's ruling of 2026-11-27 20:11): kept at the highest it saw, so the work done the
/// build reports ([`slices_done`]) only rises, and a push's barrier sees a replay move where it makes no turn (a914 at
/// 69fbc8de0 run 2: two region reads, each a whole share on a home that had just died, 2 s at 0 turns).
fn note_replay(state: &mut ShardState, green: ObjectId, repository: RepositoryId) {
  let Some(steps) = state.vcs_stores.rebuild_steps(repository) else {
    return;
  };
  if let Some(under) = state.replica_builds.building.get_mut(&green) {
    under.replayed = replayed_seen(under.replayed, Some(steps));
  }
}

/// The most of a store's replay a build has seen ([`note_replay`]): `held` raised to `steps` where the replay reports
/// more, and `held` as it was once the replay has ended (`None`), so the work done a build reports never falls.
fn replayed_seen(held: u64, steps: Option<u64>) -> u64 {
  steps.map_or(held, |steps| held.max(steps))
}

/// What a turn of a build left.
enum Turned {
  /// More to do: another turn after a yield.
  More,
  /// A read met a let-go window: brought back before the next turn.
  Waiting(slates_git::store::packed::Waited),
  /// A Mercurial line's build met a file revision whose text was let go: it and the line's other let-go revisions a batch
  /// holds asked of the node's changeset store and brought back before the next turn, as its owner's build brings them
  /// back (A-929; `slates_hg::push::tree::Layout::waited_batch`).
  Asked(slates_hg::push::held::FilesAsk, RepositoryId),
  /// Made, or refused: the build is over.
  Done,
}

/// A merge record of `green` found its replica owing (`merge_service::REPLICA_OWES`): its build begun where none runs,
/// counted [`VERSIONS_WAITED`].
pub(crate) fn wanted(state: &mut ShardState, green: ObjectId) {
  state.count(VERSIONS_WAITED, 1);
  if let Some(under) = state.replica_builds.building.get(&green) {
    // Logged once a build has run a turn and still owes, never per record (main 01a20182's order of 2026-11-27 18:08):
    // a build begun and never turned shows here as the turns it has at the record that waits.
    if under.slices_done == 0 {
      slates_machine::log_line!(
        "slates-server: partition {}: a record of {green:?} waits on a replica build begun {} ns ago that has run no turn",
        state.partition,
        slates_rt::futures::now_ns().saturating_sub(under.began_ns)
      );
    }
    return;
  }
  let Some(record) = repository_of(state, green) else {
    state.count(REFUSED, 1);
    return;
  };
  let parts = crate::takeover::held_parts(state, record.id);
  let records = crate::vcs_store::replica::records_of(&parts);
  // A replica store a build over was refused, made before a part this node now holds, is made again from all of them
  // (A-921 part 4); only after a refusal, so an ordinary build replays no store.
  if state.replica_builds.refused_over.remove(&record.id) {
    crate::vcs_store::replica::drop_if_stale(state, record.id, &records);
  }
  if !matches!(
    state.vcs_stores.store(record.id),
    Some(crate::vcs_store::RepositoryStore::Git(_))
  ) && let Err(refused) = crate::vcs_store::replica::begin(state, &record, records)
  {
    // One refused unchanged is counted where it is refused (`replica::UNCHANGED_REFUSED`), not logged: it repeats at
    // every version waited for until its records or a window change, and its replay's refusal was logged once.
    if refused != crate::vcs_store::replica::ReplicaRefused::Unchanged {
      slates_machine::log_line!(
        "slates-server: partition {}: a replica's repository store was refused: {refused:?}",
        state.partition
      );
    }
    state.count(REFUSED, 1);
    return;
  }
  begin(state, green, record.id);
}

/// `green`'s replica build begun over repository `repository`'s store on this node (made by [`wanted`] first where it is
/// a replica store), driven by a task of the shard ([`drive`]); counted [`BEGUN`], or [`REFUSED`] with no task to run it.
pub(crate) fn begin(state: &mut ShardState, green: ObjectId, repository: RepositoryId) {
  state.replica_builds.building.insert(
    green,
    Under {
      repository,
      building: None,
      slices_done: 0,
      replayed: 0,
      began_ns: slates_rt::futures::now_ns(),
      layout: None,
    },
  );
  match slates_rt::futures::spawn(drive(green)).and_then(slates_rt::futures::detach) {
    Ok(()) => {
      state.count(BEGUN, 1);
      slates_machine::log_line!(
        "slates-server: partition {}: a replica build of {green:?} begun at {} ns",
        state.partition,
        slates_rt::futures::now_ns()
      );
    }
    Err(_) => {
      // No task to run it: the next record that finds the replica owing begins it again.
      state.replica_builds.building.remove(&green);
      state.count(REFUSED, 1);
    }
  }
}

/// The repository whose greens' family `green` is of, by the record its own register holds on this node: the register
/// of the same family whose value is a repository's record (A-636 part 2c-1).
fn repository_of(state: &ShardState, green: ObjectId) -> Option<RepositoryRecord> {
  let family = green.line_key();
  state
    .holder_records
    .iter()
    .filter(|(register, _)| register.line_key() == family && **register != green)
    .find_map(|(register, acceptor)| {
      acceptor
        .values(*register)
        .filter_map(crate::catalog::repository_of)
        .last()
    })
}

/// `green`'s build driven a turn at a time, a yield between, until it is made or refused; the windows it brought back
/// let go again once it ends (`read_through::BroughtBack`).
async fn drive(green: ObjectId) {
  let mut brought = crate::vcs_store::read_through::BroughtBack::default();
  if !laid_out(green).await {
    let _ = crate::state::with_state_counted(|state| {
      state.count(REFUSED, 1);
      state.replica_builds.building.remove(&green);
    });
    return;
  }
  // The window the last bring-back put back, pinned until the next turn has read it (`read_through::Reading`).
  let mut reading = crate::vcs_store::read_through::Reading::default();
  loop {
    let step = crate::state::with_state_counted(|state| turn(state, green));
    reading.read();
    match step {
      Some(Turned::More) => slates_rt::futures::yield_now().await,
      Some(Turned::Asked(mut ask, repository)) => {
        let answered = crate::vcs_store::hg_view::answer_store_wants(&mut ask, repository).await;
        let brought_back = crate::state::with_state_counted(|state| {
          let brought =
            crate::repository::hg_push::files_brought_back(state, repository, (ask, answered))?;
          state.count(TEXT_ASKS, 1);
          state.count(TEXTS_READ, brought);
          Some(())
        })
        .flatten();
        if brought_back.is_none() {
          let _ = crate::state::with_state_counted(|state| state.count(REFUSED, 1));
          break;
        }
      }
      Some(Turned::Waiting(waited)) => {
        match brought.keep(crate::vcs_store::upload::bring_back_window_within(waited).await) {
          Ok(held) => reading.hold(held),
          Err(_) => slates_rt::futures::yield_now().await,
        }
      }
      Some(Turned::Done) | None => break,
    }
  }
  let _ = crate::state::with_state_counted(|state| {
    if let Some(under) = state.replica_builds.building.remove(&green) {
      slates_machine::log_line!(
        "slates-server: partition {}: a replica build of {green:?} ended after {} turns at {} ns",
        state.partition,
        under.slices_done,
        slates_rt::futures::now_ns()
      );
    }
  });
  // Its pin first, or the let-go would pass over the window its last bring-back put back.
  reading.read();
  brought.let_go();
}

/// A Mercurial line's replica's owed push's trees laid out before its build's first turn (A-929's replica half; main's
/// order of 2026-11-26): the repository's store on this node waited for while its replay runs, then the push's base
/// and head laid out over it as its owner lays them out (`hg_push::owed_layout`), a let-go text awaited from the node's
/// changeset store, and kept for the build's turns. Whether the build may go on: true for any other tool's replica, which
/// lays nothing out; false where the layout was refused or the shard's state went away.
async fn laid_out(green: ObjectId) -> bool {
  /// What the build's start found.
  enum Found {
    /// Its repository's store still replaying here: wait a turn.
    Replaying,
    /// Nothing to lay out: another tool's replica, or one that owes nothing.
    Nothing,
    /// A Mercurial line's replica and the push it owes.
    Owed(RepositoryId, slates_merge::push::DeferredPush),
  }
  let key = crate::merge_service::replica_key(green);
  // The build's wait on its repository's store's replay, logged as it begins and ends (main 01a20182's order of
  // 2026-11-27 18:08: a build answered `ReplicaBuilding` at 0 turns through a push's barrier window).
  let mut replaying_since: Option<u64> = None;
  loop {
    let found = crate::state::with_state_counted(|state| {
      let repository = state.replica_builds.building.get(&green)?.repository;
      if state.vcs_stores.is_rebuilding(repository) {
        note_replay(state, green, repository);
        return Some(Found::Replaying);
      }
      if state.vcs_stores.mercurial_ref(repository).is_none() {
        return Some(Found::Nothing);
      }
      let owed = state
        .merge
        .replicas
        .lend(&key)
        .and_then(|replica| replica.deferred().cloned());
      Some(owed.map_or(Found::Nothing, |owed| Found::Owed(repository, owed)))
    })
    .flatten();
    if let Some(since) = replaying_since.filter(|_| !matches!(found, Some(Found::Replaying))) {
      log_replay_wait(green, Some(since));
      replaying_since = None;
    }
    match found {
      Some(Found::Replaying) => {
        if replaying_since.is_none() {
          log_replay_wait(green, None);
          replaying_since = Some(slates_rt::futures::now_ns());
        }
        slates_rt::futures::yield_now().await;
      }
      Some(Found::Nothing) => return true,
      Some(Found::Owed(repository, owed)) => {
        let Some(Ok(layout)) = crate::repository::hg_push::owed_layout(repository, &owed).await
        else {
          return false;
        };
        return crate::state::with_state_counted(|state| {
          let under = state.replica_builds.building.get_mut(&green)?;
          under.layout = Some(layout);
          Some(())
        })
        .flatten()
        .is_some();
      }
      None => return false,
    }
  }
}

/// Logs `green`'s replica build's wait on its repository's store's replay ([`laid_out`]): as it begins, with the
/// process's monotonic time, and as it ends, with how long it lasted from `since`, its start (`None` for the start).
fn log_replay_wait(green: ObjectId, since: Option<u64>) {
  let now = slates_rt::futures::now_ns();
  match since {
    None => slates_machine::log_line!(
      "slates-server: a replica build of {green:?} began waiting on its repository's store's replay at {now} ns"
    ),
    Some(since) => slates_machine::log_line!(
      "slates-server: a replica build of {green:?} ended its wait on its repository's store's replay at {now} ns, after \
       {} ns",
      now.saturating_sub(since)
    ),
  }
}

/// Runs one lent advance turn of `building` over `green`'s replica, keeping any let-go git pack
/// wait isolated from shared `Repository::waiting` via `Repository::reading_quietly`.
fn advance_turn(
  state: &mut ShardState,
  green: ObjectId,
  owed: (RepositoryId, Option<&mut slates_hg::push::tree::Layout>),
  building: &mut slates_merge::push::Building,
) -> (
  Option<Option<Result<slates_merge::push::Built, slates_merge::push::PushRefused>>>,
  Option<slates_git::store::packed::Waited>,
) {
  let repository = owed.0;
  crate::vcs_store::with_room(state, |state| {
    let run = move || {
      let replica = state
        .merge
        .replicas
        .lend(&crate::merge_service::replica_key(green))?;
      let mut turned = None;
      // A Mercurial line's trees laid out before the first turn ([`laid_out`]); git's objects need none.
      crate::vcs_store::with_owed_push_objects(state, (Some(repository), owed.1), &mut |objects| {
        turned = Some(building.advance(&replica, objects));
      });
      turned
    };
    match state.vcs_stores.git_ref(repository) {
      Some((_, store)) => store.repository.reading_quietly(run),
      None => (run(), None),
    }
  })
}

/// One turn of `green`'s build: the repository's store waited for while its replay runs; then the owed push's build
/// begun and advanced; then the replica made with what it built.
fn turn(state: &mut ShardState, green: ObjectId) -> Turned {
  let Some((repository, taken, mut layout)) =
    state.replica_builds.building.get_mut(&green).map(|under| {
      under.slices_done = under.slices_done.saturating_add(1);
      (under.repository, under.building.take(), under.layout.take())
    })
  else {
    return Turned::Done;
  };
  state.count(SLICES, 1);
  // Its repository's store is made first (`vcs_store::replica`): nothing of the owed push's build is begun until then.
  if state.vcs_stores.is_rebuilding(repository) {
    note_replay(state, green, repository);
    return Turned::More;
  }
  let Some(replica) = state
    .merge
    .replicas
    .lend(&crate::merge_service::replica_key(green))
  else {
    return Turned::Done;
  };
  if replica.is_materialized() {
    return Turned::Done;
  }
  let mut building = match taken {
    Some(building) => building,
    None => {
      let pace = slates_merge::pace::Pace::new(slates_rt::futures::now_ns);
      match replica.materializing(pace, state.store.admittable()) {
        Some(building) => building,
        None => return Turned::Done,
      }
    }
  };
  drop(replica);
  let quantum = state.config.step_quantum_ns() / 2;
  building
    .pace()
    .turn(slates_rt::futures::now_ns().saturating_add(quantum.max(1)));
  let (advanced, met) = advance_turn(state, green, (repository, layout.as_mut()), &mut building);
  let asked = match (&advanced, layout.as_mut()) {
    (Some(None), Some(layout)) => {
      let most = state.store.admittable();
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
  if let Some(under) = state.replica_builds.building.get_mut(&green) {
    under.layout = layout;
  }
  match advanced {
    // Not found: no replica, or no store to read.
    None => {
      state.count(REFUSED, 1);
      Turned::Done
    }
    Some(None) => {
      let waited = met.filter(|_| building.waiting().is_some());
      if let Some(under) = state.replica_builds.building.get_mut(&green) {
        under.building = Some(building);
      }
      match (waited, asked) {
        (Some(waited), _) => Turned::Waiting(waited),
        (None, Some(asked)) => asked,
        (None, None) => Turned::More,
      }
    }
    Some(Some(Ok(built))) => {
      let made = state
        .merge
        .replicas
        .lend_mut(&crate::merge_service::replica_key(green))
        .map(|mut replica| replica.materialize(&built.increment));
      match made {
        Some(Ok(_)) => {
          state.count(MADE, 1);
          let (began, turns) = state
            .replica_builds
            .building
            .get(&green)
            .map_or((0, 0), |under| (under.began_ns, under.slices_done));
          let took = slates_rt::futures::now_ns().saturating_sub(began);
          state.count_max(MADE_NS, took);
          // Logged, the build against a holder's configuration lag (main 01a20182's ruling of 2026-11-27 19:09).
          slates_machine::log_line!(
            "slates-server: partition {}: a replica of {green:?} was made in {turns} turns, {took} ns after its build began",
            state.partition
          );
        }
        other => {
          slates_machine::log_line!(
            "slates-server: partition {}: a holder's replica's owed push did not commit: {other:?}",
            state.partition
          );
          state.count(REFUSED, 1);
        }
      }
      Turned::Done
    }
    Some(Some(Err(refused))) => {
      slates_machine::log_line!(
        "slates-server: partition {}: a holder's replica's owed push was refused building: {refused:?}",
        state.partition
      );
      state.count(REFUSED, 1);
      state.replica_builds.refused_over.insert(repository);
      Turned::Done
    }
  }
}

#[cfg(test)]
mod tests {
  /// A-936's replay half (main 01a20182's ruling of 2026-11-27 20:19): the work done a build reports while it waits on
  /// its store's replay rises with the replay's steps, and never falls once the replay ends. Do: steps 0, 1, 3, a lower
  /// reading of 2, then the replay ended. Expect 0, 1, 3, 3, 3.
  #[test]
  fn a_waiting_builds_replay_seen_rises_with_its_steps_and_never_falls() {
    let mut held = 0;
    let mut seen = Vec::new();
    for steps in [Some(0), Some(1), Some(3), Some(2), None] {
      held = super::replayed_seen(held, steps);
      seen.push(held);
    }
    assert_eq!(seen, vec![0, 1, 3, 3, 3]);
  }

  /// Shape: synthetic stale wait length planted on shared `Repository::waiting` before
  /// `replica_build::turn`.
  const STALE_PACK_LEN: u64 = 96;
  /// Shape: synthetic stale wait offset planted on shared `Repository::waiting`.
  const STALE_WAIT_OFFSET: u64 = 12;
  /// Shape: generous upper bound on cooperative turns to finish a 1-file replica build.
  const MAX_BUILD_TURNS: usize = 4096;

  /// Marks every pack window of `repository` landed and lets it go (`away`), returning the saved
  /// pack bytes for restoration.
  fn evict_repo_packs(
    state: &mut crate::state::ShardState,
    repository: slates_db::catalog::RepositoryId,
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

  /// Restores `waited`'s away window from `saved` back into `state`'s content store.
  fn restore_pack_window(
    state: &mut crate::state::ShardState,
    saved: &[(slates_vcs::ContentId, Vec<u8>)],
    waited: slates_git::store::packed::Waited,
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

  /// Drives `super::turn` past any `Turned::More` steps until it hits `Turned::Waiting`.
  fn drive_replica_until_waiting(
    state: &mut crate::state::ShardState,
    replica_id: slates_db::register::ObjectId,
  ) -> slates_git::store::packed::Waited {
    for _ in 0..64 {
      match super::turn(state, replica_id) {
        super::Turned::Waiting(waited) => return waited,
        super::Turned::More => {}
        super::Turned::Done | super::Turned::Asked(_, _) => {
          panic!("expected Turned::Waiting on away pack");
        }
      }
    }
    panic!("replica_build::turn did not reach Turned::Waiting within 64 turns");
  }

  /// Drives `super::turn` on `replica_id` to `Turned::Done`, asserting no turn ever returns
  /// `stale`.
  fn finish_replica_build(
    state: &mut crate::state::ShardState,
    replica_id: slates_db::register::ObjectId,
    saved: &[(slates_vcs::ContentId, Vec<u8>)],
    stale: slates_git::store::packed::Waited,
  ) -> bool {
    for _ in 0..MAX_BUILD_TURNS {
      match super::turn(state, replica_id) {
        super::Turned::Done => return true,
        super::Turned::More => {}
        super::Turned::Waiting(other) => {
          assert_ne!(other, stale, "must not inherit stale wait after restore");
          restore_pack_window(state, saved, other);
        }
        super::Turned::Asked(_, _) => panic!("unexpected hg ask in git replica build"),
      }
    }
    false
  }

  /// A-943 (`rt-git-waiting`, §4.17.2): proves `replica_build::turn` reads git objects through
  /// `Repository::reading_quietly`, so a stale wait on shared `Repository::waiting` is never
  /// inherited or clobbered and a let-go pack hit during replica materialization returns
  /// `Turned::Waiting` without leaking onto shared `Repository::waiting`.
  #[test]
  fn t_rt_git_replica_build_turn_isolates_shared_repository_waiting() {
    use slates_git::store::packed::Waited;

    let (_store, daemon) = crate::test_store::audit_daemon_stored();
    crate::test_store::keep_landed(&daemon);
    let repository = crate::git_push::tests::git_repository_on(&daemon, "replica-build-wait");
    let (create_req, _commit) =
      crate::git_push::tests::create_of_file(b"replica-build isolation payload\n".to_vec());
    let received = crate::git_push::tests::pushed_on(&daemon, repository, &create_req);
    assert!(
      received
        .outcomes
        .iter()
        .all(|outcome| matches!(outcome, slates_git::receive::Outcome::Ok(_)))
    );

    crate::daemon::observe_first(&daemon, move |state| {
      let owner_green = state
        .db
        .partition()
        .repositories()
        .branch(repository, "main")
        .expect("main green");
      let deferred = state
        .greens
        .lend(&owner_green)
        .and_then(|green| green.deferred().cloned())
        .expect("deferred push on newly created green");
      let replica_id = slates_db::register::ObjectId([7_u8; 16]);
      let key = crate::merge_service::replica_key(replica_id);
      state.merge.replicas.insert(key, slates_merge::Green::new());
      assert!(state.merge.replicas.defer(&key, deferred).is_some());
      state.replica_builds.building.insert(
        replica_id,
        super::Under {
          repository,
          building: None,
          slices_done: 0,
          replayed: 0,
          began_ns: 0,
          layout: None,
        },
      );

      let saved = evict_repo_packs(state, repository);
      let stale = Waited {
        pack: slates_vcs::ContentId::of(b"stale-replica-build-wait"),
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

      let waited = drive_replica_until_waiting(state, replica_id);
      let after_wait = state
        .vcs_stores
        .git_ref(repository)
        .expect("git store")
        .1
        .repository
        .peek_waiting();
      assert_ne!(waited, stale, "must not inherit stale Repository::waiting");
      assert_eq!(after_wait, Some(stale));

      restore_pack_window(state, &saved, waited);
      let finished = finish_replica_build(state, replica_id, &saved, stale);
      let materialized = state
        .merge
        .replicas
        .lend(&key)
        .is_some_and(|replica| replica.is_materialized());
      let after_done = state
        .vcs_stores
        .git_ref(repository)
        .expect("git store")
        .1
        .repository
        .peek_waiting();
      assert_eq!(
        (finished, materialized, after_done),
        (true, true, Some(stale))
      );
    });
    daemon.stop();
  }
}
