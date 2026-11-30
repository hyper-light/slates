//! A-718 continued's tests: a fetch's bounded wait for its repository's encoding, and the task that finishes it.

use super::{AHEAD_STOPPED, BEHIND, Turned, UNITS_PAST_BUDGET, encode_within, turn};

/// A-718 continued (a fetch never waits past its window), A-856 (made ahead only while a fetch is answered, within the
/// repository's learned grant). Do: push the fixtures' `create` and `update` into a git repository, leaving its versions
/// unencoded; answer a fetch of it (its guard held live, a step lent so its curve and grant are learned); run a fetch's
/// encoding with a wait of nothing; then let the shard run until the encoding is idle; then let the fetch end. Expect:
/// the wait ends with the encoding not idle and one fetch counted behind; the task it started encodes every version
/// (none unencoded), then lets the repository go from the set it keeps.
#[test]
fn t_a718_a_fetch_that_stops_waiting_leaves_a_task_that_finishes_the_encoding() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let id = crate::git_push::tests::git_repository_on(&daemon, "behind");
  crate::git_push::tests::pushed_from_the_fixtures_on(&daemon, id, &["create", "update"]);
  let id = crate::daemon::observe_first(&daemon, move |state| {
    answered_live(state, id);
    let unencoded = state
      .vcs_stores
      .git_ref(id)
      .and_then(|(_, store)| store.repository.first_unencoded());
    assert!(unencoded.is_some(), "the pushes left versions unencoded");
    let waited = slates_rt::futures::spawn(async move {
      assert!(
        !encode_within(id, 0).await,
        "a wait of nothing ends before the encoding"
      );
    })
    .unwrap();
    let _ = slates_rt::futures::detach(waited);
    id
  });
  let mut done = None;
  // Derived: 600 looks 20 ms apart, the wait the encoding is given to end.
  let deadline =
    std::time::Instant::now() + std::time::Duration::from_millis(20).saturating_mul(600);
  while let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) {
    let seen = crate::daemon::observe_first(&daemon, move |state| {
      let unencoded = state
        .vcs_stores
        .git_ref(id)
        .and_then(|(_, store)| store.repository.first_unencoded());
      (
        state.refusals.get(BEHIND).copied().unwrap_or(0),
        unencoded,
        state.vcs_stores.encodings.behind.contains(&id),
      )
    });
    if seen.0 > 0 && seen.1.is_none() && !seen.2 {
      done = Some(seen);
      break;
    }
    std::thread::park_timeout(std::time::Duration::from_millis(20).min(left));
  }
  daemon.stop();
  assert_eq!(done, Some((1, None, false)));
}

/// Shape: how long a test's fetch is answered (held live), past every wait the tests here give the shard.
const ANSWERED_NS: u64 = 60_000_000_000;

/// A fetch of repository `id` answered now, as an edge's would be: a clone of `main` answered whole first (its reads
/// teach its usage row's curve, so its grant is learned from them), and its guard counted live by a task of this shard
/// for [`ANSWERED_NS`].
fn answered_live(state: &mut crate::state::ShardState, id: slates_db::catalog::RepositoryId) {
  let fetching = crate::vcs_share::Live::fetch(id);
  let (_, refused) = crate::vcs_store::upload::tests::answered(
    state,
    (id, &crate::git_push::tests::owner()),
    slates_git::upload::Asked::Request(&crate::vcs_store::upload::tests::fetch(
      &[],
      &["refs/heads/main"],
    )),
  );
  assert_eq!(refused, None, "the clone answered");
  let answering = slates_rt::futures::spawn(async move {
    let _fetching = fetching;
    let _ = slates_rt::futures::sleep(ANSWERED_NS).await;
  })
  .expect("a task");
  let _ = slates_rt::futures::detach(answering);
}

/// A-856 (main's ruling of 2026-11-22 00:30: "nothing grows while no client is connected"; clients measured git/git's
/// clone at 917 MiB as it ended and 1,695 MiB 90 s later with no client, the task behind it still encoding). Do: push the
/// fixtures' `create` and `update`, leaving its versions unencoded; with no fetch of it answered, run a fetch's encoding
/// with a wait of nothing, as a client that went away leaves it; then let the shard run. Expect: the task behind it stops
/// at its first turn, counted `ahead_stopped`, and lets the repository go from the set it keeps; versions are left
/// unencoded and no encoding is held under way, so nothing grows until a fetch asks again. Red before: the task encoded
/// every version with no fetch there.
#[test]
fn t_a856_with_no_fetch_answered_nothing_is_encoded_ahead() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let id = crate::git_push::tests::git_repository_on(&daemon, "nobody");
  crate::git_push::tests::pushed_from_the_fixtures_on(&daemon, id, &["create", "update"]);
  let id = crate::daemon::observe_first(&daemon, move |_| {
    let waited = slates_rt::futures::spawn(async move {
      let _ = encode_within(id, 0).await;
    })
    .unwrap();
    let _ = slates_rt::futures::detach(waited);
    id
  });
  let mut seen = None;
  // Derived: 600 looks 20 ms apart, the wait the task is given to stop.
  let deadline =
    std::time::Instant::now() + std::time::Duration::from_millis(20).saturating_mul(600);
  while let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) {
    let now = crate::daemon::observe_first(&daemon, move |state| {
      let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
      (
        count(BEHIND),
        count(AHEAD_STOPPED),
        super::ahead_under_way(state, id),
        state.vcs_stores.encodings.active.contains_key(&id),
        state
          .vcs_stores
          .git_ref(id)
          .and_then(|(_, store)| store.repository.first_unencoded())
          .is_some(),
      )
    });
    if now.0 > 0 && !now.2 {
      seen = Some(now);
      break;
    }
    std::thread::park_timeout(std::time::Duration::from_millis(20).min(left));
  }
  daemon.stop();
  assert_eq!(seen, Some((1, 1, false, false, true)));
}

/// A-718 (§4.3's step budget; found by use by w-interop: a 56 MB push of git/git cut at v2.0.0 left the shard spinning
/// "3534 ms of CPU without a step" in the encoding's task, at its poll 162167, and the daemon restarting into the same
/// encoding). Do: on a daemon's shard, in a task as an edge's would run it, push the pack `SLATES_ENCODE_PACK` names
/// (git/git's v2.0.0, 55.9 MB: `echo v2.0.0 | git pack-objects --revs --stdout`) as `main` at `SLATES_ENCODE_HEAD`, a
/// step a poll; then turn the repository's encoding a turn a poll until it is idle, as the task that finishes it does.
/// Expect: the daemon lives (the watchdog finds no poll spinning: before this, one unit, an object's whole delta
/// trials and level samples, spun the shard 3,508 ms and 3,541 ms in two runs, and a unit read 32,768 rows in 315 ms);
/// and no unit of the encoding reads, searches, deflates or puts more than one content window, nor reads more than one
/// row (units held by their work, not by debug wall time, as A-751's are; the time past the quantum is printed, the
/// by-use signal in release).
#[test]
#[ignore = "needs SLATES_ENCODE_PACK and SLATES_ENCODE_HEAD: a 56 MB pack and its head"]
fn a718_no_unit_of_a_56_mb_packs_encoding_outgrows_the_step_quantum() {
  let (Some(path), Some(head)) = (
    std::env::var_os("SLATES_ENCODE_PACK"),
    std::env::var("SLATES_ENCODE_HEAD").ok(),
  ) else {
    panic!("set SLATES_ENCODE_PACK and SLATES_ENCODE_HEAD");
  };
  let pack = std::fs::read(path).expect("the pack");
  let command = format!("{} {head} refs/heads/main\0report-status\n", "0".repeat(40));
  let mut request = Vec::new();
  request.extend_from_slice(format!("{:04x}", command.len() + 4).as_bytes());
  request.extend_from_slice(command.as_bytes());
  request.extend_from_slice(b"0000");
  request.extend_from_slice(&pack);
  drop(pack);
  // The shard's task sends the outcome once; this test thread waits for it.
  let (told, done) = std::sync::mpsc::channel();
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let id = crate::git_push::tests::git_repository_on(&daemon, "large");
  crate::daemon::observe_first(&daemon, move |_| {
    let task = async move {
      let _ = told.send(drive(id, request).await);
    };
    let _ = slates_rt::futures::detach(slates_rt::futures::spawn(task).unwrap());
  });
  // Derived: a debug build's push and encoding of 56 MB, an hour at most.
  let seen = done
    .recv_timeout(std::time::Duration::from_secs(3_600))
    .ok();
  daemon.stop();
  let (ok, past, turns, longest, quantum, counters) =
    seen.expect("the push and its encoding ended");
  eprintln!(
    "pushed ok {ok}; quantum {quantum} ns, {turns} turns, longest turn {longest} ns, units past {past}, {counters:?}"
  );
  assert!(ok, "the push was taken");
  let (counters, window) = counters.expect("the encoding's counters");
  assert!(counters.objects > 0, "objects encoded: {counters:?}");
  assert!(
    counters.most_bytes_a_unit <= window,
    "a unit's bytes past a window of {window}: {counters:?}"
  );
  assert!(counters.most_rows_a_unit <= 1, "rows a unit: {counters:?}");
}

/// What [`drive`] found: whether the push was taken, the units past the quantum, the encoding's turns, its longest turn,
/// the quantum, and the encoding's counters before its last turn.
type Driven = (
  bool,
  u64,
  u64,
  u64,
  u64,
  Option<(slates_git::store::EncodingCounters, u64)>,
);

/// `push` answered a step a poll, its carries awaited between: whether every ref it updated was accepted.
async fn answered(push: &mut crate::git_push::ReceivePack) -> bool {
  use crate::git_push::Answering;
  let mut answer = Vec::new();
  loop {
    let step =
      crate::state::with_state_counted(|state| match push.answer_step(state, &mut answer) {
        Ok(Answering::Answered(received)) => Some(
          received
            .outcomes
            .iter()
            .all(|outcome| matches!(outcome, slates_git::receive::Outcome::Ok(_))),
        ),
        Ok(_) => None,
        Err(_) => Some(false),
      });
    match step {
      Some(Some(ok)) => return ok,
      Some(None) => {
        slates_rt::futures::yield_now().await;
        if crate::git_push::tests::carry_awaited(push).await.is_err() {
          return false;
        }
      }
      None => return false,
    }
  }
}

/// Pushes `request` to repository `id` a step a poll, then turns its encoding a turn a poll until it is idle.
async fn drive(id: slates_db::catalog::RepositoryId, request: Vec<u8>) -> Driven {
  use crate::git_push::{ReceivePack, Unpresented};
  let started = crate::state::with_state_counted(|state| {
    let mut advertised = Vec::new();
    ReceivePack::start(
      state,
      (&crate::git_push::tests::owner(), id),
      true,
      &mut advertised,
      Unpresented,
    )
    .ok()
  });
  let Some(Some(mut push)) = started else {
    return (false, 0, 0, 0, 0, None);
  };
  for piece in request.chunks(1 << 16) {
    let _ = crate::state::with_state_counted(|state| push.input(state, piece).is_ok());
    slates_rt::futures::yield_now().await;
  }
  drop(request);
  let _ = crate::state::with_state_counted(|state| push.end(state).is_ok());
  let ok = answered(&mut push).await;
  let quantum =
    crate::state::with_state_counted(|state| state.config.step_quantum_ns()).unwrap_or(0);
  let (mut turns, mut longest, mut counters) = (0u64, 0u64, None);
  let mut stage = None;
  loop {
    let began = slates_rt::futures::now_ns();
    let turned = crate::state::with_state_counted(|state| {
      let turned = turn(state, id);
      let counted = state
        .vcs_stores
        .encodings
        .active
        .get(&id)
        .map(|active| (active.encoding.counters(), active.encoding.stage_index()));
      (turned, counted)
    });
    let staged = turned
      .as_ref()
      .and_then(|(_, counted)| counted.map(|(_, stage)| stage));
    if staged != stage || turns % 50_000 == 0 {
      eprintln!(
        "turn {turns}: stage {staged:?}, {:?}",
        turned.as_ref().and_then(|(_, counted)| *counted)
      );
      stage = staged;
    }
    let turned = turned.map(|(turned, counted)| (turned, counted.map(|(counters, _)| counters)));
    let took = slates_rt::futures::now_ns().saturating_sub(began);
    turns += 1;
    if took > longest.saturating_mul(2).max(quantum.saturating_mul(100)) {
      eprintln!("turn {turns} took {took} ns, counters {counters:?}");
    }
    longest = longest.max(took);
    if !await_drive_turn(turned, &mut counters).await {
      break;
    }
  }
  let past = crate::state::with_state_counted(|state| {
    state.refusals.get(UNITS_PAST_BUDGET).copied().unwrap_or(0)
  })
  .unwrap_or(0);
  let window = crate::state::with_state_counted(|state| {
    state.vcs_stores.content.as_ref().map_or(0, |content| {
      u64::try_from(content.window()).unwrap_or(u64::MAX)
    })
  })
  .unwrap_or(0);
  (
    ok,
    past,
    turns,
    longest,
    quantum,
    counters.map(|counters| (counters, window)),
  )
}

/// Advances [`drive`] past one encoding turn, bringing back any let-go pack window and returning
/// whether encoding should continue.
async fn await_drive_turn(
  turned: Option<(Turned, Option<slates_git::store::EncodingCounters>)>,
  counters: &mut Option<slates_git::store::EncodingCounters>,
) -> bool {
  match turned {
    Some((Turned::More | Turned::Claimed, counted)) => {
      *counters = counted.or(*counters);
      slates_rt::futures::yield_now().await;
      true
    }
    Some((Turned::Waiting(waited), counted)) => {
      *counters = counted.or(*counters);
      super::super::upload::bring_back_within(waited)
        .await
        .is_ok()
    }
    Some((Turned::Idle, _)) | None => false,
  }
}

/// Shape: [`t_a856_a_grant_is_learned_from_reads_and_given_back_when_idle`]'s larger repository's one file: a few of the
/// store's windows (256 KiB here), more than the fixtures' clone reads, and small enough that a debug build pushes and
/// encodes it within one poll.
const LARGER_FILE: usize = 1 << 20;

/// [`LARGER_FILE`] bytes no deflate shrinks (a xorshift stream, Marsaglia 2003), so its fragments are as large as it.
fn incompressible() -> Vec<u8> {
  let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
  (0..LARGER_FILE)
    .map(|_| {
      state ^= state << 13;
      state ^= state >> 7;
      state ^= state << 17;
      state.to_le_bytes()[0]
    })
    .collect()
}

/// What repository `id`'s fetch of `main` is answered with `arguments` besides, whole: asserted not refused.
fn fetched_main(
  state: &mut crate::state::ShardState,
  id: slates_db::catalog::RepositoryId,
  arguments: &[&str],
) {
  let mut asked = vec!["want-ref refs/heads/main".to_owned()];
  asked.extend(arguments.iter().map(|argument| (*argument).to_owned()));
  asked.extend(["no-progress".to_owned(), "done".to_owned()]);
  let (_, refused) = crate::vcs_store::upload::tests::answered(
    state,
    (id, &crate::git_push::tests::owner()),
    slates_git::upload::Asked::Request(&crate::vcs_store::upload::tests::request("fetch", &asked)),
  );
  assert_eq!(refused, None);
}

/// A-856 (main's check of 2026-11-22 02:29: a grant learned, not a floor, a cap or a region's size passed through; and
/// what is held given back when idle). Do: clone the fixtures' small repository whole, and a repository of one
/// incompressible [`LARGER_FILE`]-byte file whole, reading each one's grant (`vcs_share::budget`: the shard's room
/// divided by the repositories' curves, each curve the content its fetches read); then
/// begin the larger's version's encoding, turning it until its parts hold bytes, as a fetch that went away leaves it;
/// then let the repository go idle. Expect: the larger's grant past the smaller's, each the bytes its clone's reads
/// touched (an object's last window counting its own length); the encoding's parts charged to the content store while
/// held; and, idle, the encoding dropped, the store's charge back at its figure before the encoding began, counted
/// `given_back_idle`.
#[test]
fn t_a856_a_grant_is_learned_from_reads_and_given_back_when_idle() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  crate::test_store::keep_landed(&daemon);
  let small = crate::git_push::tests::git_repository_on(&daemon, "small");
  let larger = crate::git_push::tests::git_repository_on(&daemon, "larger");
  crate::git_push::tests::pushed_from_the_fixtures_on(&daemon, small, &["create", "update"]);
  let (create, _) = crate::git_push::tests::create_of_file(incompressible());
  let received = crate::git_push::tests::pushed_on(&daemon, larger, &create);
  assert!(
    received
      .outcomes
      .iter()
      .all(|outcome| matches!(outcome, slates_git::receive::Outcome::Ok(_)))
  );
  let seen = crate::daemon::observe_first(&daemon, move |state| {
    fetched_main(state, small, &[]);
    fetched_main(state, larger, &[]);
    let grants = (
      crate::vcs_share::budget(state, small).unwrap(),
      crate::vcs_share::budget(state, larger).unwrap(),
    );
    while crate::vcs_store::git_derive::turn(state, larger)
      == crate::vcs_store::git_derive::Turned::More
    {}
    // Put `larger` into its idle baseline before starting the encoding so any recent-read chunk allocated by the
    // synchronous `fetched_main` / `git_derive` calls above is already released.
    super::give_back_idle(state, larger);
    let given_before = state
      .refusals
      .get(super::GIVEN_BACK_IDLE)
      .copied()
      .unwrap_or(0);
    let idle_charged = state
      .vcs_stores
      .content()
      .map_or(0, |content| content.charged());
    super::super::lend(&mut state.store, &mut state.vcs_stores, 0);
    let exchange = super::exchange(state);
    let (held, charged) = {
      // Read through a lend: the pack's windows lie in the shard's chunk store.
      let lent = super::super::Lent::new(&mut state.store, &mut state.vcs_stores);
      let (content, store) = lent.stores.git(larger).expect("the store");
      let (green, version) = store
        .repository
        .first_unencoded()
        .expect("a version unencoded");
      let mut encoding =
        slates_git::store::Encoding::fragments(&store.repository, content, green, version).unwrap();
      let mut clock = super::ShardClock;
      while encoding.held_bytes() == 0 {
        let turned = encoding.advance(
          &mut store.repository,
          content,
          slates_git::store::Turn {
            clock: &mut clock,
            exchange,
            quantum_ns: 0,
          },
        );
        assert_eq!(turned, Ok(slates_git::store::Progress::More));
      }
      let held = encoding.held_bytes();
      let charged = content.charged();
      lent.stores.encodings.active.insert(
        larger,
        super::ActiveEncoding::new(encoding, (green, version)),
      );
      (held, charged)
    };
    super::super::settle(state);
    super::give_back_idle(state, larger);
    let after = state
      .vcs_stores
      .content()
      .map_or(0, |content| content.charged());
    let given = state
      .refusals
      .get(super::GIVEN_BACK_IDLE)
      .copied()
      .unwrap_or(0)
      .saturating_sub(given_before);
    let under_way = state.vcs_stores.encodings.active.contains_key(&larger);
    (
      grants,
      (idle_charged, held, charged, after, given, under_way),
    )
  });
  daemon.stop();
  let ((small, larger), (idle_charged, held, charged, after, given, under_way)) = seen;
  assert!(larger > small, "learned from reads: {small} then {larger}");
  assert!(
    charged >= idle_charged + held,
    "held parts charged: {charged} past {idle_charged}, {held} held"
  );
  // What it gave back is the parts it held and the objects its reads kept (A-860), so at least the parts.
  assert_eq!(
    (after, under_way),
    (idle_charged, false),
    "given back when idle"
  );
  assert!(given >= held, "given back {given}, the parts {held}");
}

/// A-860 (main's 04:24 note: `git.recent_bytes`, a repository's objects read lately, held at its budget, 53.9 MB, after a
/// git/git v2.0.0 clone had ended, 0.2 MB before it; A-856's rule: given back when idle). Do: push the fixtures'
/// `create` and `update` (their objects read where they lie in their packs); read what the repository's reads keep;
/// encode its versions as a fetch's wait does (its reads keep the objects they read); then hold its generation as a
/// fetch does and let the fetch end from a task of the shard, as an edge's request ends. Expect: the encoding's reads
/// kept more than before; once the fetch ended, what they keep back at or below its figure before, counted
/// `given_back_idle`. Red before: held at what the encoding left.
#[test]
fn t_a860_a_repository_gone_idle_lets_go_of_the_objects_its_reads_keep() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let id = crate::git_push::tests::git_repository_on(&daemon, "idle-reads");
  crate::git_push::tests::pushed_from_the_fixtures_on(&daemon, id, &["create", "update"]);
  let (id, before, during) = crate::daemon::observe_first(&daemon, move |state| {
    let recent = |state: &crate::state::ShardState| {
      state
        .vcs_stores
        .git_ref(id)
        .map_or(0, |(_, store)| store.repository.recent_bytes())
    };
    let before = recent(state);
    loop {
      match turn(state, id) {
        Turned::More => {}
        Turned::Idle => break,
        Turned::Waiting(waited) => panic!("unexpected let-go wait before idle: {waited:?}"),
        Turned::Claimed => panic!("unexpected bring-back claim before idle"),
      }
    }
    let during = recent(state);
    let held = crate::vcs_store::upload::hold_in(state, id, &crate::git_push::tests::owner())
      .expect("a fetch's hold");
    let ended = slates_rt::futures::spawn(async move { drop(held) }).expect("a task");
    let _ = slates_rt::futures::detach(ended);
    (id, before, during)
  });
  let after = crate::daemon::observe_first(&daemon, move |state| {
    (
      state
        .vcs_stores
        .git_ref(id)
        .map_or(0, |(_, store)| store.repository.recent_bytes()),
      state
        .refusals
        .get(super::GIVEN_BACK_IDLE)
        .copied()
        .unwrap_or(0),
    )
  });
  daemon.stop();
  assert!(
    during > before,
    "the encoding's reads kept nothing: {before} then {during}"
  );
  assert!(
    after.0 <= before && after.1 > 0,
    "after the fetch: {after:?}, before {before}"
  );
}

/// Shape: synthetic green key used by the in-memory `git_encode` let-go regression tests.
const WAIT_TEST_GREEN: u64 = 1;
/// Shape: small pure-RAM content store budget for in-memory `git_encode` unit tests.
const WAIT_TEST_BUDGET: u64 = 1 << 20;
/// Shape: small window size for pure-RAM `git_encode` unit tests.
const WAIT_TEST_WINDOW: usize = 4096;
/// Shape: synthetic pack length used to plant a stale foreign wait on `Repository::waiting`.
const STALE_PACK_LEN: u64 = 128;
/// Shape: synthetic pack offset used to plant a stale foreign wait on `Repository::waiting`.
const STALE_WAIT_OFFSET: u64 = 16;
/// Shape: generous upper bound on `claimed_turn` calls to reach the first evicted pack window even
/// when host CPU load trips the shard step quantum after every encoding unit.
const MAX_TURNS_TO_WAIT: usize = 64;
/// Shape: generous timeout in seconds for async `encode_within` / `await_waited` regression tasks.
const ENCODE_TASK_PATIENCE_SECS: u64 = 15;

/// Builds a commit, its single-file tree, and its blob for an in-memory pack, returning
/// `(commit_id, objects)`.
fn commit_with_blob(
  name: &str,
  body: &[u8],
  parent: Option<slates_git::object_name::ObjectId>,
) -> (
  slates_git::object_name::ObjectId,
  Vec<(slates_git::object_name::Kind, Vec<u8>)>,
) {
  use slates_git::object_name::{Kind, ObjectFormat, name_of};
  let blob_id = name_of(ObjectFormat::Sha1, Kind::Blob, body).unwrap();
  let mut tree = Vec::new();
  tree.extend_from_slice(format!("100644 {name}\0").as_bytes());
  tree.extend_from_slice(blob_id.as_bytes());
  let tree_id = name_of(ObjectFormat::Sha1, Kind::Tree, &tree).unwrap();
  let mut commit = format!("tree {tree_id}\n");
  if let Some(parent) = parent {
    commit.push_str(&format!("parent {parent}\n"));
  }
  commit.push_str(
    "author A <a@example.com> 1700000000 +0000\n\
     committer A <a@example.com> 1700000000 +0000\n\n\
     commit\n",
  );
  let commit_bytes = commit.into_bytes();
  let commit_id = name_of(ObjectFormat::Sha1, Kind::Commit, &commit_bytes).unwrap();
  (
    commit_id,
    vec![
      (Kind::Commit, commit_bytes),
      (Kind::Tree, tree),
      (Kind::Blob, body.to_vec()),
    ],
  )
}

/// Commits `objects` as a landed pack on `green` directly into `repository`/`content`, returning
/// `(pack_id, pack_bytes)`.
fn commit_pack_in_store(
  content: &mut slates_vcs::ContentStore,
  repository: &mut slates_git::store::Repository,
  green: u64,
  head: slates_git::object_name::ObjectId,
  objects: &[(slates_git::object_name::Kind, Vec<u8>)],
) -> (slates_vcs::ContentId, Vec<u8>) {
  use slates_git::object_name::ObjectFormat;
  let (pack, offsets) = crate::git_push::tests::whole_pack_with_offsets(objects);
  let naming = slates_git::store::GitNaming {
    format: ObjectFormat::Sha1,
  };
  let mut push = slates_git::store::Push::new(ObjectFormat::Sha1);
  push.extend_pack(content, &pack).unwrap();
  for ((kind, bytes), offset) in objects.iter().zip(offsets) {
    let incoming = slates_git::store::Incoming {
      kind: *kind,
      content: bytes.as_slice(),
      claimed: None,
      depth: 0,
    };
    push
      .admit_placed::<_, core::convert::Infallible>(content, &naming, (incoming, offset))
      .unwrap();
  }
  repository.seal(content, &mut push).unwrap();
  repository.stage(content, &mut push).unwrap();
  push.landed(content);
  let pack_id = push.stored_pack().expect("stored pack").0;
  let mv = repository.admit(content, &push, green, Some(head)).unwrap();
  repository.commit(content, &mut push, &[mv]).unwrap();
  push.abandon(content).unwrap();
  (pack_id, pack)
}

/// Marks every window of `pack` landed and lets it go (`away`) in `content`, also dropping recent
/// object cache entries from `repository`.
fn evict_pack_windows(
  content: &mut slates_vcs::ContentStore,
  repository: &mut slates_git::store::Repository,
  pack: &[u8],
) {
  let window_size = content.window();
  for window in pack.chunks(window_size).map(slates_vcs::ContentId::of) {
    assert!(content.mark_landed(&window));
    content.let_go_landed(&window, None).unwrap();
  }
  repository.let_go_recent(content);
}

/// Restores `waited`'s away window from `packs` back into `content` in pure RAM.
fn restore_waited_window(
  content: &mut slates_vcs::ContentStore,
  packs: &[(slates_vcs::ContentId, Vec<u8>)],
  waited: slates_git::store::packed::Waited,
) {
  let (_, pack) = packs
    .iter()
    .find(|(id, _)| *id == waited.pack)
    .expect("waited pack present in fixture");
  let (window, start, len) = content
    .away_window(&waited.pack, waited.len, waited.offset)
    .expect("waited window is away");
  let from = usize::try_from(start).unwrap();
  let to = from + usize::try_from(len).unwrap();
  content.bring_back(&window, &pack[from..to]).unwrap();
}

/// Drives all pending derivations on `repository` synchronously in pure RAM.
fn derive_all_in_store(
  content: &mut slates_vcs::ContentStore,
  repository: &slates_git::store::Repository,
) {
  let mut deriving = repository.deriving_due(content);
  let mut clock = super::ShardClock;
  loop {
    let quantum = slates_git::store::hook_view::Quantum {
      clock: &mut clock,
      ns: u64::MAX,
    };
    match repository
      .derive_turn(content, &mut deriving, quantum)
      .unwrap()
    {
      slates_git::store::Derived::More => {}
      slates_git::store::Derived::Sets {
        green,
        version,
        sets,
      } => repository
        .keep_derived(content, (green, version), &sets)
        .unwrap(),
      slates_git::store::Derived::Done => break,
    }
  }
}

/// Returns a synthetic stale `Waited` pointing at a foreign pack not owned by the test repository.
fn stale_wait() -> slates_git::store::packed::Waited {
  slates_git::store::packed::Waited {
    pack: slates_vcs::ContentId::of(b"stale-foreign-pack"),
    len: STALE_PACK_LEN,
    offset: STALE_WAIT_OFFSET,
  }
}

/// Simulates a concurrent reader wiping `repository.waiting` between encoding turns.
fn simulate_concurrent_push_clobber(repository: &slates_git::store::Repository) {
  repository.wait_for(stale_wait());
  let _ = repository.waiting();
  assert_eq!(repository.peek_waiting(), None);
}

/// Pure-RAM store and repository fixture for driving [`super::advance_encoding`] directly.
struct AdvanceFixture {
  store: slates_vcs::ContentStore,
  repository: slates_git::store::Repository,
  clock: super::ShardClock,
  exchange: slates_git::store::learn::Exchange,
}

impl AdvanceFixture {
  /// Builds an empty pure-RAM fixture calibrated with [`super::ShardClock`].
  fn new() -> Self {
    use slates_git::object_name::ObjectFormat;
    use slates_git::store::Repository;
    use slates_git::store::learn::{Exchange, Rates};

    let store = slates_vcs::ContentStore::new(WAIT_TEST_BUDGET, WAIT_TEST_WINDOW).unwrap();
    let repository = Repository::new(ObjectFormat::Sha1);
    let mut clock = super::ShardClock;
    let exchange = Exchange::cold(Rates::measure(&mut clock));
    Self {
      store,
      repository,
      clock,
      exchange,
    }
  }

  /// Commits a single-file `"alpha.txt"` pack on [`WAIT_TEST_GREEN`] and derives it synchronously.
  fn commit_derived(
    &mut self,
    body: &[u8],
    parent: Option<slates_git::object_name::ObjectId>,
  ) -> (
    slates_git::object_name::ObjectId,
    slates_vcs::ContentId,
    Vec<u8>,
  ) {
    let (commit_id, objects) = commit_with_blob("alpha.txt", body, parent);
    let (pack_id, pack) = commit_pack_in_store(
      &mut self.store,
      &mut self.repository,
      WAIT_TEST_GREEN,
      commit_id,
      &objects,
    );
    derive_all_in_store(&mut self.store, &self.repository);
    (commit_id, pack_id, pack)
  }

  /// Runs one [`super::advance_encoding`] turn with an unbounded budget.
  fn advance(&mut self, encoding: &mut slates_git::store::Encoding) -> super::Advanced {
    use slates_git::store::learn::Clock;

    super::advance_encoding(
      encoding,
      &mut self.repository,
      &mut self.store,
      (&mut self.clock as &mut dyn Clock, u64::MAX, self.exchange),
    )
  }

  /// Plants a stale foreign wait on `Repository::waiting`, runs the first encoding turn, asserts
  /// both wait cells are drained on exit, and returns the directly returned `Waited`.
  fn assert_first_encode_wait_drains_cells(
    &mut self,
    encoding: &mut slates_git::store::Encoding,
  ) -> slates_git::store::packed::Waited {
    use slates_git::store::Progress;

    self.repository.wait_for(stale_wait());
    let first = self.advance(encoding);
    assert!(matches!(first.progress, Ok(Progress::More)));
    let waited = first.waited.expect("encoding stop returns Waited directly");
    assert_eq!(encoding.waiting(), None, "encoding.waiting drained on exit");
    assert_eq!(
      self.repository.peek_waiting(),
      None,
      "shared Repository::waiting drained on exit"
    );
    waited
  }

  /// Drives `encoding` to `Progress::Done` while simulating concurrent clobbers and restoring
  /// each directly returned `Waited` window.
  fn finish_encoding_with_clobbers(
    &mut self,
    encoding: &mut slates_git::store::Encoding,
    packs: &[(slates_vcs::ContentId, Vec<u8>)],
  ) {
    use slates_git::store::Progress;

    loop {
      let stepped = self.advance(encoding);
      assert_eq!(self.repository.peek_waiting(), None);
      match (stepped.progress, stepped.waited) {
        (Ok(Progress::Done), _) => break,
        (Ok(Progress::More), Some(waited)) => {
          simulate_concurrent_push_clobber(&self.repository);
          restore_waited_window(&mut self.store, packs, waited);
        }
        other => panic!("unexpected v0 advance outcome: {other:?}"),
      }
    }
  }

  /// Commits version 1 over `c0` so encoding enters `Stage::Walk` (tree diff), evicts both packs
  /// to trigger a let-go stop during `Stage::Walk`, asserts `advance_encoding` captures and drains
  /// the wait synchronously without stranding `Repository::waiting`, and finishes encoding cleanly.
  fn assert_walk_stage_wait_drains_shared_cell(
    &mut self,
    c0: slates_git::object_name::ObjectId,
    pack_0_id: slates_vcs::ContentId,
    pack_0: &[u8],
  ) {
    use slates_git::store::{Encoding, Progress};

    let (_c1, pack_1_id, pack_1) = self.commit_derived(b"beta body for walk wait\n", Some(c0));
    evict_pack_windows(&mut self.store, &mut self.repository, pack_0);
    evict_pack_windows(&mut self.store, &mut self.repository, &pack_1);

    let mut walk_encoding =
      Encoding::fragments(&self.repository, &self.store, WAIT_TEST_GREEN, 1).unwrap();
    let walk = self.advance(&mut walk_encoding);
    assert!(
      matches!(walk.progress, Ok(Progress::More)),
      "walk pauses cleanly on away tree pack window: {:?}",
      walk.progress
    );
    let walk_waited = walk.waited.expect("walk captured away tree window");
    assert!(walk_waited.pack == pack_0_id || walk_waited.pack == pack_1_id);
    assert_eq!(walk_encoding.waiting(), None, "encoding.waiting drained");
    assert_eq!(
      self.repository.peek_waiting(),
      None,
      "shared Repository::waiting drained after walk wait"
    );
    let packs = [(pack_0_id, pack_0.to_vec()), (pack_1_id, pack_1)];
    simulate_concurrent_push_clobber(&self.repository);
    restore_waited_window(&mut self.store, &packs, walk_waited);
    self.finish_encoding_with_clobbers(&mut walk_encoding, &packs);
    assert_eq!(self.repository.first_unencoded(), None);
  }
}

/// A-943 (`rt-git-waiting`, §4.17.2): pure in-memory regression proving `advance_encoding` clears
/// stale waits on entry, returns `waited` synchronously for both `Stage::Encode` stops and
/// `Stage::Walk` tree-diff reads without leaving `Repository::waiting` or `Encoding::waiting`
/// populated across `.await`, and finishes encoding even when concurrent tasks clobber
/// `Repository::waiting` between turns.
#[test]
fn t_rt_git_encode_advance_returns_waiting_directly_and_drains_shared_cell() {
  use slates_git::store::Encoding;

  let mut fixture = AdvanceFixture::new();
  let (c0, pack_0_id, pack_0) = fixture.commit_derived(b"alpha body for encode wait\n", None);
  evict_pack_windows(&mut fixture.store, &mut fixture.repository, &pack_0);

  let mut encoding =
    Encoding::fragments(&fixture.repository, &fixture.store, WAIT_TEST_GREEN, 0).unwrap();
  let waited_0 = fixture.assert_first_encode_wait_drains_cells(&mut encoding);
  assert_eq!(waited_0.pack, pack_0_id, "stale foreign wait was cleared");

  simulate_concurrent_push_clobber(&fixture.repository);
  let packs = [(pack_0_id, pack_0)];
  restore_waited_window(&mut fixture.store, &packs, waited_0);
  fixture.finish_encoding_with_clobbers(&mut encoding, &packs);
  assert_eq!(fixture.repository.first_unencoded(), None);

  let [(_, pack_0)] = packs;
  fixture.assert_walk_stage_wait_drains_shared_cell(c0, pack_0_id, &pack_0);
}

/// Restores `waited`'s away window on `state`'s content store inside a shard lend.
fn restore_on_shard(
  state: &mut crate::state::ShardState,
  packs: &[(slates_vcs::ContentId, Vec<u8>)],
  waited: slates_git::store::packed::Waited,
) {
  super::super::lend(&mut state.store, &mut state.vcs_stores, 0);
  {
    let lent = super::super::Lent::new(&mut state.store, &mut state.vcs_stores);
    let content = lent.stores.content_mut().expect("content store");
    restore_waited_window(content, packs, waited);
  }
  super::super::settle(state);
}

/// Drives `git_encode::turn(state, id)` to `Turned::Idle`, asserting that every `Turned::Waiting`
/// leaves `Repository::waiting` drained (`None`), simulating a concurrent push clobber before
/// restoring each waited window, and returning the number of `Turned::Waiting` stops observed.
fn drive_turn_with_clobbers(
  state: &mut crate::state::ShardState,
  id: slates_db::catalog::RepositoryId,
  packs: &[(slates_vcs::ContentId, Vec<u8>)],
) -> usize {
  let mut waits = 0_usize;
  loop {
    let outcome = turn(state, id);
    let leaked = state
      .vcs_stores
      .git_ref(id)
      .and_then(|(_, store)| store.repository.peek_waiting());
    assert_eq!(
      leaked, None,
      "git_encode::turn leaked wait into shared Repository::waiting"
    );
    match outcome {
      Turned::Idle => return waits,
      Turned::More => {}
      Turned::Waiting(waited) => {
        waits += 1;
        if let Some((_, store)) = state.vcs_stores.git_ref(id) {
          simulate_concurrent_push_clobber(&store.repository);
        }
        restore_on_shard(state, packs, waited);
      }
      Turned::Claimed => panic!("unexpected bring-back claim in single-driver turn loop"),
    }
  }
}

/// Commits `objects` as a landed pack on `green` in `id`'s store on `state` and lets every pack
/// window go (`away`), returning `(pack_id, pack_bytes)`.
fn commit_and_evict_pack(
  state: &mut crate::state::ShardState,
  id: slates_db::catalog::RepositoryId,
  green: u64,
  head: slates_git::object_name::ObjectId,
  objects: &[(slates_git::object_name::Kind, Vec<u8>)],
) -> (slates_vcs::ContentId, Vec<u8>) {
  super::super::lend(&mut state.store, &mut state.vcs_stores, 0);
  let committed = {
    let lent = super::super::Lent::new(&mut state.store, &mut state.vcs_stores);
    let (content, store) = lent.stores.git(id).expect("git store");
    let committed = commit_pack_in_store(content, &mut store.repository, green, head, objects);
    evict_pack_windows(content, &mut store.repository, &committed.1);
    committed
  };
  super::super::settle(state);
  committed
}

/// Evicts every window of `pack` and clears recent object cache on `state`'s shard lend.
fn evict_on_shard(
  state: &mut crate::state::ShardState,
  id: slates_db::catalog::RepositoryId,
  pack: &[u8],
) {
  super::super::lend(&mut state.store, &mut state.vcs_stores, 0);
  {
    let lent = super::super::Lent::new(&mut state.store, &mut state.vcs_stores);
    let (content, store) = lent.stores.git(id).expect("git store");
    evict_pack_windows(content, &mut store.repository, pack);
  }
  super::super::settle(state);
}

/// Drives the first `git_encode::turn` on `id` into `git_derive::Turned::Waiting`, asserts that
/// shared `Repository::waiting` is drained and names `expected_pack`, restores the waited window,
/// and completes derivation.
fn derive_after_first_wait(
  state: &mut crate::state::ShardState,
  id: slates_db::catalog::RepositoryId,
  expected_pack: slates_vcs::ContentId,
  packs: &[(slates_vcs::ContentId, Vec<u8>)],
) {
  let first = turn(state, id);
  let leaked = state
    .vcs_stores
    .git_ref(id)
    .and_then(|(_, store)| store.repository.peek_waiting());
  assert_eq!(leaked, None);
  let Turned::Waiting(waited) = first else {
    panic!("expected Turned::Waiting from git_derive, got {first:?}");
  };
  assert_eq!(waited.pack, expected_pack);
  restore_on_shard(state, packs, waited);
  while super::super::git_derive::turn(state, id) == super::super::git_derive::Turned::More {}
}

/// A-943 (`rt-git-waiting`, §4.17.2): proves `git_encode::turn` propagates
/// `Turned::Waiting(waited)` directly across derivation, encoding, and `Stage::Walk` tree diffs
/// without ever parking a wait into shared `Repository::waiting`, and finishes encoding cleanly
/// even when concurrent pushes clobber `Repository::waiting` between turns.
#[test]
fn t_rt_git_encode_turn_returns_waiting_without_stranding_shared_cell() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let id = crate::git_push::tests::git_repository_on(&daemon, "encode-wait");
  crate::daemon::observe_first(&daemon, move |state| {
    let (c0, objects_0) = commit_with_blob("alpha.txt", b"alpha body for pack window\n", None);
    let pack_0 = commit_and_evict_pack(state, id, WAIT_TEST_GREEN, c0, &objects_0);
    let mut packs = vec![pack_0.clone()];

    derive_after_first_wait(state, id, pack_0.0, &packs);
    evict_on_shard(state, id, &pack_0.1);
    let encode_waits = drive_turn_with_clobbers(state, id, &packs);
    assert!(
      encode_waits >= 1,
      "expected Turned::Waiting from encoding after re-evicting pack_0"
    );
    assert_eq!(state.refusals.get(super::ENCODED).copied(), Some(1));

    let (c1, objects_1) = commit_with_blob("alpha.txt", b"beta body for pack window\n", Some(c0));
    let pack_1 = commit_and_evict_pack(state, id, WAIT_TEST_GREEN, c1, &objects_1);
    evict_on_shard(state, id, &pack_0.1);
    packs.push(pack_1);

    let waits = drive_turn_with_clobbers(state, id, &packs);
    assert!(waits >= 1, "expected at least one Turned::Waiting on v1");
    assert_eq!(state.refusals.get(super::ENCODED).copied(), Some(2));
    assert_eq!(state.refusals.get(super::REFUSED).copied().unwrap_or(0), 0);
  });
  daemon.stop();
}

/// Drives `super::claimed_turn(state, id)` past any quantum-paced `ClaimedTurn::More` turns
/// until encoding pauses on an evicted pack window and returns its non-optional `EncodeWaitGuard`.
fn drive_claimed_turn_until_waiting(
  state: &mut crate::state::ShardState,
  id: slates_db::catalog::RepositoryId,
) -> (slates_git::store::packed::Waited, super::EncodeWaitGuard) {
  for _ in 0..MAX_TURNS_TO_WAIT {
    match super::claimed_turn(state, id) {
      super::ClaimedTurn::Waiting(waited, claim) => return (waited, claim),
      super::ClaimedTurn::More => {}
      super::ClaimedTurn::Claimed => {
        panic!("unexpected ClaimedTurn::Claimed before acquiring claim");
      }
      super::ClaimedTurn::Idle => {
        panic!("expected ClaimedTurn::Waiting on evicted pack encode, got ClaimedTurn::Idle");
      }
    }
  }
  panic!("encode did not reach ClaimedTurn::Waiting within {MAX_TURNS_TO_WAIT} turns");
}

/// Verifies `EncodeWaitGuard` (`Encodings::claimed`) forces concurrent `turn` calls to return
/// `Turned::Claimed` without tripping `Encoding::stopped_at` (`REFUSED`), and releasing the claim
/// lets encoding finish cleanly.
fn assert_wait_claim_blocks_concurrent_turn(
  state: &mut crate::state::ShardState,
  id: slates_db::catalog::RepositoryId,
) {
  let (c0, objects_0) = commit_with_blob("alpha.txt", b"alpha body for encode claim\n", None);
  let pack_0 = commit_and_evict_pack(state, id, WAIT_TEST_GREEN, c0, &objects_0);
  derive_after_first_wait(state, id, pack_0.0, std::slice::from_ref(&pack_0));
  evict_on_shard(state, id, &pack_0.1);

  let (waited, claim) = drive_claimed_turn_until_waiting(state, id);
  let had_claim = state.vcs_stores.encodings.claimed.contains_key(&id);
  let concurrent = turn(state, id);
  let refused_while_claimed = state.refusals.get(super::REFUSED).copied().unwrap_or(0);
  claim.release_in(state);
  restore_on_shard(state, std::slice::from_ref(&pack_0), waited);
  let _waits = drive_turn_with_clobbers(state, id, std::slice::from_ref(&pack_0));
  assert_eq!(
    (
      had_claim,
      concurrent,
      refused_while_claimed,
      state.refusals.get(super::ENCODED).copied(),
      state.refusals.get(super::REFUSED).copied().unwrap_or(0),
    ),
    (true, Turned::Claimed, 0, Some(1), 0)
  );
}

/// Verifies a sibling task awaiting `Turned::Claimed` parks its waker in `Encodings::claimed`
/// (zero spin) and wakes immediately on normal claim release.
async fn assert_wait_for_claim_wakes_on_release(id: slates_db::catalog::RepositoryId) {
  let claim =
    crate::state::with_state(|state| super::EncodeWaitGuard::claim(state, id, None)).flatten();
  assert!(claim.is_some());
  let waiter = slates_rt::futures::spawn(async move {
    super::wait_for_claim(id).await;
  })
  .expect("spawn waiter");
  slates_rt::futures::yield_now().await;
  let parked = crate::state::with_state(|state| {
    state
      .vcs_stores
      .encodings
      .claimed
      .get(&id)
      .map(|entry| entry.waiters.len())
  })
  .flatten();
  assert_eq!(parked, Some(1), "sibling driver parks its waker in claimed");
  drop(claim);
  assert_eq!(
    slates_rt::futures::join(waiter).await,
    Ok(slates_rt::Outcome::Completed)
  );
}

/// Verifies a sibling task parked in `Encodings::claimed` wakes immediately on `abandon` and that
/// dropping a stale pre-`abandon` guard does not release a newer claim (monotonic claim sequence).
async fn assert_wait_for_claim_wakes_on_abandon(id: slates_db::catalog::RepositoryId) {
  let stale_claim =
    crate::state::with_state(|state| super::EncodeWaitGuard::claim(state, id, None)).flatten();
  assert!(stale_claim.is_some());
  let waiter = slates_rt::futures::spawn(async move {
    super::wait_for_claim(id).await;
  })
  .expect("spawn waiter");
  slates_rt::futures::yield_now().await;
  let _ = crate::state::with_state(|state| super::abandon(state, id));
  assert_eq!(
    slates_rt::futures::join(waiter).await,
    Ok(slates_rt::Outcome::Completed)
  );
  let newer_claim =
    crate::state::with_state(|state| super::EncodeWaitGuard::claim(state, id, None)).flatten();
  assert!(newer_claim.is_some());
  drop(stale_claim);
  let still_claimed =
    crate::state::with_state(|state| state.vcs_stores.encodings.claimed.contains_key(&id))
      .unwrap_or(false);
  assert!(
    still_claimed,
    "stale pre-abandon EncodeWaitGuard drop must not release a newer claim"
  );
  drop(newer_claim);
}

/// Verifies duplicate `encode_behind` registration (when `Encodings::behind` already holds `id`)
/// preserves the active encoding and its `BEGUN` count, releases the handed-off claim, stashes
/// `waited` in `pending_waits`, and lets the active driver resume and finish without `REFUSED`.
fn assert_duplicate_encode_behind_is_non_destructive(
  state: &mut crate::state::ShardState,
  id: slates_db::catalog::RepositoryId,
) -> (
  slates_vcs::ContentId,
  Vec<u8>,
  slates_git::store::packed::Waited,
  super::EncodeWaitGuard,
) {
  let (c0, objects_0) = commit_with_blob("dup.txt", b"duplicate encode_behind body\n", None);
  let pack_0 = commit_and_evict_pack(state, id, WAIT_TEST_GREEN, c0, &objects_0);
  derive_after_first_wait(state, id, pack_0.0, std::slice::from_ref(&pack_0));
  evict_on_shard(state, id, &pack_0.1);

  let (waited, claim) = drive_claimed_turn_until_waiting(state, id);
  // Simulate an already-running `encode_ahead` task registered in `behind`.
  state.vcs_stores.encodings.behind.insert(id);
  (pack_0.0, pack_0.1, waited, claim)
}

/// A-943 (`rt-git-waiting`, §4.17.2): proves (1) holding an `EncodeWaitGuard` makes concurrent
/// `git_encode::turn` return explicit `Turned::Claimed` without tripping `Encoding::stopped_at`,
/// (2) `wait_for_claim` parks its waker in `Encodings::claimed` and wakes on release and `abandon`,
/// and (3) duplicate `encode_behind` is non-destructive (preserves `ActiveEncoding` and `BEGUN == 1`,
/// hands `waited` via `pending_waits`, and finishes cleanly with `ENCODED == 1`, `REFUSED == 0`).
#[test]
fn t_rt_git_encode_wait_claim_waker_and_non_destructive_encode_behind() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let id_claim = crate::git_push::tests::git_repository_on(&daemon, "encode-claim");
  let id_dup = crate::git_push::tests::git_repository_on(&daemon, "encode-dup");
  crate::daemon::observe_first(&daemon, move |state| {
    assert_wait_claim_blocks_concurrent_turn(state, id_claim);
  });

  let patience = std::time::Duration::from_secs(ENCODE_TASK_PATIENCE_SECS);
  crate::test_store::run_on_first(
    &daemon,
    move || async move {
      assert_wait_for_claim_wakes_on_release(id_claim).await;
      assert_wait_for_claim_wakes_on_abandon(id_claim).await;

      let (pack_id, pack_bytes, waited, claim) = crate::state::with_state(|state| {
        assert_duplicate_encode_behind_is_non_destructive(state, id_dup)
      })
      .unwrap();
      let begun_before =
        crate::state::with_state(|state| state.refusals.get(super::BEGUN).copied().unwrap_or(0))
          .unwrap();
      // Duplicate `encode_behind` must NOT destroy the active encoding or leak the claim.
      super::encode_behind(id_dup, Some((waited, claim)));
      let (still_active, claim_cleared, popped_wait) = crate::state::with_state(|state| {
        state.vcs_stores.encodings.behind.remove(&id_dup);
        (
          state.vcs_stores.encodings.active.contains_key(&id_dup),
          !state.vcs_stores.encodings.claimed.contains_key(&id_dup),
          turn(state, id_dup),
        )
      })
      .unwrap();
      assert_eq!(
        (still_active, claim_cleared, popped_wait),
        (true, true, Turned::Waiting(waited)),
        "duplicate encode_behind must keep ActiveEncoding alive and surface waited via pending_waits"
      );
      let (begun_after, encoded, refused) = crate::state::with_state(|state| {
        let packs = [(pack_id, pack_bytes)];
        restore_on_shard(state, &packs, waited);
        let _waits = drive_turn_with_clobbers(state, id_dup, &packs);
        (
          state.refusals.get(super::BEGUN).copied().unwrap_or(0),
          state.refusals.get(super::ENCODED).copied().unwrap_or(0),
          state.refusals.get(super::REFUSED).copied().unwrap_or(0),
        )
      })
      .unwrap();
      assert_eq!(
        (begun_after, encoded, refused),
        (begun_before, 2, 0),
        "encoding finished without restarting BEGUN or tripping REFUSED"
      );
    },
    patience,
  );
  daemon.stop();
}

/// A-943 (`rt-git-waiting`, §4.17.2): proves (1) `await_waited` stops cleanly on a repeated
/// identical failed bring-back (`last_failed` spin guard) while dropping its `EncodeWaitGuard`
/// claim, (2) a timed-out `encode_within` hands its pending wait off to `encode_behind` without
/// leaking `Encodings::claimed`, and (3) dropping `EncodeBehindGuard` (task cancellation) removes
/// `id` from `Encodings::behind`.
#[test]
fn t_rt_git_encode_spin_guard_handoff_and_behind_cancel_guard() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let id = crate::git_push::tests::git_repository_on(&daemon, "encode-spin");
  let waited = crate::daemon::observe_first(&daemon, move |state| {
    let (c0, objects_0) = commit_with_blob("spin.txt", b"body for spin guard\n", None);
    let pack_0 = commit_and_evict_pack(state, id, WAIT_TEST_GREEN, c0, &objects_0);
    // Keep pack_0 unlanded on the node store so `brought_back_own` fails deterministically.
    slates_git::store::packed::Waited {
      pack: pack_0.0,
      len: u64::try_from(pack_0.1.len()).unwrap(),
      offset: 0,
    }
  });

  let patience = std::time::Duration::from_secs(ENCODE_TASK_PATIENCE_SECS);
  let (first_continue, second_continue, claims_left, behind_after_drop) =
    crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let mut last_failed = None;
        let claim_1 =
          crate::state::with_state(|state| super::EncodeWaitGuard::claim(state, id, Some(waited)))
            .flatten()
            .expect("claim_1");
        let first = super::await_waited(id, waited, claim_1, &mut last_failed).await;
        let claim_2 =
          crate::state::with_state(|state| super::EncodeWaitGuard::claim(state, id, Some(waited)))
            .flatten()
            .expect("claim_2");
        let second = super::await_waited(id, waited, claim_2, &mut last_failed).await;
        let resident_refused = crate::state::with_state(|state| {
          state
            .refusals
            .get(super::super::upload::RESIDENT_REFUSED)
            .copied()
            .unwrap_or(0)
        })
        .unwrap();
        assert_eq!(
          resident_refused, 2,
          "second await_waited call must retry brought_back_own once before stopping"
        );
        // Exercise `EncodeBehindGuard` drop cleanup (simulating cancellation of `encode_behind`).
        let _ = crate::state::with_state(|state| state.vcs_stores.encodings.behind.insert(id));
        {
          let _guard = super::EncodeBehindGuard { id };
        }
        let (claims_left, behind_after_drop) = crate::state::with_state(|state| {
          (
            state.vcs_stores.encodings.claimed.contains_key(&id),
            state.vcs_stores.encodings.behind.contains(&id),
          )
        })
        .unwrap();
        (first, second, claims_left, behind_after_drop)
      },
      patience,
    );

  // Also verify timed-out `encode_within(id, 0)` on an away pack hands off without stranding
  // `Encodings::claimed` or `Repository::waiting`.
  let timed_out_idle =
    crate::test_store::run_on_first(&daemon, move || super::encode_within(id, 0), patience);
  let (leaked_wait, refused_count) = crate::daemon::observe_first(&daemon, move |state| {
    let leaked = state
      .vcs_stores
      .git_ref(id)
      .and_then(|(_, store)| store.repository.peek_waiting());
    let refused = state.refusals.get(super::REFUSED).copied().unwrap_or(0);
    (leaked, refused)
  });

  daemon.stop();
  assert_eq!(
    (
      first_continue,
      second_continue,
      claims_left,
      behind_after_drop,
      timed_out_idle,
      leaked_wait,
      refused_count,
    ),
    (true, false, false, false, false, None, 0)
  );
}

/// Shape: incompressible single-blob window count spanning 3 windows so one `reused_as_kept`
/// `raw_crc` unit needs multiple simultaneous pins and hits `can_retain_unit_pin`'s one-window
/// shard headroom floor under tight pressure.
const PIN_CAP_BLOB_WINDOWS: usize = 3;

/// Seeds `state.vcs_usage` with `id`, divides grants once, and sets `spare = 0` so `read_backs`
/// enforces `bound(state, id) == 0` on every bring-back without `grants::current_at` re-dividing.
fn enforce_zero_read_back_bound(
  state: &mut crate::state::ShardState,
  id: slates_db::catalog::RepositoryId,
) {
  let now = slates_rt::futures::now_ns();
  state.vcs_usage.derived(&id, (1, 0), now);
  let _ = crate::vcs_share::grants::current_at(state, now);
  state.vcs_grants.spare = 0;
}

/// Brings back every chunk of `pack` on `state`, derives all pending versions of `id`, then
/// evicts every pack window again and enforces a zero `read_backs` bound.
fn derive_then_evict_with_zero_bound(
  state: &mut crate::state::ShardState,
  id: slates_db::catalog::RepositoryId,
  pack: &[u8],
  window: usize,
) {
  for chunk in pack.chunks(window) {
    let cid = slates_vcs::ContentId::of(chunk);
    super::super::within_budget(state, u64::try_from(chunk.len()).unwrap(), |stores| {
      stores
        .content_mut()
        .expect("content")
        .bring_back(&cid, chunk)
        .unwrap();
    });
  }
  while super::super::git_derive::turn(state, id) == super::super::git_derive::Turned::More {}
  evict_on_shard(state, id, pack);
  enforce_zero_read_back_bound(state, id);
}

/// A-943 (`rt-git-waiting`, §4.17.2): proves `store_brought_pin` enforces `can_retain_unit_pin`'s
/// derived one-window shard headroom floor under tight shard pressure, failing closed
/// (`REFUSED == 1`, dropping the active encoding, and releasing all read pins).
#[test]
fn t_rt_git_encode_derived_pin_cap_refuses_cleanly() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let id_cap = crate::git_push::tests::git_repository_on(&daemon, "encode-pin-cap");

  let (disk, pack_bytes, window_ids, saved_hold) =
    crate::daemon::observe_first(&daemon, move |state| {
      let window = state.vcs_stores.content().expect("content store").window();
      let body =
        encode_incompressible_bytes(ENCODE_BLOB_SEED ^ 0x55, window * PIN_CAP_BLOB_WINDOWS);
      let (head, objects) = commit_with_blob("big.bin", &body, None);
      let (_pack_id, pack) = commit_and_evict_pack(state, id_cap, WAIT_TEST_GREEN, head, &objects);
      let ids: Vec<slates_vcs::ContentId> =
        pack.chunks(window).map(slates_vcs::ContentId::of).collect();
      derive_then_evict_with_zero_bound(state, id_cap, &pack, window);
      // Withhold room so admittable room is 2.5 windows (leaving slack for Commit+Tree part bytes):
      // after pin 1, ~1.5 windows remain (allowed); after pin 2, ~0.5 windows < 1 window remain,
      // tripping `can_retain_unit_pin`'s one-window shard headroom floor cleanly inside
      // `store_brought_pin`.
      let saved_hold = state.store.budget.hold();
      let room_now = super::super::admittable_room(state).bytes();
      let window_u64 = u64::try_from(window).unwrap();
      let target_room = window_u64.saturating_mul(2).saturating_add(window_u64 / 2);
      let tighten = room_now.saturating_sub(target_room);
      state
        .store
        .budget
        .set_hold(saved_hold.saturating_add(tighten));
      (
        state.vcs_disk.clone().expect("vcs disk"),
        pack,
        ids,
        saved_hold,
      )
    });
  assert!(
    window_ids.len() >= PIN_CAP_BLOB_WINDOWS,
    "non-vacuity: multi-window blob must span >= {PIN_CAP_BLOB_WINDOWS} windows"
  );
  land_pack_payload(disk, 43, pack_bytes);

  let patience = std::time::Duration::from_secs(ENCODE_TASK_PATIENCE_SECS);
  let finished = crate::test_store::run_on_first(
    &daemon,
    move || super::encode_within(id_cap, super::FETCH_WAIT_NS),
    patience,
  );
  let (refused, active_left, pinned_left) = crate::daemon::observe_first(&daemon, move |state| {
    state.store.budget.set_hold(saved_hold);
    let pinned_left = window_ids
      .iter()
      .filter(|w| super::super::named_objects::read_pinned(w))
      .count();
    (
      state.refusals.get(super::REFUSED).copied().unwrap_or(0),
      state.vcs_stores.encodings.active.contains_key(&id_cap),
      pinned_left,
    )
  });
  daemon.stop();
  assert_eq!(
    (finished, refused, active_left, pinned_left),
    (false, 1, false, 0),
    "exceeding derived can_retain_unit_pin floor must refuse cleanly, drop active encoding, and release all pins"
  );
}

/// Shape: number of distinct one-window incompressible blobs packed together to prove
/// `encode_within` clears per-unit pins on forward progress (`progress_epoch`) so `read_backs`
/// evicts completed windows instead of pinning the entire pack simultaneously.
const MULTI_BLOB_COUNT: usize = 8;

/// Shape: deterministic xorshift64 seed for incompressible `git_encode` multi-window blob bodies.
const ENCODE_BLOB_SEED: u64 = 0x0051_a7e5_e4c0_de01;

/// Generates `len` deterministic pseudo-random bytes so zlib compression keeps each blob near one
/// content-store window.
fn encode_incompressible_bytes(mut state: u64, len: usize) -> Vec<u8> {
  let mut out = Vec::with_capacity(len);
  while out.len() < len {
    state ^= state << 13;
    state ^= state >> 7;
    state ^= state << 17;
    out.extend_from_slice(&state.to_le_bytes());
  }
  out.truncate(len);
  out
}

/// Builds a commit holding `count` distinct incompressible blobs, each `blob_len` bytes long.
fn commit_with_many_blobs(
  count: usize,
  blob_len: usize,
) -> (
  slates_git::object_name::ObjectId,
  Vec<(slates_git::object_name::Kind, Vec<u8>)>,
) {
  use slates_git::object_name::{Kind, ObjectFormat, name_of};

  let mut objects = Vec::with_capacity(count + 2);
  let mut tree = Vec::new();
  for index in 0..count {
    let seed = ENCODE_BLOB_SEED.wrapping_add(u64::try_from(index).unwrap().wrapping_mul(0x9e37));
    let body = encode_incompressible_bytes(seed, blob_len);
    let blob_id = name_of(ObjectFormat::Sha1, Kind::Blob, &body).unwrap();
    tree.extend_from_slice(format!("100644 blob-{index:02}.bin\0").as_bytes());
    tree.extend_from_slice(blob_id.as_bytes());
    objects.push((Kind::Blob, body));
  }
  let tree_id = name_of(ObjectFormat::Sha1, Kind::Tree, &tree).unwrap();
  let commit = format!(
    "tree {tree_id}\n\
     author A <a@example.com> 1700000000 +0000\n\
     committer A <a@example.com> 1700000000 +0000\n\n\
     multi-blob\n"
  )
  .into_bytes();
  let commit_id = name_of(ObjectFormat::Sha1, Kind::Commit, &commit).unwrap();
  objects.push((Kind::Tree, tree));
  objects.push((Kind::Commit, commit));
  (commit_id, objects)
}

/// Lands `pack` on `disk` as a changeset `Payload` section so `read_through::bring_back_window`
/// restores evicted windows through the real node store path.
fn land_pack_payload(disk: slates_store::owner::StoreHandle, seq: u64, pack: Vec<u8>) {
  let header = slates_store::log::Header {
    tool: slates_store::log::Tool::Git,
    repository: u128::from(seq),
    sequence: seq,
    judged_over: 0,
    grant: 0,
    work: 0,
    time_ns: slates_rt::futures::now_ns(),
    sections: 0,
  };
  let parts = vec![(slates_store::log::SectionKind::Payload, pack)];
  assert!(crate::test_store::land_blocking(disk, header, parts));
}

/// A-943 (`rt-git-waiting`, §4.17.2): end-to-end multi-window `encode_within` regression proving
/// per-unit pins clear on forward progress (`Encoding::progress_epoch`) so `vcs_share::read_backs`
/// evicts earlier windows across consecutive `Turned::Waiting` turns (`evicted > 0`) instead of
/// retaining every window of a pack simultaneously.
#[test]
fn t_rt_git_encode_multi_window_clears_pins_on_progress_and_allows_eviction() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let id = crate::git_push::tests::git_repository_on(&daemon, "encode-evict");
  let (disk, pack_bytes, window_ids) = crate::daemon::observe_first(&daemon, move |state| {
    let window = state.vcs_stores.content().expect("content store").window();
    let (head, objects) = commit_with_many_blobs(MULTI_BLOB_COUNT, window);
    let (_pack_id, pack) = commit_and_evict_pack(state, id, WAIT_TEST_GREEN, head, &objects);
    let ids: Vec<slates_vcs::ContentId> =
      pack.chunks(window).map(slates_vcs::ContentId::of).collect();
    derive_then_evict_with_zero_bound(state, id, &pack, window);
    (state.vcs_disk.clone().expect("vcs disk"), pack, ids)
  });
  assert!(
    window_ids.len() >= MULTI_BLOB_COUNT,
    "non-vacuity: pack must span at least {MULTI_BLOB_COUNT} windows, got {}",
    window_ids.len()
  );
  land_pack_payload(disk, 42, pack_bytes);

  let patience = std::time::Duration::from_secs(ENCODE_TASK_PATIENCE_SECS);
  let finished = crate::test_store::run_on_first(
    &daemon,
    move || super::encode_within(id, super::FETCH_WAIT_NS),
    patience,
  );
  let (encoded, refused, past_bound, evicted, brought, pinned_left) =
    crate::daemon::observe_first(&daemon, move |state| {
      let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
      let pinned_left = window_ids
        .iter()
        .filter(|w| super::super::named_objects::read_pinned(w))
        .count();
      (
        count(super::ENCODED),
        count(super::REFUSED),
        count(crate::vcs_share::read_backs::PAST_BOUND),
        count(crate::vcs_share::read_backs::LET_GO),
        count(super::super::read_through::BROUGHT_BACK),
        pinned_left,
      )
    });
  daemon.stop();
  assert_eq!((finished, encoded, refused, pinned_left), (true, 1, 0, 0));
  assert!(
    brought >= u64::try_from(MULTI_BLOB_COUNT).unwrap(),
    "non-vacuity: expected >= {MULTI_BLOB_COUNT} bring-backs, got {brought}"
  );
  assert!(
    past_bound > 0,
    "non-vacuity: read_backs bound enforcement must trigger during encode_within (past_bound={past_bound})"
  );
  assert!(
    evicted > 0,
    "progress-based pin clearing must allow read_backs to evict completed windows \
     (brought={brought}, past_bound={past_bound}, evicted={evicted})"
  );
}

/// Shape: distinct xorshift64 seeds for the two one-window packs in the B1 cancellation test.
const CANCEL_PACK_0_SEED: u64 = 0x1111_2222_3333_4444;
/// Shape: second pack seed for the B1 cancellation test.
const CANCEL_PACK_1_SEED: u64 = 0x5555_6666_7777_8888;
/// Shape: changeset sequence numbers for landing the two B1 cancellation test packs.
const CANCEL_PACK_0_SEQ: u64 = 100;
/// Shape: second changeset sequence number for the B1 cancellation test.
const CANCEL_PACK_1_SEQ: u64 = 101;
/// Shape: bounded yield count waiting for `driver_a` to enter `await_waited` holding `claimed`.
const MAX_CLAIM_WAIT_YIELDS: usize = 1024;
/// Shape: deterministic xorshift64 seed for the concurrent-resident pin / idle give-back test blob.
const CONCURRENT_PIN_SEED: u64 = 0x0051_a7e5_e4c0_deab;
/// Shape: changeset sequence number for the concurrent-resident pin / idle give-back test pack.
const CONCURRENT_PIN_PACK_SEQ: u64 = 102;

/// Builds `(commit_id, objects)` ordered Commit (window 0), 1-window incompressible Blob (crossing
/// into window 1), and Tree (strictly in window 1) so evicting window 1+ lets `begin_encoding`
/// succeed on window 0 and pauses `Stage::Walk` on window 1.
fn commit_with_blob_before_tree(
  seed: u64,
  window: usize,
  parent: Option<slates_git::object_name::ObjectId>,
) -> (
  slates_git::object_name::ObjectId,
  Vec<(slates_git::object_name::Kind, Vec<u8>)>,
) {
  use slates_git::object_name::{Kind, ObjectFormat, name_of};

  let body = encode_incompressible_bytes(seed, window);
  let blob_id = name_of(ObjectFormat::Sha1, Kind::Blob, &body).unwrap();
  let mut tree = Vec::new();
  tree.extend_from_slice(b"100644 data.bin\0");
  tree.extend_from_slice(blob_id.as_bytes());
  let tree_id = name_of(ObjectFormat::Sha1, Kind::Tree, &tree).unwrap();
  let mut commit = format!("tree {tree_id}\n");
  if let Some(parent_id) = parent {
    commit.push_str(&format!("parent {parent_id}\n"));
  }
  commit.push_str(
    "author A <a@example.com> 1700000000 +0000\n\
     committer A <a@example.com> 1700000000 +0000\n\n\
     commit\n",
  );
  let commit_bytes = commit.into_bytes();
  let commit_id = name_of(ObjectFormat::Sha1, Kind::Commit, &commit_bytes).unwrap();
  (
    commit_id,
    vec![
      (Kind::Commit, commit_bytes),
      (Kind::Blob, body),
      (Kind::Tree, tree),
    ],
  )
}

/// Evicts window 1+ of each pack in `packs` (leaving window 0 resident), drops recent object cache,
/// and sets a zero `read_backs` bound for `id`.
fn evict_tail_windows_with_zero_bound(
  state: &mut crate::state::ShardState,
  id: slates_db::catalog::RepositoryId,
  packs: &[&[u8]],
  window: usize,
) {
  super::super::lend(&mut state.store, &mut state.vcs_stores, 0);
  {
    let lent = super::super::Lent::new(&mut state.store, &mut state.vcs_stores);
    let (content, store) = lent.stores.git(id).expect("git store");
    for pack in packs {
      for chunk in pack.chunks(window).skip(1) {
        let cid = slates_vcs::ContentId::of(chunk);
        assert!(content.mark_landed(&cid));
        content.let_go_landed(&cid, None).unwrap();
      }
    }
    store.repository.let_go_recent(content);
  }
  super::super::settle(state);
  enforce_zero_read_back_bound(state, id);
}

/// Commits `objects` on `id` via a shard lend and derives all pending versions synchronously.
fn commit_and_derive_on_shard(
  state: &mut crate::state::ShardState,
  id: slates_db::catalog::RepositoryId,
  head: slates_git::object_name::ObjectId,
  objects: &[(slates_git::object_name::Kind, Vec<u8>)],
) -> (slates_vcs::ContentId, Vec<u8>) {
  super::super::lend(&mut state.store, &mut state.vcs_stores, 0);
  let committed = {
    let lent = super::super::Lent::new(&mut state.store, &mut state.vcs_stores);
    let (content, store) = lent.stores.git(id).expect("git store");
    commit_pack_in_store(
      content,
      &mut store.repository,
      WAIT_TEST_GREEN,
      head,
      objects,
    )
  };
  super::super::settle(state);
  while super::super::git_derive::turn(state, id) == super::super::git_derive::Turned::More {}
  committed
}

/// Seeds a two-version repository on `daemon` where v0 is encoded, v1 is derived but unencoded,
/// both packs are landed on disk, and window 1+ of both packs is evicted so `Stage::Walk` pauses.
fn seed_two_pack_walk_wait(daemon: &crate::Daemon, name: &str) -> slates_db::catalog::RepositoryId {
  let id = crate::git_push::tests::git_repository_on(daemon, name);
  let (disk, window, pack_0, pack_1) = crate::daemon::observe_first(daemon, move |state| {
    let window = state.vcs_stores.content().expect("content store").window();
    let (c0, objs_0) = commit_with_blob_before_tree(CANCEL_PACK_0_SEED, window, None);
    let pack_0 = commit_and_derive_on_shard(state, id, c0, &objs_0);
    while turn(state, id) == Turned::More {}
    assert_eq!(state.refusals.get(super::ENCODED).copied(), Some(1));

    let (c1, objs_1) = commit_with_blob_before_tree(CANCEL_PACK_1_SEED, window, Some(c0));
    let pack_1 = commit_and_derive_on_shard(state, id, c1, &objs_1);
    (
      state.vcs_disk.clone().expect("vcs disk"),
      window,
      pack_0.1,
      pack_1.1,
    )
  });
  land_pack_payload(disk.clone(), CANCEL_PACK_0_SEQ, pack_0.clone());
  land_pack_payload(disk, CANCEL_PACK_1_SEQ, pack_1.clone());
  crate::daemon::observe_first(daemon, move |state| {
    evict_tail_windows_with_zero_bound(state, id, &[&pack_0, &pack_1], window);
  });
  id
}

/// Yields until `id` has both an active `ActiveEncoding` and an active bring-back claim.
async fn wait_until_active_and_claimed(id: slates_db::catalog::RepositoryId) {
  for _ in 0..MAX_CLAIM_WAIT_YIELDS {
    let ready = crate::state::with_state(|state| {
      state.vcs_stores.encodings.active.contains_key(&id)
        && state.vcs_stores.encodings.claimed.contains_key(&id)
    })
    .unwrap_or(false);
    if ready {
      return;
    }
    slates_rt::futures::yield_now().await;
  }
}

/// A-943 (`rt-git-waiting`, §4.17.2): proves cancelling an `encode_within` driver while suspended
/// inside `await_waited -> brought_back_own` stashes its unfetched `waited` into
/// `Encodings::pending_waits` before waking parked siblings on `WaitForClaim`, so the woken
/// sibling fetches the window and completes encoding cleanly without tripping `Encoding::stopped_at`
/// or `REFUSED`.
#[test]
fn t_rt_git_encode_cancel_await_waited_preserves_wait_and_completes() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let id = seed_two_pack_walk_wait(&daemon, "cancel-await-waited");

  let patience = std::time::Duration::from_secs(ENCODE_TASK_PATIENCE_SECS);
  let (b_idle, encoded, refused, unencoded) = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      super::super::read_through::TEST_UNANSWERED.with(|unanswered| unanswered.set(true));
      let driver_a = slates_rt::futures::spawn(async move {
        let _ = super::encode_within(id, super::FETCH_WAIT_NS).await;
      })
      .expect("spawn driver_a");

      wait_until_active_and_claimed(id).await;
      let claimed_now = crate::state::with_state(|state| {
        (
          state.vcs_stores.encodings.active.contains_key(&id),
          state.vcs_stores.encodings.claimed.contains_key(&id),
        )
      })
      .unwrap();
      assert_eq!(
        claimed_now,
        (true, true),
        "non-vacuity: driver_a must hold ActiveEncoding claim"
      );

      let (tx, rx) = std::sync::mpsc::channel();
      let driver_b = slates_rt::futures::spawn(async move {
        let idle = super::encode_within(id, super::FETCH_WAIT_NS).await;
        let _ = tx.send(idle);
      })
      .expect("spawn driver_b");
      slates_rt::futures::yield_now().await;
      let parked = crate::state::with_state(|state| {
        state
          .vcs_stores
          .encodings
          .claimed
          .get(&id)
          .map(|entry| entry.waiters.len())
      })
      .flatten();
      assert_eq!(parked, Some(1), "non-vacuity: driver_b parked in claimed");

      slates_rt::futures::cancel(driver_a).expect("cancel driver_a");
      super::super::read_through::TEST_UNANSWERED.with(|unanswered| unanswered.set(false));

      assert_eq!(
        slates_rt::futures::join(driver_b).await,
        Ok(slates_rt::Outcome::Completed)
      );
      let b_idle = rx.recv().expect("driver_b result");
      let (encoded, refused, unencoded) = crate::state::with_state(|state| {
        (
          state.refusals.get(super::ENCODED).copied().unwrap_or(0),
          state.refusals.get(super::REFUSED).copied().unwrap_or(0),
          state
            .vcs_stores
            .git_ref(id)
            .and_then(|(_, store)| store.repository.first_unencoded()),
        )
      })
      .unwrap();
      (b_idle, encoded, refused, unencoded)
    },
    patience,
  );
  daemon.stop();
  assert_eq!(
    (b_idle, encoded, refused, unencoded),
    (true, 2, 0, None),
    "cancelling driver_a during await_waited must stash pending_waits and finish without REFUSED"
  );
}

/// A-943 (`rt-git-waiting`, §4.17.2): proves (a) when `await_waited` meets a window that became
/// resident concurrently (`brought_back_own` returns empty `Reading`), the window is still pinned
/// in `ActiveEncoding::pins` (and deduplicated on repeat), and (b) when `EncodeBehindGuard` drops
/// with `fetches_live(id) == 0` and no active claim, `give_back_idle` drops `ActiveEncoding` and
/// releases its pins.
#[test]
fn t_rt_git_encode_concurrent_resident_pin_and_behind_idle_give_back() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let id = crate::git_push::tests::git_repository_on(&daemon, "concurrent-pin-idle");

  let (disk, pack_id, pack_bytes, window_0) = crate::daemon::observe_first(&daemon, move |state| {
    let window = state.vcs_stores.content().expect("content store").window();
    let body = encode_incompressible_bytes(CONCURRENT_PIN_SEED, window);
    let (head, objects) = commit_with_blob("res.bin", &body, None);
    let (pack_id, pack) = commit_and_evict_pack(state, id, WAIT_TEST_GREEN, head, &objects);
    derive_then_evict_with_zero_bound(state, id, &pack, window);
    let window_0 = slates_vcs::ContentId::of(pack.chunks(window).next().expect("window 0"));
    (
      state.vcs_disk.clone().expect("vcs disk"),
      pack_id,
      pack,
      window_0,
    )
  });
  land_pack_payload(disk, CONCURRENT_PIN_PACK_SEQ, pack_bytes.clone());

  let patience = std::time::Duration::from_secs(ENCODE_TASK_PATIENCE_SECS);
  let (first_ok, pin_count_1, pinned_1, second_ok, pin_count_2, active_after, pinned_after) =
    crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let (waited, claim) = crate::state::with_state(|state| {
          let (waited, claim) = drive_claimed_turn_until_waiting(state, id);
          // Simulate another concurrent reader bringing the waited window back before `await_waited`.
          restore_on_shard(state, &[(pack_id, pack_bytes)], waited);
          (waited, claim)
        })
        .unwrap();

        let mut last_failed = None;
        let first_ok = super::await_waited(id, waited, claim, &mut last_failed).await;
        let (pin_count_1, pinned_1) = crate::state::with_state(|state| {
          (
            state
              .vcs_stores
              .encodings
              .active
              .get(&id)
              .map_or(0, |active| active.pins.len()),
            super::super::named_objects::read_pinned(&window_0),
          )
        })
        .unwrap();

        // Calling `await_waited` again for the same resident window must deduplicate its pin.
        let claim_2 =
          crate::state::with_state(|state| super::EncodeWaitGuard::claim(state, id, Some(waited)))
            .flatten()
            .expect("claim_2");
        let second_ok = super::await_waited(id, waited, claim_2, &mut last_failed).await;
        let pin_count_2 = crate::state::with_state(|state| {
          state
            .vcs_stores
            .encodings
            .active
            .get(&id)
            .map_or(0, |active| active.pins.len())
        })
        .unwrap();

        // Dropping `EncodeBehindGuard` with `fetches_live(id) == 0` and no claim must give back idle.
        let _ = crate::state::with_state(|state| state.vcs_stores.encodings.behind.insert(id));
        {
          let _behind = super::EncodeBehindGuard { id };
        }
        let (active_after, pinned_after) = crate::state::with_state(|state| {
          (
            state.vcs_stores.encodings.active.contains_key(&id),
            super::super::named_objects::read_pinned(&window_0),
          )
        })
        .unwrap();
        (
          first_ok,
          pin_count_1,
          pinned_1,
          second_ok,
          pin_count_2,
          active_after,
          pinned_after,
        )
      },
      patience,
    );
  daemon.stop();
  assert_eq!(
    (
      first_ok,
      pin_count_1,
      pinned_1,
      second_ok,
      pin_count_2,
      active_after,
      pinned_after,
    ),
    (true, 1, true, true, 1, false, false),
    "concurrently resident window must be pinned & deduplicated, and EncodeBehindGuard::drop must give back idle"
  );
}

/// Shape: bounded read-through patience (5 ms) for the transient `Unavailable` retry test.
const UNAVAILABLE_TRANSIENT_PATIENCE_NS: u64 = 5_000_000;
/// Shape: bounded read-through patience (20 ms) for the concurrent `Unavailable` sibling test.
const UNAVAILABLE_CONCURRENT_PATIENCE_NS: u64 = 20_000_000;
/// Shape: number of extra single-window unwalked pushes landed while `ActiveEncoding` is paused.
const MID_ENCODE_DERIVE_PUSHES: u64 = 4;
/// Shape: number of distinct-window subtrees packed into one unwalked commit for per-unit
/// `Deriving::progress_epoch` pin-clearing verification.
const COLD_DERIVE_SUBTREES: usize = 5;
/// Shape: fraction denominator (1/16th of a content window) reserved below `window` so each
/// single-window blob fits strictly within one window on any host chunk size.
const SINGLE_WINDOW_MARGIN_DIVISOR: usize = 16;
/// Shape: deterministic xorshift64 base seed for mid-encoding derivation packs.
const MID_ENCODE_DERIVE_SEED: u64 = 0xB200_0000_0000_0000;
/// Shape: changeset base sequence number for mid-encoding derivation test packs.
const MID_ENCODE_DERIVE_SEQ_BASE: u64 = 200;
/// Shape: changeset sequence number for the cold multi-window subtree derivation pack.
const COLD_DERIVE_SUBTREE_SEQ: u64 = 209;
/// Shape: deterministic xorshift64 seed for the lone-cancel multi-window blob test.
const LONE_CANCEL_SEED: u64 = 0xC4C1_0000_1111_2222;
/// Shape: changeset sequence number for the lone-cancel test pack.
const LONE_CANCEL_PACK_SEQ: u64 = 210;
/// Shape: window count of the lone-cancel blob spanning window 0, window 1, and window 2.
const LONE_CANCEL_BLOB_WINDOWS: usize = 2;

/// Drives the transient `Unavailable` case of Blocker B1: Fetch 1 fails twice under
/// `TEST_UNANSWERED`, then healthy Fetch 2 completes encoding cleanly without tripping `REFUSED`.
async fn assert_transient_unavailable_recovers(id: slates_db::catalog::RepositoryId) {
  let count =
    |state: &crate::state::ShardState, name: &str| state.refusals.get(name).copied().unwrap_or(0);
  super::super::read_through::TEST_PATIENCE_NS.with(|p| p.set(UNAVAILABLE_TRANSIENT_PATIENCE_NS));
  super::super::read_through::TEST_UNANSWERED.with(|u| u.set(true));
  let idle_1 = super::encode_within(id, super::FETCH_WAIT_NS).await;
  super::super::read_through::TEST_UNANSWERED.with(|u| u.set(false));
  super::super::read_through::TEST_PATIENCE_NS.with(|p| p.set(0));

  let after_1 = crate::state::with_state(|state| {
    (
      count(state, super::super::read_through::UNANSWERED),
      state.vcs_stores.encodings.active.contains_key(&id),
      state.vcs_stores.encodings.pending_waits.contains_key(&id),
      count(state, super::REFUSED),
    )
  })
  .unwrap();
  assert_eq!(
    (idle_1, after_1),
    (false, (2, true, true, 0)),
    "Fetch 1 must retry brought_back_own once (2 UNANSWERED) and keep pending_waits synced with ActiveEncoding"
  );

  let idle_2 = super::encode_within(id, super::FETCH_WAIT_NS).await;
  let after_2 = crate::state::with_state(|state| {
    (
      count(state, super::ENCODED),
      count(state, super::REFUSED),
      count(state, super::super::read_through::BROUGHT_BACK),
      state
        .vcs_stores
        .git_ref(id)
        .and_then(|(_, store)| store.repository.first_unencoded()),
    )
  })
  .unwrap();
  assert_eq!(
    (idle_2, after_2.0, after_2.1, after_2.3),
    (true, 2, 0, None),
    "healthy Fetch 2 after transient Unavailable must finish encoding v1 without REFUSED"
  );
  assert!(
    after_2.2 >= 1,
    "non-vacuity: Fetch 2 must bring back the awaited window"
  );
}

/// Drives the concurrent sibling `Unavailable` case of Blocker B1: two drivers under sustained
/// `Unavailable` both return `false` (never falsely idle or `REFUSED`), preserving `pending_waits`
/// so a later healthy fetch completes cleanly.
async fn assert_concurrent_unavailable_preserves_wait(id: slates_db::catalog::RepositoryId) {
  super::super::read_through::TEST_PATIENCE_NS.with(|p| p.set(UNAVAILABLE_CONCURRENT_PATIENCE_NS));
  super::super::read_through::TEST_UNANSWERED.with(|u| u.set(true));

  let (tx_a, rx_a) = std::sync::mpsc::channel();
  let driver_a = slates_rt::futures::spawn(async move {
    let idle = super::encode_within(id, super::FETCH_WAIT_NS).await;
    let _ = tx_a.send(idle);
  })
  .expect("spawn driver_a");
  wait_until_active_and_claimed(id).await;

  let (tx_b, rx_b) = std::sync::mpsc::channel();
  let driver_b = slates_rt::futures::spawn(async move {
    let idle = super::encode_within(id, super::FETCH_WAIT_NS).await;
    let _ = tx_b.send(idle);
  })
  .expect("spawn driver_b");

  assert_eq!(
    slates_rt::futures::join(driver_a).await,
    Ok(slates_rt::Outcome::Completed)
  );
  assert_eq!(
    slates_rt::futures::join(driver_b).await,
    Ok(slates_rt::Outcome::Completed)
  );
  super::super::read_through::TEST_UNANSWERED.with(|u| u.set(false));
  super::super::read_through::TEST_PATIENCE_NS.with(|p| p.set(0));

  let a_idle = rx_a.recv().expect("driver_a");
  let b_idle = rx_b.recv().expect("driver_b");
  let (refused, pending, unencoded) = crate::state::with_state(|state| {
    (
      state.refusals.get(super::REFUSED).copied().unwrap_or(0),
      state.vcs_stores.encodings.pending_waits.contains_key(&id),
      state
        .vcs_stores
        .git_ref(id)
        .and_then(|(_, store)| store.repository.first_unencoded()),
    )
  })
  .unwrap();
  assert!(
    !a_idle && !b_idle && refused == 0 && pending && unencoded.is_some(),
    "neither concurrent driver may return falsely idle or trip REFUSED while v1 stays unencoded \
     (a_idle={a_idle}, b_idle={b_idle}, refused={refused}, pending={pending}, unencoded={unencoded:?})"
  );

  let idle_3 = super::encode_within(id, super::FETCH_WAIT_NS).await;
  let (encoded_3, refused_3, unencoded_3) = crate::state::with_state(|state| {
    (
      state.refusals.get(super::ENCODED).copied().unwrap_or(0),
      state.refusals.get(super::REFUSED).copied().unwrap_or(0),
      state
        .vcs_stores
        .git_ref(id)
        .and_then(|(_, store)| store.repository.first_unencoded()),
    )
  })
  .unwrap();
  assert_eq!(
    (idle_3, encoded_3, refused_3, unencoded_3),
    (true, 2, 0, None)
  );
}

/// A-943 (`rt-git-waiting`, §4.17.2): proves `await_waited` retries `brought_back_own` once on
/// `BringOutcome::Unavailable` and keeps `pending_waits` synchronized with `ActiveEncoding` on
/// both 1st and 2nd failure so neither a subsequent healthy fetch nor a concurrent sibling trips
/// `Encoding::stopped_at` / `REFUSED` or returns falsely idle.
#[test]
fn t_rt_git_encode_unavailable_retries_once_and_does_not_poison_active_encoding() {
  let (_store, daemon_a) = crate::test_store::audit_daemon_stored();
  let id_a = seed_two_pack_walk_wait(&daemon_a, "b1-transient-unavail");
  let patience = std::time::Duration::from_secs(ENCODE_TASK_PATIENCE_SECS);
  crate::test_store::run_on_first(
    &daemon_a,
    move || assert_transient_unavailable_recovers(id_a),
    patience,
  );
  daemon_a.stop();

  let (_store, daemon_b) = crate::test_store::audit_daemon_stored();
  let id_b = seed_two_pack_walk_wait(&daemon_b, "b1-concurrent-unavail");
  crate::test_store::run_on_first(
    &daemon_b,
    move || assert_concurrent_unavailable_preserves_wait(id_b),
    patience,
  );
  daemon_b.stop();
}

/// Tightens shard budget hold on `state` so admittable room is `3.5 * window` (enough for 1
/// resident derivation window plus a fall-through 1-window `ActiveEncoding` turn, while strictly
/// refusing >= 3 leaked simultaneous pins via `can_retain_unit_pin`'s 1-window headroom floor),
/// returning the previous hold value for restoration.
fn tighten_room_to_three_and_half_windows(
  state: &mut crate::state::ShardState,
  window: usize,
) -> u64 {
  let saved_hold = state.store.budget.hold();
  let room_now = super::super::admittable_room(state).bytes();
  let window_u64 = u64::try_from(window).unwrap();
  let target_room = window_u64.saturating_mul(3).saturating_add(window_u64 / 2);
  let tighten = room_now.saturating_sub(target_room);
  state
    .store
    .budget
    .set_hold(saved_hold.saturating_add(tighten));
  saved_hold
}

/// Seeds `id` with a paused `ActiveEncoding` (0 pins) plus `MID_ENCODE_DERIVE_PUSHES` single-window
/// unwalked evicted pushes under tight 3.5-window shard headroom and zero `read_backs` bound.
fn seed_paused_encoding_with_unwalked_pushes(
  state: &mut crate::state::ShardState,
  id: slates_db::catalog::RepositoryId,
) -> (slates_store::owner::StoreHandle, u64, Vec<(u64, Vec<u8>)>) {
  let window = state.vcs_stores.content().expect("content store").window();
  let (c0, objs_0) = commit_with_blob_before_tree(MID_ENCODE_DERIVE_SEED ^ 0x1111, window, None);
  let pack_0 = commit_and_derive_on_shard(state, id, c0, &objs_0);
  evict_tail_windows_with_zero_bound(state, id, &[&pack_0.1], window);
  let mut paused_waited = None;
  for _ in 0..MAX_TURNS_TO_WAIT {
    match turn(state, id) {
      Turned::More => {}
      Turned::Waiting(waited) => {
        paused_waited = Some(waited);
        break;
      }
      other => panic!("expected Turned::Waiting to pause ActiveEncoding, got {other:?}"),
    }
  }
  let w0 = paused_waited.expect("ActiveEncoding paused on pack_0 window 1");
  restore_on_shard(state, std::slice::from_ref(&pack_0), w0);
  assert_eq!(
    state
      .vcs_stores
      .encodings
      .active
      .get(&id)
      .unwrap()
      .pins
      .len(),
    0,
    "non-vacuity: ActiveEncoding begins paused with 0 pins"
  );

  let blob_len = window.saturating_sub(window / SINGLE_WINDOW_MARGIN_DIVISOR);
  let mut extra = Vec::new();
  for idx in 1..=MID_ENCODE_DERIVE_PUSHES {
    let body = encode_incompressible_bytes(MID_ENCODE_DERIVE_SEED ^ idx, blob_len);
    let (head, objs) = commit_with_blob(&format!("v{idx}.bin"), &body, None);
    let pack = commit_and_evict_pack(state, id, WAIT_TEST_GREEN + idx, head, &objs);
    assert_eq!(
      pack.1.chunks(window).count(),
      1,
      "non-vacuity: each pushed pack fits in strictly 1 window"
    );
    extra.push((MID_ENCODE_DERIVE_SEQ_BASE + idx, pack.1));
  }
  enforce_zero_read_back_bound(state, id);
  let saved_hold = tighten_room_to_three_and_half_windows(state, window);
  (state.vcs_disk.clone().expect("vcs disk"), saved_hold, extra)
}

/// Builds a single root commit with `COLD_DERIVE_SUBTREES` subdirectories separated by near-window
/// incompressible blobs (`[Commit, RootTree, Blob_0, Tree_0, ...]`) so each subtree sits in its
/// own distinct pack window within a single unwalked version.
fn commit_with_subtrees_across_windows(
  window: usize,
) -> (
  slates_git::object_name::ObjectId,
  Vec<(slates_git::object_name::Kind, Vec<u8>)>,
) {
  use slates_git::object_name::{Kind, ObjectFormat, name_of};

  let blob_len = window.saturating_sub(window / SINGLE_WINDOW_MARGIN_DIVISOR);
  let mut subtrees = Vec::with_capacity(COLD_DERIVE_SUBTREES);
  let mut root_tree = Vec::new();
  for index in 0..COLD_DERIVE_SUBTREES {
    let seed = MID_ENCODE_DERIVE_SEED ^ 0x5555 ^ u64::try_from(index).unwrap();
    let body = encode_incompressible_bytes(seed, blob_len);
    let blob_id = name_of(ObjectFormat::Sha1, Kind::Blob, &body).unwrap();
    let mut subtree = Vec::new();
    subtree.extend_from_slice(b"100644 f.bin\0");
    subtree.extend_from_slice(blob_id.as_bytes());
    let subtree_id = name_of(ObjectFormat::Sha1, Kind::Tree, &subtree).unwrap();
    root_tree.extend_from_slice(format!("40000 d{index:02}\0").as_bytes());
    root_tree.extend_from_slice(subtree_id.as_bytes());
    subtrees.push((body, subtree));
  }
  let root_id = name_of(ObjectFormat::Sha1, Kind::Tree, &root_tree).unwrap();
  let commit = format!(
    "tree {root_id}\n\
     author A <a@example.com> 1700000000 +0000\n\
     committer A <a@example.com> 1700000000 +0000\n\n\
     subtrees\n"
  )
  .into_bytes();
  let commit_id = name_of(ObjectFormat::Sha1, Kind::Commit, &commit).unwrap();
  let mut objects = Vec::with_capacity(2 + COLD_DERIVE_SUBTREES * 2);
  objects.push((Kind::Commit, commit));
  objects.push((Kind::Tree, root_tree));
  for (body, subtree) in subtrees {
    objects.push((Kind::Blob, body));
    objects.push((Kind::Tree, subtree));
  }
  (commit_id, objects)
}

/// Drives `git_encode`'s `claimed_turn` + `await_waited` loop until `id` has no derivations due,
/// returning `true` when derivation completed cleanly without stopping on a refusal.
async fn drive_encode_until_derived(id: slates_db::catalog::RepositoryId) -> bool {
  let mut last_failed = None;
  loop {
    let due = crate::state::with_state(|state| {
      state
        .vcs_stores
        .git_ref(id)
        .is_some_and(|(_, store)| store.repository.derivations_due())
    })
    .unwrap_or(false);
    if !due {
      return true;
    }
    match crate::state::with_state_counted(|state| super::claimed_turn(state, id)) {
      Some(super::ClaimedTurn::More) => {
        last_failed = None;
        slates_rt::futures::yield_now().await;
      }
      Some(super::ClaimedTurn::Waiting(waited, claim)) => {
        if !super::await_waited(id, waited, claim, &mut last_failed).await {
          return false;
        }
      }
      Some(super::ClaimedTurn::Claimed) => super::wait_for_claim(id).await,
      Some(super::ClaimedTurn::Idle) | None => return false,
    }
  }
}

/// Observable counts after driving `git_encode` through derivation under a tightened shard hold
/// and then completing `encode_within` after restoring `saved_hold`.
struct DeriveEncodeOutcome {
  derived_ok: bool,
  derived: u64,
  refused_during_derive: u64,
  evicted_during_derive: u64,
  pre_pins_left: bool,
  finished: bool,
  encoded: u64,
  refused_total: u64,
  first_unencoded: Option<(u64, usize)>,
}

/// Drives derivation to completion under the caller's tightened hold, snapshots derivation
/// metrics, restores `saved_hold`, and finishes `encode_within`.
async fn derive_under_hold_then_encode(
  id: slates_db::catalog::RepositoryId,
  saved_hold: u64,
) -> DeriveEncodeOutcome {
  let derived_ok = drive_encode_until_derived(id).await;
  let (derived, refused_during_derive, evicted_during_derive, pre_pins_left) =
    crate::state::with_state(|state| {
      let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
      state.store.budget.set_hold(saved_hold);
      (
        count(super::super::git_derive::DERIVED),
        count(super::REFUSED),
        count(crate::vcs_share::read_backs::LET_GO),
        state.vcs_stores.encodings.pre_pins.contains_key(&id),
      )
    })
    .unwrap();
  let finished = super::encode_within(id, super::FETCH_WAIT_NS).await;
  let (encoded, refused_total, first_unencoded) = crate::state::with_state(|state| {
    let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
    (
      count(super::ENCODED),
      count(super::REFUSED),
      state
        .vcs_stores
        .git_ref(id)
        .and_then(|(_, store)| store.repository.first_unencoded()),
    )
  })
  .unwrap();
  DeriveEncodeOutcome {
    derived_ok,
    derived,
    refused_during_derive,
    evicted_during_derive,
    pre_pins_left,
    finished,
    encoded,
    refused_total,
    first_unencoded,
  }
}

/// Verifies a single cold multi-window derivation (`COLD_DERIVE_SUBTREES` subtrees in distinct
/// windows) clears `PrePins` per unit via `Deriving::progress_epoch` before `DERIVED` increments,
/// allowing `read_backs` eviction under 3.5-window shard headroom with `REFUSED == 0`.
fn assert_single_version_cold_derive_clears_pins_per_unit() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let id = crate::git_push::tests::git_repository_on(&daemon, "b2-derive-per-unit-epoch");
  let (disk, saved_hold, pack_bytes) = crate::daemon::observe_first(&daemon, move |state| {
    let window = state.vcs_stores.content().expect("content store").window();
    let (head, objs) = commit_with_subtrees_across_windows(window);
    let pack = commit_and_evict_pack(state, id, WAIT_TEST_GREEN, head, &objs);
    assert!(
      pack.1.chunks(window).count() >= COLD_DERIVE_SUBTREES,
      "non-vacuity: multi-subtree pack must span >= {COLD_DERIVE_SUBTREES} windows"
    );
    enforce_zero_read_back_bound(state, id);
    let saved_hold = tighten_room_to_three_and_half_windows(state, window);
    (
      state.vcs_disk.clone().expect("vcs disk"),
      saved_hold,
      pack.1,
    )
  });
  land_pack_payload(disk, COLD_DERIVE_SUBTREE_SEQ, pack_bytes);

  let patience = std::time::Duration::from_secs(ENCODE_TASK_PATIENCE_SECS);
  let out = crate::test_store::run_on_first(
    &daemon,
    move || derive_under_hold_then_encode(id, saved_hold),
    patience,
  );
  daemon.stop();
  assert_eq!(
    (
      out.derived_ok,
      out.derived,
      out.refused_during_derive,
      out.pre_pins_left,
      out.finished,
      out.encoded,
      out.refused_total,
      out.first_unencoded,
    ),
    (true, 1, 0, false, true, 1, 0, None),
    "cold multi-window derivation must clear PrePins per unit via Deriving::progress_epoch"
  );
  assert!(
    out.evicted_during_derive > 0,
    "per-unit PrePins clearing during cold derivation must allow read_backs eviction (evicted={})",
    out.evicted_during_derive
  );
}

/// A-943 (`rt-git-waiting`, §4.17.2): proves (a) concurrent pushes landing unwalked versions while
/// an `ActiveEncoding` is paused route `git_derive` read pins to `Encodings::pre_pins` (checked
/// ahead of `ActiveEncoding` in `pin_target`) and clear them on `DERIVED` / `progress_epoch`,
/// allowing `read_backs` eviction (`evicted > 0`) without `REFUSED`, and (b) a single cold
/// multi-window derivation clears `PrePins` per completed unit via `Deriving::progress_epoch`.
#[test]
fn t_rt_git_encode_mid_encoding_derive_routes_to_pre_pins_and_clears_per_unit() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let id = crate::git_push::tests::git_repository_on(&daemon, "b2-derive-mid-encoding");
  let (disk, saved_hold, extra_packs) = crate::daemon::observe_first(&daemon, move |state| {
    seed_paused_encoding_with_unwalked_pushes(state, id)
  });
  for (seq, bytes) in extra_packs {
    land_pack_payload(disk.clone(), seq, bytes);
  }

  let patience = std::time::Duration::from_secs(ENCODE_TASK_PATIENCE_SECS);
  let out = crate::test_store::run_on_first(
    &daemon,
    move || derive_under_hold_then_encode(id, saved_hold),
    patience,
  );
  daemon.stop();
  assert_eq!(
    (
      out.derived_ok,
      out.refused_during_derive,
      out.pre_pins_left,
      out.finished,
      out.refused_total,
      out.first_unencoded,
    ),
    (true, 0, false, true, 0, None),
    "mid-encoding derivations must route pins to PrePins and clear on progress without REFUSED \
     (derived={}, encoded={}, evicted={})",
    out.derived,
    out.encoded,
    out.evicted_during_derive
  );
  assert!(
    out.evicted_during_derive > 0,
    "completed derivation windows must be evicted by read_backs (evicted={})",
    out.evicted_during_derive
  );
  assert!(
    out.derived >= MID_ENCODE_DERIVE_PUSHES && out.encoded > MID_ENCODE_DERIVE_PUSHES,
    "non-vacuity: derived={}, encoded={}",
    out.derived,
    out.encoded
  );

  assert_single_version_cold_derive_clears_pins_per_unit();
}

/// Builds a commit ordered `[Commit, Tree, Blob]` so `Commit` and `Tree` live in window 0 while a
/// 2-window incompressible `Blob` spans windows 0, 1, and 2 (forcing one uncompleted encode unit
/// to pin window 1 before pausing on window 2).
fn commit_with_metadata_before_multi_window_blob(
  seed: u64,
  window: usize,
) -> (
  slates_git::object_name::ObjectId,
  Vec<(slates_git::object_name::Kind, Vec<u8>)>,
) {
  use slates_git::object_name::{Kind, ObjectFormat, name_of};

  let body = encode_incompressible_bytes(seed, window * LONE_CANCEL_BLOB_WINDOWS);
  let blob_id = name_of(ObjectFormat::Sha1, Kind::Blob, &body).unwrap();
  let mut tree = Vec::new();
  tree.extend_from_slice(b"100644 multi.bin\0");
  tree.extend_from_slice(blob_id.as_bytes());
  let tree_id = name_of(ObjectFormat::Sha1, Kind::Tree, &tree).unwrap();
  let commit = format!(
    "tree {tree_id}\n\
     author A <a@example.com> 1700000000 +0000\n\
     committer A <a@example.com> 1700000000 +0000\n\n\
     multi\n"
  )
  .into_bytes();
  let commit_id = name_of(ObjectFormat::Sha1, Kind::Commit, &commit).unwrap();
  (
    commit_id,
    vec![
      (Kind::Commit, commit),
      (Kind::Tree, tree),
      (Kind::Blob, body),
    ],
  )
}

/// Verifies cancelling a lone `encode_within` task mid-`await_waited` (`fetches_live == 0`, no
/// `behind`, 0 parked siblings) triggers `give_back_idle` in `EncodeWaitGuard::drop` so zero
/// `ActiveEncoding` entries or `READ_PINS` linger while idle.
async fn assert_lone_cancel_releases_all_pins(
  id: slates_db::catalog::RepositoryId,
  window_1: slates_vcs::ContentId,
  window_2: slates_vcs::ContentId,
) {
  let (w1, claim_1) =
    crate::state::with_state(|state| drive_claimed_turn_until_waiting(state, id)).unwrap();
  let mut last_failed = None;
  assert!(super::await_waited(id, w1, claim_1, &mut last_failed).await);
  let pinned_before = crate::state::with_state(|state| {
    (
      state.vcs_stores.encodings.active.contains_key(&id),
      super::super::named_objects::read_pinned(&window_1),
    )
  })
  .unwrap();
  assert_eq!(
    pinned_before,
    (true, true),
    "non-vacuity: window 1 must be pinned on ActiveEncoding before pausing on window 2"
  );

  super::super::read_through::TEST_UNANSWERED.with(|u| u.set(true));
  let driver = slates_rt::futures::spawn(async move {
    let _ = super::encode_within(id, super::FETCH_WAIT_NS).await;
  })
  .expect("spawn lone driver");
  wait_until_active_and_claimed(id).await;
  let before_cancel = crate::state::with_state(|state| {
    (
      crate::vcs_share::fetches_live(id),
      state.vcs_stores.encodings.behind.contains(&id),
      state
        .vcs_stores
        .encodings
        .claimed
        .get(&id)
        .map(|entry| entry.waiters.len()),
      super::super::named_objects::read_pinned(&window_1),
    )
  })
  .unwrap();
  assert_eq!(
    before_cancel,
    (0, false, Some(0), true),
    "non-vacuity: lone driver holds claimed on window 2 while window 1 is pinned"
  );

  slates_rt::futures::cancel(driver).expect("cancel lone driver");
  let _ = slates_rt::futures::join(driver).await;
  super::super::read_through::TEST_UNANSWERED.with(|u| u.set(false));

  let after_cancel = crate::state::with_state(|state| {
    (
      state.vcs_stores.encodings.active.contains_key(&id),
      state.vcs_stores.encodings.pending_waits.contains_key(&id),
      state.vcs_stores.encodings.claimed.contains_key(&id),
      super::super::named_objects::read_pinned(&window_1),
      super::super::named_objects::read_pinned(&window_2),
    )
  })
  .unwrap();
  assert_eq!(
    after_cancel,
    (false, false, false, false, false),
    "cancelling a lone idle encode_within must invoke give_back_idle and leave zero READ_PINS"
  );
}

/// Verifies dropping the last `GitGeneration` does not destroy an overlapping foreground task's
/// `ActiveEncoding` while `Encodings::claimed` is held (`claim_under_way`).
async fn assert_generation_drop_respects_active_claim(id: slates_db::catalog::RepositoryId) {
  let held = crate::state::with_state(|state| {
    super::super::upload::hold_in(state, id, &crate::git_push::tests::owner())
  })
  .flatten()
  .expect("hold GitGeneration");
  let (waited, claim) =
    crate::state::with_state(|state| drive_claimed_turn_until_waiting(state, id)).unwrap();
  assert_eq!(crate::vcs_share::fetches_live(id), 1);

  drop(held);

  let after_drop = crate::state::with_state(|state| {
    (
      crate::vcs_share::fetches_live(id),
      state.vcs_stores.encodings.active.contains_key(&id),
      state.vcs_stores.encodings.claimed.contains_key(&id),
    )
  })
  .unwrap();
  assert_eq!(
    after_drop,
    (0, true, true),
    "GitGeneration::drop must not destroy ActiveEncoding while another foreground task holds claimed"
  );

  let encoded_before =
    crate::state::with_state(|state| state.refusals.get(super::ENCODED).copied().unwrap_or(0))
      .unwrap();
  let mut last_failed = None;
  assert!(super::await_waited(id, waited, claim, &mut last_failed).await);
  assert!(super::encode_within(id, super::FETCH_WAIT_NS).await);
  let (encoded, refused, unencoded) = crate::state::with_state(|state| {
    (
      state.refusals.get(super::ENCODED).copied().unwrap_or(0),
      state.refusals.get(super::REFUSED).copied().unwrap_or(0),
      state
        .vcs_stores
        .git_ref(id)
        .and_then(|(_, store)| store.repository.first_unencoded()),
    )
  })
  .unwrap();
  assert_eq!((encoded, refused, unencoded), (encoded_before + 1, 0, None));
}

/// A-943 (`rt-git-waiting`, §4.17.2): proves (a) cancelling a lone `encode_within` mid-`await_waited`
/// with `fetches_live == 0`, no `behind`, and 0 parked siblings invokes `give_back_idle` leaving
/// zero `READ_PINS`, and (b) `GitGeneration::drop` preserves `ActiveEncoding` while an overlapping
/// foreground task holds `Encodings::claimed`.
#[test]
fn t_rt_git_encode_lone_cancel_gives_back_idle_and_generation_drop_respects_claim() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let id_cancel = crate::git_push::tests::git_repository_on(&daemon, "lone-cancel-idle");
  let (disk, pack_bytes, window_1, window_2) =
    crate::daemon::observe_first(&daemon, move |state| {
      let window = state.vcs_stores.content().expect("content store").window();
      let (head, objects) = commit_with_metadata_before_multi_window_blob(LONE_CANCEL_SEED, window);
      let pack = commit_and_derive_on_shard(state, id_cancel, head, &objects);
      let ids: Vec<slates_vcs::ContentId> = pack
        .1
        .chunks(window)
        .map(slates_vcs::ContentId::of)
        .collect();
      assert!(
        ids.len() >= 3,
        "non-vacuity: lone-cancel pack must span at least 3 windows, got {}",
        ids.len()
      );
      evict_tail_windows_with_zero_bound(state, id_cancel, &[&pack.1], window);
      (
        state.vcs_disk.clone().expect("vcs disk"),
        pack.1,
        ids.get(1).copied().expect("window 1"),
        ids.get(2).copied().expect("window 2"),
      )
    });
  land_pack_payload(disk, LONE_CANCEL_PACK_SEQ, pack_bytes);

  let id_gen = seed_two_pack_walk_wait(&daemon, "gen-drop-respects-claim");
  let patience = std::time::Duration::from_secs(ENCODE_TASK_PATIENCE_SECS);
  crate::test_store::run_on_first(
    &daemon,
    move || async move {
      assert_lone_cancel_releases_all_pins(id_cancel, window_1, window_2).await;
      assert_generation_drop_respects_active_claim(id_gen).await;
    },
    patience,
  );
  daemon.stop();
}
