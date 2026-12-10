//! A-654 part 2's tests (§4.17.2 "A push"; the driver's module docs): stock git 2.50.1's pushes, captured by
//! `crates/git/fixtures/push/make-push-fixtures.sh`, driven through the driver on the owner shard in the order the
//! script pushed them, the advertisement and the report held to git's bytes and each ref's green to the tree its commit
//! names; the repository's policy hiding a ref and refusing changes in git's words; a configured hook refusing every
//! command, typed; and a push with `atomic` all or none, and without it a ref at a time.

use slates_db::HostId;
use slates_db::catalog::{Principal, RepositoryId};
use slates_git::object_name::{ObjectFormat, ObjectId};
use slates_git::pktline::{self, Packet};
use slates_git::receive::{
  ATOMIC_FAILURE, ATOMIC_TRANSACTION_FAILED, Advertised, Declined, FAILED_TO_UPDATE, HIDDEN_DELETE,
  Outcome, REFNAME_CONFLICT, Received, protected, write_advertisement,
};
use slates_ipc::protocol::{
  HookConfig, HookPointName, ObjectFormat as WireFormat, PolicyEffect, PolicyNames, PolicyRight,
  PolicyRule, PolicyWho, ReplyBody, RequestBody, VcsTool,
};

use super::{AGENT, Answering, HOOK_NOT_RUN, ROOT_UNPUBLISHED, ReceivePack, Unpresented};
use crate::state::ShardState;
use crate::verbs::dispatch;
use std::collections::BTreeMap;

/// Shape: the bytes an edge hands the driver at a time: fewer than any request holds and no multiple of a packet's
/// length, so every push arrives over several calls and some packet across two.
const PIECE: usize = 97;

/// Format: the capabilities stock git 2.50.1 sends on a push's first command (the fixtures' requests).
const CAPABILITIES: &[u8] =
  b" report-status-v2 side-band-64k quiet object-format=sha1 agent=git/2.50.1-Darwin";

/// Format: the same with `atomic`, where stock git puts it (the atomic fixture's request).
const ATOMIC: &[u8] =
  b" report-status-v2 side-band-64k quiet atomic object-format=sha1 agent=git/2.50.1-Darwin";

/// Format: what the captured server advertised (`receive.advertisePushOptions`, stock git's agent): what each of its
/// answers begins with.
const CAPTURED: Advertised<'static> = Advertised {
  format: ObjectFormat::Sha1,
  atomic: true,
  ofs_delta: true,
  push_options: true,
  session_id: None,
  agent: b"git/2.50.1-Darwin",
};

/// Format: what this server advertises (the driver's module docs): no push options, its own agent.
const OURS: Advertised<'static> = Advertised {
  format: ObjectFormat::Sha1,
  atomic: true,
  ofs_delta: true,
  push_options: false,
  session_id: None,
  agent: AGENT,
};

/// Format: the commit the fixtures' `create` made `main`, the first of their history.
const FIRST: &str = "b1fac94f2ed5e3cb5850e4b5f89d23fce635601e";

/// Format: the commit `update` moved `main` to, which `copy` and the tag name.
const SECOND: &str = "57f7449d19792b7c799cad411f2de98e9fcc3483";

/// Format: the annotated tag `tag` pushed as `refs/tags/v1`.
const TAG: &str = "acb17d37d8aba173348f74c9de46dd673b50ff72";

/// Format: the lines of the fixtures' text (the script's `seq 1 200`).
const TEXT_LINES: u32 = 200;

/// Format: the line the script's second commit rewrites (`s/^line 100 of/line one hundred of/`).
const REWRITTEN_LINE: u32 = 100;

/// Format: an empty pack's bytes, its twelve-byte header and its twenty-byte SHA-1 trailer.
const EMPTY_PACK: usize = 32;

// ---------------------------------------------------------------------------------------------------------------------
// Stock git's pushes.

/// One push stock git 2.50.1 made to stock `git receive-pack`, captured by the fixtures' script.
pub(crate) struct Scenario {
  /// Its name in the script.
  pub(crate) name: &'static str,
  /// What `git push` sent: its commands, then its pack.
  pub(crate) request: &'static [u8],
  /// What `git receive-pack` answered: its advertisement, then its report.
  pub(crate) response: &'static [u8],
  /// The server's refs before the push, `id SP name` a line.
  pub(crate) before: &'static str,
}

/// Includes a scenario's request, response and refs before it.
macro_rules! scenario {
  ($name:literal) => {
    Scenario {
      name: $name,
      request: include_bytes!(concat!(
        "../../../git/fixtures/push/",
        $name,
        ".request.bin"
      )),
      response: include_bytes!(concat!(
        "../../../git/fixtures/push/",
        $name,
        ".response.bin"
      )),
      before: include_str!(concat!(
        "../../../git/fixtures/push/",
        $name,
        ".before.refs"
      )),
    }
  };
}

/// The pushes that move refs, in the script's order, each with the refs the server held after it (the next push's
/// before): `main` created, fast-forwarded by a thin pack, an annotated tag, a branch at a commit held (an empty pack),
/// a branch at a new commit, that branch deleted.
pub(crate) fn chain() -> [(Scenario, &'static str); 6] {
  [
    (
      scenario!("create"),
      include_str!("../../../git/fixtures/push/update.before.refs"),
    ),
    (
      scenario!("update"),
      include_str!("../../../git/fixtures/push/tag.before.refs"),
    ),
    (
      scenario!("tag"),
      include_str!("../../../git/fixtures/push/copy.before.refs"),
    ),
    (
      scenario!("copy"),
      include_str!("../../../git/fixtures/push/side.before.refs"),
    ),
    (
      scenario!("side"),
      include_str!("../../../git/fixtures/push/delete.before.refs"),
    ),
    (
      scenario!("delete"),
      include_str!("../../../git/fixtures/push/options.before.refs"),
    ),
  ]
}

/// The refs of `lines`, `id SP name` a line.
fn refs(lines: &str) -> Vec<(ObjectId, Vec<u8>)> {
  lines
    .lines()
    .map(|line| {
      let (id, name) = line.split_once(' ').unwrap();
      (named(id), name.as_bytes().to_vec())
    })
    .collect()
}

/// The advertisement of `lines`' refs as a server advertising `advertised` writes it.
fn advertisement(lines: &str, advertised: &Advertised<'_>) -> Vec<u8> {
  let refs = refs(lines);
  let listed: Vec<(ObjectId, &[u8])> = refs
    .iter()
    .map(|(id, name)| (*id, name.as_slice()))
    .collect();
  let mut out = Vec::new();
  write_advertisement(&listed, advertised, &mut out).unwrap();
  out
}

/// What git answered `scenario` after its advertisement: its report.
pub(crate) fn gits_report(scenario: &Scenario) -> &'static [u8] {
  let advertised = advertisement(scenario.before, &CAPTURED);
  assert!(
    scenario.response.starts_with(&advertised),
    "{}: git's advertisement",
    scenario.name
  );
  &scenario.response[advertised.len()..]
}

/// The object `hex` names, in SHA-1.
fn named(hex: &str) -> ObjectId {
  ObjectId::from_hex(ObjectFormat::Sha1, hex.as_bytes()).unwrap()
}

/// The zero id: a create's old value, a delete's new one.
fn zero() -> ObjectId {
  ObjectId::from_bytes(ObjectFormat::Sha1, &[0; 20]).unwrap()
}

/// A push request of `commands` (old, new, ref), the first carrying `capabilities` as stock git writes them, then
/// `pack`.
fn request(commands: &[(&str, &str, &[u8])], capabilities: &[u8], pack: &[u8]) -> Vec<u8> {
  let mut out = Vec::new();
  for (at, (old, new, name)) in commands.iter().enumerate() {
    let mut line = format!("{} {} ", id_or_zero(old), id_or_zero(new)).into_bytes();
    line.extend_from_slice(name);
    if at == 0 {
      line.push(0);
      line.extend_from_slice(capabilities);
    }
    pktline::write(Packet::Data(&line), &mut out).unwrap();
  }
  pktline::write(Packet::Flush, &mut out).unwrap();
  out.extend_from_slice(pack);
  out
}

/// The id `hex` names, or the zero id for an empty one.
fn id_or_zero(hex: &str) -> ObjectId {
  if hex.is_empty() { zero() } else { named(hex) }
}

/// The empty pack stock git sends with a create at a commit the server holds: the `copy` push's last bytes.
fn empty_pack() -> &'static [u8] {
  let request = scenario!("copy").request;
  &request[request.len() - EMPTY_PACK..]
}

// ---------------------------------------------------------------------------------------------------------------------
// The owner shard.

/// The principal every test pushes as: the repositories' owner.
pub(crate) fn owner() -> Principal {
  Principal::Uid {
    host: HostId(0),
    uid: 1234,
  }
}

/// Makes git repository `name`, SHA-1, its default branch `main`, on `daemon`'s first shard as a client's creation is
/// made, this thread waiting for its record ([`crate::test_store::create_on`]): its id. The shard is never held through
/// the store's commit (docs/bugs/2026-11-24-a-test-creation-held-its-shard-through-the-stores-commit.md).
pub(crate) fn git_repository_on(daemon: &crate::Daemon, name: &str) -> RepositoryId {
  crate::test_store::create_on(
    daemon,
    0,
    &owner(),
    (name, VcsTool::Git, WireFormat::Sha1, "main"),
  )
  .0
}

/// Runs `history` on a stored daemon's first shard ([`crate::test_store::audit_daemon_stored`], its landed packs kept
/// resident by [`crate::test_store::keep_landed`]) with git repositories `names` made first from the
/// test's thread ([`git_repository_on`]), never on the shard: their ids, in `names`' order. The shard is never held
/// through a creation's commit (`test_store::refuse_on_a_shard`: w-hg's guard of 2026-11-25).
pub(crate) fn on_stored_shard_with<T: Send + 'static, const N: usize>(
  names: [&'static str; N],
  history: impl FnOnce(&mut ShardState, [RepositoryId; N]) -> T + Clone + Send + 'static,
) -> T {
  on_stored_shard_configured_with(names, |_| {}, history)
}

/// [`on_stored_shard_with`] with the daemon's configuration changed by `configure` first.
pub(crate) fn on_stored_shard_configured_with<T: Send + 'static, const N: usize>(
  names: [&'static str; N],
  configure: impl FnOnce(&mut crate::DaemonConfig),
  history: impl FnOnce(&mut ShardState, [RepositoryId; N]) -> T + Clone + Send + 'static,
) -> T {
  let (store, daemon) = crate::test_store::audit_daemon_stored_configured(configure);
  crate::test_store::keep_landed(&daemon);
  let made = names.map(|name| git_repository_on(&daemon, name));
  let answer = crate::daemon::observe_first(&daemon, move |state| history(state, made));
  daemon.stop();
  drop(store);
  answer
}

/// Sets repository `name`'s policy whole, from its version `read`: `rules` and `hooks`.
fn set_policy(
  state: &mut ShardState,
  name: &str,
  read: u64,
  (rules, hooks): (Vec<PolicyRule>, Vec<HookConfig>),
) {
  let reply = dispatch(
    state,
    1,
    &owner(),
    RequestBody::SetRepositoryPolicy {
      repository: name.to_owned(),
      read,
      rules,
      hooks,
      hooks_env: Vec::new(),
      signers: Vec::new(),
      hg_publishing: true,
    },
  );
  assert_eq!(reply, ReplyBody::Acknowledged);
}

/// A rule denying everyone `right` on the refs `pattern` covers.
fn deny(right: PolicyRight, pattern: &str) -> PolicyRule {
  PolicyRule {
    names: PolicyNames::Refs,
    pattern: pattern.to_owned(),
    right,
    effect: PolicyEffect::Deny,
    who: PolicyWho::Anyone,
  }
}

/// A `pre-receive` hook running this test binary, which no test runs.
fn pre_receive() -> HookConfig {
  HookConfig {
    point: HookPointName::GitPreReceive,
    name: "pre-receive".to_owned(),
    program: std::env::current_exe()
      .unwrap()
      .to_string_lossy()
      .into_owned(),
  }
}

/// A push by the owner to `repository` started on the shard, advertising, under the daemon's
/// presenter, which shows no hook's view: the advertisement, and the driver.
fn started(state: &mut ShardState, repository: RepositoryId) -> (Vec<u8>, ReceivePack) {
  let mut advertised = Vec::new();
  let push = ReceivePack::start(
    state,
    (&owner(), repository),
    true,
    &mut advertised,
    Unpresented,
  )
  .expect("started");
  (advertised, push)
}

/// How long an awaiting history ([`on_stored_shard_awaited`]) may run on its shard before the test fails
/// ([`crate::test_store::HISTORY_PATIENCE`]).
const HISTORY_PATIENCE: std::time::Duration = crate::test_store::HISTORY_PATIENCE;

/// [`on_stored_shard_with`] for a history that awaits (main 01a20182's order of 2026-11-25, the shard-blocking
/// allow-list): `history` runs as a task on the stored daemon's first shard ([`crate::test_store::run_on_first`]), with
/// git repositories `names` made first from the test's thread, and reads and changes the shard's state between its awaits
/// through [`crate::state::with_state`]; its pushes land on the store by awaiting ([`answered_awaited`]), never holding
/// the shard through the store's commit, as the synchronous driver's `carry_blocking` did (removed with it, 2026-11-25).
pub(crate) fn on_stored_shard_awaited<T, F, const N: usize>(
  names: [&'static str; N],
  history: impl FnOnce([RepositoryId; N]) -> F + Clone + Send + 'static,
) -> T
where
  T: Send + 'static,
  F: std::future::Future<Output = T> + 'static,
{
  on_stored_shard_configured_awaited(names, |_| {}, history)
}

/// [`on_stored_shard_awaited`] with [`configure_release_blake3_floor`] applied so multi-update
/// `NonAtomicBatch` tests stay deterministic across unoptimized `-O0` debug builds.
fn on_batch_update_shard_awaited<T, F, const N: usize>(
  names: [&'static str; N],
  history: impl FnOnce([RepositoryId; N]) -> F + Clone + Send + 'static,
) -> T
where
  T: Send + 'static,
  F: std::future::Future<Output = T> + 'static,
{
  on_stored_shard_configured_awaited(names, configure_release_blake3_floor, history)
}

/// [`on_stored_shard_awaited`] with the daemon's configuration changed by `configure` first.
pub(crate) fn on_stored_shard_configured_awaited<T, F, const N: usize>(
  names: [&'static str; N],
  configure: impl FnOnce(&mut crate::DaemonConfig),
  history: impl FnOnce([RepositoryId; N]) -> F + Clone + Send + 'static,
) -> T
where
  T: Send + 'static,
  F: std::future::Future<Output = T> + 'static,
{
  let (store, daemon) = crate::test_store::audit_daemon_stored_configured(configure);
  crate::test_store::keep_landed(&daemon);
  let made = names.map(|name| git_repository_on(&daemon, name));
  let answer = crate::test_store::run_on_first(&daemon, move || history(made), HISTORY_PATIENCE);
  daemon.stop();
  drop(store);
  answer
}

/// [`on_stored_shard_awaited`] for a history that wants the repository's root green too: `asked` made first from the
/// test's thread (`test_store::create_on`), then `history` run as a task of the shard with its id and green.
pub(crate) fn on_stored_shard_made_awaited<T, F>(
  asked: crate::test_store::Asked<'static>,
  history: impl FnOnce((RepositoryId, slates_db::catalog::VolumeId)) -> F + Clone + Send + 'static,
) -> T
where
  T: Send + 'static,
  F: std::future::Future<Output = T> + 'static,
{
  let (store, daemon) = crate::test_store::audit_daemon_stored();
  crate::test_store::keep_landed(&daemon);
  let made = crate::test_store::create_on(&daemon, 0, &owner(), asked);
  let answer = crate::test_store::run_on_first(&daemon, move || history(made), HISTORY_PATIENCE);
  daemon.stop();
  drop(store);
  answer
}

/// The shard's state for `f`, in an awaiting history ([`on_stored_shard_awaited`]).
pub(crate) fn on_state<T>(f: impl FnOnce(&mut ShardState) -> T) -> T {
  crate::state::with_state(f).expect("the shard's state")
}

/// A push driven as an edge's task drives it: `request` a piece at a time, then its end, then its answer a step at a
/// time, yielding after each turn and carrying what the push asks off the step ([`carry_awaited`]): what the driver
/// wrote, and what it received.
pub(crate) async fn answered_awaited(
  push: &mut ReceivePack,
  request: &[u8],
) -> (Vec<u8>, Received) {
  for piece in request.chunks(PIECE) {
    on_state(|state| push.input(state, piece)).expect("taken");
  }
  on_state(|state| push.end(state)).expect("ended");
  let mut answer = Vec::new();
  loop {
    match on_state(|state| push.answer_step(state, &mut answer)).expect("answered") {
      Answering::Answered(received) => return (answer, *received),
      Answering::Turned => {
        slates_rt::futures::yield_now().await;
        carry_awaited(push).await.expect("carried");
      }
      #[cfg(unix)]
      step @ Answering::Hook(_) => panic!("no hook runs where no view is shown: {step:?}"),
    }
  }
}

/// Drops `push` where the shard's state is lent, as a synchronous step drops it ([`pushed_awaited`]).
pub(crate) fn dropped_in_a_step(push: ReceivePack) {
  on_state(|_| drop(push));
}

/// `request` pushed to `repository` by its owner from a task of its shard ([`answered_awaited`]). The push is dropped
/// where the shard's state is lent, as a synchronous step dropped it, so what a push's end starts
/// through the state (a derivation behind it, its owed let-gos) is not started: a test that measures a derivation
/// drives it itself.
pub(crate) async fn pushed_awaited(repository: RepositoryId, request: &[u8]) -> Received {
  let (_, mut push) = on_state(|state| started(state, repository));
  let (_, received) = answered_awaited(&mut push, request).await;
  dropped_in_a_step(push);
  received
}

/// `request` pushed to `repository` by its owner from a task of `daemon`'s first shard ([`pushed_awaited`]), the test's
/// thread waiting for its answer: what was received.
pub(crate) fn pushed_on(
  daemon: &crate::Daemon,
  repository: RepositoryId,
  request: &[u8],
) -> Received {
  let request = request.to_vec();
  crate::test_store::run_on_first(
    daemon,
    move || async move { pushed_awaited(repository, &request).await },
    HISTORY_PATIENCE,
  )
}

/// The fixtures' scenarios `names` pushed from a task of `daemon`'s first shard
/// ([`pushed_from_the_fixtures_awaited`]), the test's thread waiting for it.
pub(crate) fn pushed_from_the_fixtures_on(
  daemon: &crate::Daemon,
  repository: RepositoryId,
  names: &'static [&'static str],
) {
  crate::test_store::run_on_first(
    daemon,
    move || async move { pushed_from_the_fixtures_awaited(repository, names).await },
    HISTORY_PATIENCE,
  );
}

/// Pushes the fixtures' scenarios `names` in order to `repository` ([`pushed_awaited`]), each answered `ok`.
pub(crate) async fn pushed_from_the_fixtures_awaited(repository: RepositoryId, names: &[&str]) {
  let mut taken = Vec::new();
  for (scenario, _) in chain() {
    if names.contains(&scenario.name) {
      let received = pushed_awaited(repository, scenario.request).await;
      assert!(
        reasons(&received).iter().all(|reason| reason == b"ok"),
        "{}: {:?}",
        scenario.name,
        received.outcomes
      );
      taken.push(scenario.name);
    }
  }
  assert_eq!(taken, names);
}

/// Each command's outcome in a report's words: `ok`, or the reason it was refused.
fn reasons(received: &Received) -> Vec<Vec<u8>> {
  received
    .outcomes
    .iter()
    .map(|outcome| match outcome {
      Outcome::Ok(_) => b"ok".to_vec(),
      Outcome::Ng(declined) => declined.reason.clone(),
    })
    .collect()
}

/// The records `repository`'s register holds, one a push appended (A-662).
fn records(state: &ShardState, repository: RepositoryId) -> usize {
  state
    .db
    .partition()
    .repositories()
    .objects(repository)
    .count()
}

/// Whether `repository`'s namespace binds `name`.
fn bound(state: &ShardState, repository: RepositoryId, name: &str) -> bool {
  let repositories = state.db.partition().repositories();
  repositories.branch(repository, name).is_some()
}

/// The files the green `repository`'s branch `name` binds holds, with their bytes: reached through the door, made first
/// if it owes its push (P2).
pub(crate) fn files(
  state: &mut ShardState,
  repository: RepositoryId,
  name: &str,
) -> Vec<(String, Vec<u8>)> {
  let green = state
    .db
    .partition()
    .repositories()
    .branch(repository, name)
    .unwrap();
  crate::green_ready::made_now(state, green);
  let engine = state.greens.get(&green).unwrap();
  engine
    .files_bytes()
    .map(|(path, bytes)| (path, bytes.to_vec()))
    .collect()
}

/// The fixtures' text: line `n` of two hundred, line one hundred rewritten when `rewritten` (the script's `sed`).
pub(crate) fn text(rewritten: bool) -> Vec<u8> {
  (1..=TEXT_LINES)
    .flat_map(|n| {
      let line = if rewritten && n == REWRITTEN_LINE {
        "line one hundred of a text long enough to be stored as a delta\n".to_owned()
      } else {
        format!("line {n} of a text long enough to be stored as a delta\n")
      };
      line.into_bytes()
    })
    .collect()
}

/// Asserts that each of `names` binds a green holding one file, `text`, as the fixtures' second commit names it.
fn assert_hold_the_second_text(state: &mut ShardState, repository: RepositoryId, names: &[&str]) {
  let second = vec![("text".to_owned(), text(true))];
  for name in names {
    assert_eq!(files(state, repository, name), second, "{name}");
  }
}

/// A-654 part 2 (§4.17.2 "A push" items 1 to 7; golden vectors: six pushes stock git 2.50.1 made, captured by
/// `make-push-fixtures.sh`). Do: make a git repository on the owner shard; then, in the script's order, start each
/// push advertising, hand it the request git sent a few bytes at a time, end it and answer it: `main` created in the
/// empty repository, fast-forwarded by a thin pack, an annotated tag, a branch at a commit held (an empty pack), a
/// branch at a new commit, that branch deleted. Expect: each advertisement the refs git's server held then, their ids
/// and names in git's order under this server's capabilities; each answer after it the very bytes `git receive-pack`
/// wrote; then the advertisement of the refs git's server held after the last; `main` at its second version, the first
/// text it was created with and the second the update made, and `main`, `copy` and the tag each holding the second;
/// one record in the register a push.
#[test]
fn t_a654_stock_gits_pushes_are_answered_as_git_answered_and_each_ref_holds_its_tree() {
  on_stored_shard_awaited(["fixtures"], |[repository]| async move {
    let mut after = "";
    for (scenario, next) in chain() {
      let (advertised, mut push) = on_state(|state| started(state, repository));
      let expected = advertisement(scenario.before, &OURS);
      assert_eq!(advertised, expected, "{}: the advertisement", scenario.name);
      let (answer, _) = answered_awaited(&mut push, scenario.request).await;
      assert_eq!(
        answer,
        gits_report(&scenario),
        "{}: the answer",
        scenario.name
      );
      if scenario.name == "create" {
        let first = vec![("text".to_owned(), text(false))];
        assert_eq!(on_state(|state| files(state, repository, "main")), first);
      }
      after = next;
    }
    on_state(|state| {
      let (advertised, _) = started(state, repository);
      assert_eq!(advertised, advertisement(after, &OURS));
      assert_hold_the_second_text(state, repository, &["main", "copy", "refs/tags/v1"]);
      let main = state
        .db
        .partition()
        .repositories()
        .branch(repository, "main");
      assert_eq!(
        main.map(|green| state.db.partition().green_head(green)),
        Some(2)
      );
      assert_eq!(records(state, repository), chain().len());
    });
  });
}

/// A-645 P3 (main's ruling 1): with a `pre-receive` hook configured, `delete` is refused in words naming the root mount
/// before this daemon has published it, and `hook not run` once it has (nothing yet shows the hook's view); each names
/// the hook and records nothing past `held`.
async fn assert_a_configured_hook_refuses(repository: RepositoryId, delete: &[u8], held: usize) {
  let received = pushed_awaited(repository, delete).await;
  assert_eq!(reasons(&received), [ROOT_UNPUBLISHED]);
  assert_first_line_names(&received, b"pre-receive");
  on_state(|state| {
    assert_eq!(records(state, repository), held);
    state.hook_views =
      crate::vcs_store::svn_presenter::HookViews::Given(std::path::PathBuf::from("/slates-root"));
  });
  let received = pushed_awaited(repository, delete).await;
  assert_eq!(reasons(&received), [HOOK_NOT_RUN]);
  assert_first_line_names(&received, b"pre-receive");
  assert_eq!(on_state(|state| records(state, repository)), held);
}

/// A-654 part 2 (§4.17.1 "Policy"; §4.17.2 "Access", "Protected branches, in git's terms" and "Hooks, in git's
/// terms"; A-622). Do: push the fixtures' `create`, `update` and `copy`; then delete `copy` under a policy denying
/// everyone its reading, then its deletion; create `other` at a commit held under a rule denying its submission; delete
/// `copy` with a `pre-receive` hook configured; and with the policy cleared. Expect: `copy` left out of the
/// advertisement while unreadable and its delete refused as git refuses a hidden ref's; `deletion prohibited` with
/// git's band-2 line; the create refused as an update hook refusing it, git's line after slates' naming the rule;
/// `hook not run` naming the hook while one is configured; each refused push recording nothing and `copy` still bound;
/// then the delete applied, one record more.
#[test]
fn t_a654_the_policy_hides_and_refuses_in_gits_words_and_a_configured_hook_refuses_typed() {
  on_stored_shard_awaited(["policy"], |[repository]| async move {
    pushed_from_the_fixtures_awaited(repository, &["create", "update", "copy"]).await;
    let held = on_state(|state| records(state, repository));
    let copy: &[u8] = b"refs/heads/copy";
    let delete = request(&[(SECOND, "", copy)], CAPABILITIES, &[]);
    let (advertised, mut push) = on_state(|state| {
      set_policy(
        state,
        "policy",
        0,
        (vec![deny(PolicyRight::Read, "refs/heads/copy")], Vec::new()),
      );
      started(state, repository)
    });
    let main_alone = format!("{SECOND} refs/heads/main\n");
    assert_eq!(advertised, advertisement(&main_alone, &OURS));
    let (_, received) = answered_awaited(&mut push, &delete).await;
    assert_eq!(reasons(&received), [HIDDEN_DELETE]);
    on_state(|state| {
      set_policy(
        state,
        "policy",
        1,
        (
          vec![deny(PolicyRight::Delete, "refs/heads/copy")],
          Vec::new(),
        ),
      );
    });
    let received = pushed_awaited(repository, &delete).await;
    let prohibited = Outcome::Ng(protected::deletion_prohibited(copy));
    assert_eq!(received.outcomes, [prohibited]);
    let other: &[u8] = b"refs/heads/other";
    let create = request(&[("", SECOND, other)], CAPABILITIES, empty_pack());
    on_state(|state| {
      set_policy(
        state,
        "policy",
        2,
        (
          vec![deny(PolicyRight::Submit, "refs/heads/other")],
          Vec::new(),
        ),
      );
    });
    assert_declined_as_a_hook(&pushed_awaited(repository, &create).await, other, b"rule 0");
    on_state(|state| set_policy(state, "policy", 3, (Vec::new(), vec![pre_receive()])));
    assert_a_configured_hook_refuses(repository, &delete, held).await;
    on_state(|state| {
      assert!(bound(state, repository, "copy") && !bound(state, repository, "other"));
      set_policy(state, "policy", 4, (Vec::new(), Vec::new()));
    });
    assert_eq!(reasons(&pushed_awaited(repository, &delete).await), [b"ok"]);
    on_state(|state| {
      assert!(!bound(state, repository, "copy"));
      assert_eq!(records(state, repository), held + 1);
    });
  });
}

/// Asserts that `received` refused its one command, `name`, as git answers an update hook refusing it (`hook
/// declined`, git's own line), the hook's words slates' and naming `why`.
fn assert_declined_as_a_hook(received: &Received, name: &[u8], why: &[u8]) {
  let [Outcome::Ng(declined)] = received.outcomes.as_slice() else {
    panic!("not one refusal: {:?}", received.outcomes);
  };
  let gits = protected::hook_declined(name, Vec::new());
  assert_eq!(
    (&declined.reason, &declined.message),
    (&gits.reason, &gits.message)
  );
  assert!(
    declined.hook.windows(why.len()).any(|words| words == why),
    "{}",
    String::from_utf8_lossy(&declined.hook)
  );
}

/// Asserts that the first command `received` refused has a band-2 line naming `what` (an atomic push's refusal gives
/// its line once, with its first command).
fn assert_first_line_names(received: &Received, what: &[u8]) {
  let line = received.outcomes.iter().find_map(|outcome| match outcome {
    Outcome::Ng(Declined {
      message: Some(line),
      ..
    }) => Some(line),
    _ => None,
  });
  let line = line.expect("a band-2 line");
  assert!(
    line.windows(what.len()).any(|words| words == what),
    "{}",
    String::from_utf8_lossy(line)
  );
}

/// A-654 part 2 (§4.17.2 "A push" item 7; A-635, A-642). Do: push the fixtures' `create`, `update`, `tag` and `copy`;
/// then, with `atomic`, delete `copy` and the tag, the tag's old value one it never held; make branch `cli` with the
/// CLI's verb at `main`'s version before its first push, which git sees unborn; with `atomic`, delete the tag and create `cli` at a commit held; without
/// `atomic`, delete `copy` and the tag, the tag's old value wrong again; with `atomic`, delete the tag and create
/// `again` at a commit held. Expect: the first refused all or none (`atomic push failure` for `copy`, the tag's
/// `failed to update ref`); the second refused whole at its append (`atomic transaction failed` for both, git's line
/// naming `cli`), the tag still bound; neither recording anything; the third applying `copy`'s delete alone, one record
/// more; the fourth applying both as one entry, one record more, `again` holding the second commit's text.
#[test]
fn t_a654_a_push_with_atomic_is_all_or_none_and_without_it_a_ref_at_a_time() {
  on_stored_shard_awaited(["atomic"], |[repository]| async move {
    pushed_from_the_fixtures_awaited(repository, &["create", "update", "tag", "copy"]).await;
    let held = on_state(|state| records(state, repository));
    let stale = [(SECOND, "", COPY_REF), (FIRST, "", TAG_REF)];
    let received = pushed_awaited(repository, &request(&stale, ATOMIC, &[])).await;
    assert_eq!(reasons(&received), [ATOMIC_FAILURE, FAILED_TO_UPDATE]);
    atomic_refused_whole_at_its_append(repository, held).await;
    let received = pushed_awaited(repository, &request(&stale, CAPABILITIES, &[])).await;
    assert_eq!(reasons(&received), [b"ok".as_slice(), FAILED_TO_UPDATE]);
    on_state(|state| {
      assert_eq!(records(state, repository), held + 1);
      assert!(!bound(state, repository, "copy") && bound(state, repository, "refs/tags/v1"));
    });
    atomic_applied_as_one_entry(repository, held + 1).await;
  });
}

/// Shape: the turns the test yields at most while the shard's task maps a landing: far past the few its quantum needs.
const MAPPING_TURNS: u32 = 10_000;

/// P2 piece 2 (CLAUDE.md §3: a step over user-scaled data is bounded; the landing map, `Repository::bringer_of`). Do:
/// push the fixtures' `create` pack with `atomic`, making `main` and `other` at its commit in one landing. Expect: both
/// `ok`; the landing left to be mapped after its step, then mapped by the shard's task in its own turns (none left
/// unsettled, the store's `landing_mapped` moved), its task's slot given back.
#[test]
fn a_landing_of_several_refs_is_mapped_by_the_shards_task_after_its_step() {
  on_stored_shard_awaited(["settle"], |[repository]| async move {
    let created = scenario!("create").request;
    let pack = &created[created.windows(4).position(|four| four == b"PACK").unwrap()..];
    let both = [
      ("", FIRST, b"refs/heads/main".as_slice()),
      ("", FIRST, b"refs/heads/other".as_slice()),
    ];
    let received = pushed_awaited(repository, &request(&both, ATOMIC, pack)).await;
    assert_eq!(reasons(&received), [b"ok", b"ok"]);
    let settled = |state: &mut ShardState| {
      let store = state.vcs_stores.git_ref(repository).map(|(_, store)| store);
      store.map(|store| {
        (
          store.repository.landings_unsettled(),
          store.repository.counters().landing_mapped,
        )
      })
    };
    let mut turns = 0;
    while on_state(settled).is_some_and(|(unsettled, _)| unsettled) {
      turns += 1;
      assert!(turns < MAPPING_TURNS, "the landing was never mapped");
      slates_rt::futures::yield_now().await;
    }
    let (_, mapped) = on_state(settled).unwrap();
    assert!(mapped > 0, "the task mapped no position");
    assert!(on_state(|state| !state.vcs_stores.settles(repository)));
  });
}

/// P2 piece 3 (CLAUDE.md §3: a step over user-scaled data is bounded; `slates_git::store::Shedding`). Do: push the
/// fixtures' `create`, its objects in its pack. Expect: `ok`; its maps by object given up by its landing and freed by
/// the shard's task after its step (`vcs_store.landed.shed_entries` moved by three entries an object at least: its
/// place, its pack entry and its position; none left queued, the task ended).
#[test]
fn a_landed_pushs_maps_by_object_are_freed_by_the_shards_task_after_its_step() {
  on_stored_shard_awaited(["shed"], |[repository]| async move {
    let created = scenario!("create");
    let received = pushed_awaited(repository, created.request).await;
    assert_eq!(reasons(&received), [b"ok"]);
    let shed = |state: &mut ShardState| {
      let freed = state
        .refusals
        .get(crate::vcs_store::SHED_ENTRIES)
        .copied()
        .unwrap_or(0);
      (state.vcs_stores.sheds(), freed)
    };
    let mut turns = 0;
    while on_state(shed).0 != (0, false) {
      turns += 1;
      assert!(
        turns < MAPPING_TURNS,
        "the landed push's maps were never freed"
      );
      slates_rt::futures::yield_now().await;
    }
    let positions = on_state(|state| {
      state
        .vcs_stores
        .git_ref(repository)
        .map_or(0, |(_, store)| store.repository.counters().positions)
    });
    let (_, freed) = on_state(shed);
    // Each object its place, its pack entry and its position: three entries an object at least.
    assert!(
      positions > 0 && freed >= positions.saturating_mul(3),
      "freed {freed} entries for {positions} objects"
    );
  });
}

/// Format: the ref the atomic test's fixtures push as `copy`.
const COPY_REF: &[u8] = b"refs/heads/copy";
/// Format: the tag the atomic test's fixtures push.
const TAG_REF: &[u8] = b"refs/tags/v1";

/// Branch `cli` made with the CLI's verb at `main`'s version before its first push (no commit, so git sees it unborn), then, with `atomic`, the tag deleted and `cli` created at a commit held:
/// refused whole at its append, git's line naming `cli`, the tag still bound and the `held` records unchanged.
async fn atomic_refused_whole_at_its_append(repository: RepositoryId, held: usize) {
  let reply = on_state(|state| {
    dispatch(
      state,
      1,
      &owner(),
      RequestBody::CreateBranch {
        repository: "atomic".to_owned(),
        name: "cli".to_owned(),
        from: "main".to_owned(),
        version: Some(0),
      },
    )
  });
  assert!(matches!(reply, ReplyBody::GreenCreated { .. }), "{reply:?}");
  let cli = [
    (TAG, "", TAG_REF),
    ("", SECOND, b"refs/heads/cli".as_slice()),
  ];
  let received = pushed_awaited(repository, &request(&cli, ATOMIC, empty_pack())).await;
  assert_eq!(
    reasons(&received),
    [ATOMIC_TRANSACTION_FAILED, ATOMIC_TRANSACTION_FAILED]
  );
  assert_first_line_names(&received, b"refs/heads/cli");
  on_state(|state| {
    assert_eq!(records(state, repository), held);
    assert!(bound(state, repository, "copy") && bound(state, repository, "refs/tags/v1"));
  });
}

/// With `atomic`, the tag deleted and `again` created at a commit held: both applied as one entry past the `held`
/// records, `again` holding the second commit's text.
async fn atomic_applied_as_one_entry(repository: RepositoryId, held: usize) {
  let again = [
    (TAG, "", TAG_REF),
    ("", SECOND, b"refs/heads/again".as_slice()),
  ];
  let received = pushed_awaited(repository, &request(&again, ATOMIC, empty_pack())).await;
  assert_eq!(reasons(&received), [b"ok", b"ok"]);
  on_state(|state| {
    assert_eq!(records(state, repository), held + 1);
    assert!(!bound(state, repository, "refs/tags/v1"));
    assert_hold_the_second_text(state, repository, &["again"]);
  });
}

/// A-743 (main's ruling 2026-11-20, found by use: a branch the CLI made never showed in `git ls-remote`; §4.17's concept
/// table, a slates branch a git ref; A-654's `ref_of`, name `N` ref `refs/heads/N`). Do: push the fixtures' `create`
/// (`main` at the first commit); make branch `topic` from `main` with the CLI's verb; read the advertisement; retire
/// `topic` and read it; bind `topic` again to the green the create answered and read it; then push `topic` from the first
/// commit to the second. Expect: `topic` advertised at the first commit, gone after the retire, back after the bind;
/// the push `ok`, `topic` still bound to the green the CLI made (no second green, the lineage's members unchanged),
/// holding the second commit's text. Before that push, the store made again from the log advertises `topic` too.
#[test]
fn t_a743_a_branch_the_namespace_binds_is_a_ref_git_sees_and_pushes_move_its_green() {
  on_stored_shard_awaited(["bindings"], |[repository]| async move {
    pushed_from_the_fixtures_awaited(repository, &["create"]).await;
    let (green, members) = on_state(|state| {
      // Through the door, as `verbs::run_recorded` reaches a green: one that owes its push is made first (P2).
      let branch = |state: &mut ShardState, body: RequestBody| {
        if let Some(green) = crate::green_ready::owing_green_of(state, &body) {
          crate::green_ready::made_now(state, green);
        }
        dispatch(state, 1, &owner(), body)
      };
      let made = branch(
        state,
        RequestBody::CreateBranch {
          repository: "bindings".to_owned(),
          name: "topic".to_owned(),
          from: "main".to_owned(),
          version: None,
        },
      );
      let ReplyBody::GreenCreated { id: green } = made else {
        panic!("no branch: {made:?}");
      };
      let topic = (named(FIRST), b"refs/heads/topic".to_vec());
      let after_create = super::advertised_refs(state, repository).contains(&topic);
      let retired = branch(
        state,
        RequestBody::RetireBranch {
          repository: "bindings".to_owned(),
          name: "topic".to_owned(),
        },
      );
      assert!(matches!(retired, ReplyBody::Acknowledged), "{retired:?}");
      let after_retire = super::advertised_refs(state, repository)
        .iter()
        .any(|(_, name)| name == b"refs/heads/topic");
      let bound_again = branch(
        state,
        RequestBody::BindBranch {
          repository: "bindings".to_owned(),
          name: "topic".to_owned(),
          green,
        },
      );
      assert!(
        matches!(bound_again, ReplyBody::Acknowledged),
        "{bound_again:?}"
      );
      let after_bind = super::advertised_refs(state, repository).contains(&topic);
      assert_eq!(
        (after_create, after_retire, after_bind),
        (true, false, true)
      );
      crate::vcs_store::rebuild(state, repository);
      crate::vcs_store::settle_rebuild(state, repository);
      assert!(super::advertised_refs(state, repository).contains(&topic));
      let members = state
        .db
        .partition()
        .repositories()
        .members_of(repository)
        .count();
      (green, members)
    });
    let update = scenario!("update").request;
    let pack = &update[update
      .windows(4)
      .position(|magic| magic == b"PACK")
      .unwrap()..];
    let moved = [(FIRST, SECOND, b"refs/heads/topic".as_slice())];
    let received = pushed_awaited(repository, &request(&moved, CAPABILITIES, pack)).await;
    assert_eq!(reasons(&received), [b"ok"]);
    on_state(|state| {
      let repositories = state.db.partition().repositories();
      assert_eq!(
        (
          repositories.branch(repository, "topic"),
          repositories.members_of(repository).count()
        ),
        (Some(crate::verbs::to_db_volume(green)), members)
      );
      assert_hold_the_second_text(state, repository, &["topic"]);
    });
  });
}

/// A-722 part 4 (a record's replay a unit a turn, its pack's waiting deltas resolved a delta a unit). Do: push the
/// fixtures' `create` and `update` (a thin pack, its delta's base outside it); make the store again from the log, each
/// turn held to no time at all, counting the turns. Expect: more turns than records; the refs advertised after as
/// before.
#[test]
fn t_a722_p4_a_thin_packs_record_is_replayed_in_turns_with_its_deltas_resolved() {
  on_stored_shard_awaited(["thin-replayed"], |[repository]| async move {
    pushed_from_the_fixtures_awaited(repository, &["create", "update"]).await;
    on_state(|state| {
      let before = super::advertised_refs(state, repository);
      let held = records(state, repository);
      crate::vcs_store::rebuild(state, repository);
      let mut turns = 0usize;
      while crate::vcs_store::rebuild_turn_once_within(state, repository, 0) {
        turns += 1;
      }
      crate::vcs_store::paths::whole_build::settle(state);
      assert!(turns > held, "{turns} turns for {held} records");
      assert_eq!(super::advertised_refs(state, repository), before);
    });
  });
}

/// Format: where the fixture `update`'s pack's three entries begin (`git verify-pack -v`): its commit, its tree, then
/// its blob, a REF_DELTA whose base is outside the pack (the thin delta).
const UPDATE_ENTRIES: [usize; 3] = [12, 153, 196];

/// The fixture `update`'s request with its pack's thin delta moved first: the same objects, the delta now waiting on its
/// base before the commit and tree that follow it (a REF_DELTA names its base by id, so its place in the pack is free;
/// git's own thin packs put such deltas where the object order puts them).
fn update_with_its_delta_first() -> Vec<u8> {
  let request = scenario!("update").request;
  let at = request
    .windows(4)
    .position(|magic| magic == b"PACK")
    .unwrap();
  let pack = &request[at..];
  let end = pack.len() - ObjectFormat::Sha1.raw_len();
  let [commit, _, delta] = UPDATE_ENTRIES;
  let mut moved = pack[..commit].to_vec();
  moved.extend_from_slice(&pack[delta..end]);
  moved.extend_from_slice(&pack[commit..delta]);
  let mut hasher = slates_git::object_name::Hasher::raw(ObjectFormat::Sha1);
  hasher.update(&moved);
  moved.extend_from_slice(hasher.finish().unwrap().as_bytes());
  let mut out = request[..at].to_vec();
  out.extend_from_slice(&moved);
  out
}

/// A-722 (found by reading B2's replay: a push admits a thin pack's waiting deltas once its pack is whole, after every
/// object resolved as it was read, and its record names its objects in that order; a replay admitted them in pack
/// order and compared the two in order). Do: push the fixtures' `create`, then `update` with its thin delta first in its
/// pack; make the store again from the log. Expect: both pushes `ok`; the refs advertised after as before. Red before
/// the change: the replay refused as diverged, the second push's ref lost.
#[test]
fn t_a722_a_thin_packs_record_whose_delta_waits_first_is_replayed() {
  on_stored_shard_awaited(["thin-first"], |[repository]| async move {
    pushed_from_the_fixtures_awaited(repository, &["create"]).await;
    let received = pushed_awaited(repository, &update_with_its_delta_first()).await;
    assert!(
      reasons(&received).iter().all(|reason| reason == b"ok"),
      "{:?}",
      received.outcomes
    );
    on_state(|state| {
      let before = super::advertised_refs(state, repository);
      crate::vcs_store::rebuild(state, repository);
      while crate::vcs_store::rebuild_turn_once_within(state, repository, 0) {}
      crate::vcs_store::paths::whole_build::settle(state);
      assert_eq!(super::advertised_refs(state, repository), before);
    });
  });
}

/// Shape: the partition's green-chain budget in [`t_a753_a_repository_takes_branch_creates_past_its_chain_budget`]:
/// small, so a few creates' works pass it.
const SMALL_CHAIN_BUDGET: usize = 64 << 10;

/// Shape: the branches [`t_a753_a_repository_takes_branch_creates_past_its_chain_budget`] creates: enough that their
/// works together pass [`SMALL_CHAIN_BUDGET`] several times over.
const CREATES: usize = 24;

/// A-753 (found by use, A-722's proof: of 100 concurrent v1.5.0 pushes creating a branch each in one repository, 20 were
/// answered `failed to update ref`, the append refused `green_chains` at capacity: each create held the whole tree as
/// its own work). Do: with a small green-chain budget, push [`CREATES`] creates of branches, each at the fixtures' first
/// commit, each resending its whole pack. Expect: every create `ok`, its branch bound, every branch's green holding the
/// first commit's text. Red before the change: every create after the first refused `missing necessary objects` (the
/// connectivity check read the resent objects from the quarantine, which passes over what the index holds); and, that
/// fixed, refused at the chains' cap, each create making its whole tree again rather than branching from the green that
/// holds its commit.
#[test]
fn t_a753_a_repository_takes_branch_creates_past_its_chain_budget() {
  let refused = on_stored_shard_configured_awaited(
    ["chains"],
    |config| config.caps.green_chain_bytes = SMALL_CHAIN_BUDGET,
    |[repository]| async move {
      let pack = pack_of(scenario!("create").request);
      let mut refused = Vec::new();
      for k in 0..CREATES {
        let name = format!("refs/heads/p{k}");
        let created = [("", FIRST, name.as_bytes())];
        let received = pushed_awaited(repository, &request(&created, CAPABILITIES, pack)).await;
        if reasons(&received) != [b"ok".to_vec()]
          || !on_state(|state| bound(state, repository, &format!("p{k}")))
        {
          if k == 1 {
            eprintln!("DBG {:?}", received.outcomes);
          }
          refused.push(k);
        }
      }
      let first = vec![("text".to_owned(), text(false))];
      let wrong = on_state(|state| {
        (0..CREATES)
          .filter(|k| !refused.contains(k))
          .filter(|k| files(state, repository, &format!("p{k}")) != first)
          .count()
      });
      (refused, wrong)
    },
  );
  assert_eq!(refused, (Vec::new(), 0));
}

/// Shape: the greens the smaller repository of
/// [`t_goal93_a_pushs_search_for_the_green_holding_a_commit_is_flat_in_the_repositorys_greens`] holds before its push.
const HELD_FEW: usize = 4;

/// Shape: the greens the larger repository holds: four times [`HELD_FEW`], so work linear in the greens shows as four
/// times as much.
const HELD_MANY: usize = 4 * HELD_FEW;

/// Shape: the creates the one push makes, each at a commit no green holds yet.
const CREATES_UNHELD: usize = 4;

/// The greens a push's search for the green holding a commit examined (`HOLDING_EXAMINED`), in a repository holding
/// `held` greens at the fixtures' first commit, over one push creating [`CREATES_UNHELD`] branches at its second commit,
/// which no green holds; and each create's outcome.
async fn examined_over(repository: RepositoryId, held: usize) -> (u64, Vec<Vec<u8>>) {
  let create = pack_of(scenario!("create").request);
  for k in 0..held {
    let branch = if k == 0 {
      "main".to_owned()
    } else {
      format!("held{k}")
    };
    let named = format!("refs/heads/{branch}");
    let created = [("", FIRST, named.as_bytes())];
    let received = pushed_awaited(repository, &request(&created, CAPABILITIES, create)).await;
    assert_eq!(reasons(&received), [b"ok".to_vec()], "{branch}");
  }
  let names: Vec<Vec<u8>> = (0..CREATES_UNHELD)
    .map(|k| format!("refs/heads/unheld{k}").into_bytes())
    .collect();
  let commands: Vec<(&str, &str, &[u8])> = names
    .iter()
    .map(|name| ("", SECOND, name.as_slice()))
    .collect();
  let update = pack_of(scenario!("update").request);
  let examined = || {
    on_state(|state| {
      state
        .refusals
        .get(super::HOLDING_EXAMINED)
        .copied()
        .unwrap_or(0)
    })
  };
  let before = examined();
  let received = pushed_awaited(repository, &request(&commands, CAPABILITIES, update)).await;
  (examined() - before, reasons(&received))
}

/// Goal 93 (main 01a20182's order: git/git's push spent its time in `ShardGreens::holding`, which lent every member
/// green and read every one's versions for each decision). Do: in one repository holding [`HELD_FEW`] greens at the
/// first commit and another holding [`HELD_MANY`], push [`CREATES_UNHELD`] creates at the second commit, which no green
/// holds, so each create asks which green holds its commit and finds none. Expect: every create `ok`, and the greens
/// the search examined the same in both repositories: what a create's search costs follows the greens holding its
/// commit, never the repository's greens. Red before the change: the search examined every member green for each create,
/// four times as many in the larger repository.
#[test]
fn t_goal93_a_pushs_search_for_the_green_holding_a_commit_is_flat_in_the_repositorys_greens() {
  let (few, many) = on_stored_shard_awaited(["few", "many"], |[few, many]| async move {
    let few = examined_over(few, HELD_FEW).await;
    let many = examined_over(many, HELD_MANY).await;
    (few, many)
  });
  let created = vec![b"ok".to_vec(); CREATES_UNHELD];
  assert_eq!((&few.1, &many.1), (&created, &created));
  assert_eq!(few.0, many.0, "the search followed the repository's greens");
}

/// A-658 3c's measure first (main 01a20182's ruling of 2026-11-27 22:48): a push's judging on its owner's shard is timed,
/// so a bench can read what share of the owner's push work it is. Do: push one create of `main`. Expect it `ok`, and
/// `git_push.judge_ns` and `git_push.judge_ns_most` both moved, the most no more than the sum: the counter is not dead.
#[test]
fn t_a658_3c_a_pushs_judging_is_timed_on_its_owner_shard() {
  let ((sum, most), received) = on_stored_shard_awaited(["judged"], |[repository]| async move {
    let read =
      |name: &'static str| on_state(move |state| state.refusals.get(name).copied().unwrap_or(0));
    let before = (read(super::JUDGE_NS), read(super::JUDGE_NS_MOST));
    let create = pack_of(scenario!("create").request);
    let created = [("", FIRST, b"refs/heads/main".as_slice())];
    let received = pushed_awaited(repository, &request(&created, CAPABILITIES, create)).await;
    let after = (read(super::JUDGE_NS), read(super::JUDGE_NS_MOST));
    (
      (after.0 - before.0, after.1.max(before.1)),
      reasons(&received),
    )
  });
  assert_eq!(received, [b"ok".to_vec()], "the create landed");
  assert!(sum > 0, "the push's judging was timed: {sum} ns");
  assert!(
    most > 0 && most <= sum,
    "the most within the sum: {most} of {sum} ns"
  );
}

/// Shape: the files of each tree [`t_a238_a_pushs_append_meeting_the_chains_cap_checkpoints_nothing_in_its_step`] pushes:
/// enough that each create's work is a large part of [`SMALL_CHAIN_BUDGET`].
const ROOMY_FILES: usize = 64;

/// Shape: the branches it creates, each at a tree of its own: enough that their works pass the chains' cap many times.
const ROOMY_CREATES: usize = 16;

/// A-238 moved off the append's step (main's order of 2026-11-21, 04:58 PST; found by use: git/git's whole-history push
/// had its daemon killed by the watchdog, shard 10 spinning 1,142 ms in one append that met `green_chains` at its cap
/// and checkpointed the repository's every member green, about a thousand, each folding its identity whole). Do: with a
/// small green-chain budget, push [`ROOMY_CREATES`] creates of branches, each its own commit of a one-file tree, then
/// an update of each to its own tree of [`ROOMY_FILES`] files, each a push of its own (a create owes its push since P2,
/// so the updates' works are what fill the chains), so the chains fill and later appends meet their cap with many members.
/// Expect: every create `ok`; no green checkpointed inside an append's step (the counter none); the room made in the
/// pushes' turns before their appends, a green a turn (the turns' counter moved). Red before the change: the appends
/// checkpointed the members themselves, in their steps.
#[test]
fn t_a238_a_pushs_append_meeting_the_chains_cap_checkpoints_nothing_in_its_step() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored_configured(|config| {
    config.caps.green_chain_bytes = SMALL_CHAIN_BUDGET;
  });
  let repository = git_repository_on(&daemon, "roomy");
  let mut refused = Vec::new();
  for k in 0..ROOMY_CREATES {
    // A create owes its push (P2), so its update is what builds a work into its green's chain.
    let (first, objects) = flat_commit(1, &format!("create {k} file"), None);
    let (second, more) = flat_commit(ROOMY_FILES, &format!("update {k} file"), Some(first));
    let (first, second) = (first.to_string(), second.to_string());
    let name = format!("refs/heads/r{k}");
    let created = [("", first.as_str(), name.as_bytes())];
    let updated = [(first.as_str(), second.as_str(), name.as_bytes())];
    for (commands, objects) in [(created, &objects), (updated, &more)] {
      let pushing = request(&commands, CAPABILITIES, &pack_of_objects(objects));
      // A push a task of the shard, as a client's push is its own task.
      let answered = reasons(&pushed_on(&daemon, repository, &pushing));
      if answered != [b"ok".to_vec()] {
        refused.push(k);
      }
    }
  }
  let (in_appends, in_turns) = crate::daemon::observe_first(&daemon, |state| {
    let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
    (
      count(crate::repository::push::APPEND_CHECKPOINTED),
      count(super::ROOM_CHECKPOINTED),
    )
  });
  daemon.stop();
  assert_eq!((refused, in_appends), (Vec::new(), 0));
  assert!(in_turns > 0, "the room made in the turns: {in_turns}");
}

/// Shape: the commits of [`t_a614a_a_long_historys_derivation_takes_turns_by_the_shards_pace_not_its_objects`]'s line,
/// three objects each: enough that a few units a turn is hundreds of turns.
const PACED_HISTORY: usize = 600;

/// Shape: the turns that line's one derivation takes besides those its work fills while nobody else waits on the shard:
/// a turn to begin it, one to end the turn its work ends in, one to find nothing due, with room for a scheduler's
/// spurious wake or two. Turns it yields to the shard's other work are not its own and are not counted against it
/// ([`own_turns`]).
const PACED_TURNS: u64 = 8;

/// A-614 amended, paced (main's report of 2026-11-21, r52: a clone of git/git's branches took 465 s, its derivation of 8
/// versions 3,024,021 turns, each paying the shard's lend, its settle and a yield). Do: push a line of [`PACED_HISTORY`]
/// commits as one create, then turn the repository's derivation until it is idle, nobody else waiting on the shard.
/// Expect: the one version derived, in at most [`PACED_TURNS`] turns besides one per span of the derivation's wall time
/// (the step's ceiling less a quantum, what a turn runs to) and one per turn that yielded to a waiter (counted): a
/// derivation runs while nobody waits (A-783), never a few units a turn, so its turns follow its time, whatever the
/// machine's load (a loaded host's long turns do less each; main's ruling of 2026-11-21 08:20, the rule stated rather
/// than the machine's speed). Red before the change: hundreds of turns. Main's TSan lane (run 45527257702) failed the
/// older bound, ceilings alone: 19 turns over 962,882,161 ns at a 100,000,000 ns ceiling.
#[test]
fn t_a614a_a_long_historys_derivation_takes_turns_by_the_shards_pace_not_its_objects() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let repository = git_repository_on(&daemon, "paced");
  paced_line_pushed_on(&daemon, repository);
  let before = crate::daemon::observe_first(&daemon, derive_counts);
  let paced = derived_for_read(&daemon, repository);
  let after = crate::daemon::observe_first(&daemon, derive_counts);
  daemon.stop();
  assert_paced(&paced, (before, after));
}

/// The derivation's counters: its turns, the versions it derived and the turns that yielded to a waiter.
type DeriveCounts = (u64, u64, u64);

/// The shard's [`DeriveCounts`] now.
fn derive_counts(state: &mut ShardState) -> DeriveCounts {
  use crate::vcs_store::git_derive::{DERIVED, TURNS, TURNS_YIELDED};
  let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
  (count(TURNS), count(DERIVED), count(TURNS_YIELDED))
}

/// A line of [`PACED_HISTORY`] commits pushed as one create to `repository`, made beforehand from the test's thread
/// ([`git_repository_on`]), from a task of `daemon`'s first shard ([`pushed_on`]): the pack it landed.
fn paced_line_pushed_on(daemon: &crate::Daemon, repository: RepositoryId) -> Vec<u8> {
  let mut objects = Vec::new();
  let mut parent = None;
  for at in 0..PACED_HISTORY {
    let (commit, made) = flat_commit(1, &format!("line {at}"), parent);
    objects.extend(made);
    parent = Some(commit);
  }
  let head = parent.unwrap().to_string();
  let created = [("", head.as_str(), b"refs/heads/main".as_slice())];
  let pack = pack_of_objects(&objects);
  let received = pushed_on(daemon, repository, &request(&created, CAPABILITIES, &pack));
  assert_eq!(reasons(&received), [b"ok".to_vec()]);
  pack
}

/// The derivation's time and turns as this shard counted them.
fn derive_time(state: &mut ShardState) -> (u64, u64) {
  use crate::vcs_store::git_derive::{NS, TURNS};
  let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
  (count(NS), count(TURNS))
}

/// Main 01a20182's order of 2026-11-25 (a first clone's first pack byte spends about a third of its time deriving its
/// tags, told so far only by difference). Do: push a line of [`PACED_HISTORY`] commits and derive it as a fetch's
/// request does; then derive it again, nothing left due. Expect: the derivation's time counted
/// (`vcs_store.git_derive.ns`) with its turns; and the second, which turns no derivation, counts neither time nor a turn
/// (every encoding turn asks first: counted, 63,153 such asks in one clone read as a derivation spinning). Red before:
/// no time counted, and the second counted a turn.
#[test]
fn a_derivations_own_time_is_counted_and_a_call_with_nothing_due_counts_nothing() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let repository = git_repository_on(&daemon, "derive-time");
  paced_line_pushed_on(&daemon, repository);
  let before = crate::daemon::observe_first(&daemon, derive_time);
  derived_for_read(&daemon, repository);
  let derived = crate::daemon::observe_first(&daemon, derive_time);
  derived_for_read(&daemon, repository);
  let again = crate::daemon::observe_first(&daemon, derive_time);
  daemon.stop();
  assert!(
    derived.0 > before.0 && derived.1 > before.1,
    "time and turns counted: {before:?} → {derived:?}"
  );
  assert_eq!(again, derived, "nothing due, nothing counted");
}

/// A request creating `main` at a line of [`PACED_HISTORY`] commits, its pack whole.
fn paced_line_request() -> Vec<u8> {
  let mut objects = Vec::new();
  let mut parent = None;
  for at in 0..PACED_HISTORY {
    let (commit, made) = flat_commit(1, &format!("line {at}"), parent);
    objects.extend(made);
    parent = Some(commit);
  }
  let head = parent.unwrap().to_string();
  let created = [("", head.as_str(), b"refs/heads/main".as_slice())];
  request(&created, CAPABILITIES, &pack_of_objects(&objects))
}

/// The shard's derivation counts: versions derived, and derivations begun behind a push.
fn derived_and_behind(state: &mut ShardState) -> (u64, u64) {
  use crate::vcs_store::git_derive::{BEHIND, DERIVED};
  let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
  (count(DERIVED), count(BEHIND))
}

/// Waits, a look a while, until `daemon`'s shard has derived at least `at_least` versions: whether it did in time.
fn derived_by(daemon: &crate::Daemon, at_least: u64) -> bool {
  let began = std::time::Instant::now();
  while crate::daemon::observe_first(daemon, derived_and_behind).0 < at_least {
    if began.elapsed() > std::time::Duration::from_secs(60) {
      return false;
    }
    std::thread::yield_now();
  }
  true
}

/// Main 01a20182's order of 2026-11-25 (a first clone after git/git's push spent about a third of its wait for its first
/// pack byte deriving the versions the push left unknown). Do: push a line of [`PACED_HISTORY`] commits as one create,
/// a step at a time as the edge pushes, so the push ends with the shard lent to it; wait for the shard to derive; then
/// derive as the first fetch's request does. Expect: a derivation begun behind the push as it ended
/// (`vcs_store.git_derive.behind`) and the version derived then; and the fetch's own derivation deriving nothing. Red
/// before: nothing derived until the fetch, which derived the version itself.
#[test]
fn a_push_leaves_its_versions_derived_behind_it_so_the_first_fetch_derives_nothing() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let repository = git_repository_on(&daemon, "derived-behind");
  let (created, _) = pushed_in_steps(&daemon, repository, &paced_line_request()).unwrap();
  let behind_in_time = derived_by(&daemon, 1);
  let before_fetch = crate::daemon::observe_first(&daemon, derived_and_behind);
  derived_for_read(&daemon, repository);
  let after_fetch = crate::daemon::observe_first(&daemon, derived_and_behind);
  daemon.stop();
  assert_eq!(reasons(&created), [b"ok"]);
  assert!(
    behind_in_time && before_fetch.1 >= 1,
    "derived behind the push: {before_fetch:?}"
  );
  assert_eq!(
    after_fetch.0, before_fetch.0,
    "the first fetch derived nothing: {before_fetch:?} → {after_fetch:?}"
  );
}

/// Shape: the commits of [`tagged_line_request`]'s line, and every second one tagged: enough versions that their
/// derivation takes many turns, so a fetch arrives while it is under way.
const DERIVE_TAGGED_LINE: usize = 300;

/// A request creating `main` at a line of [`DERIVE_TAGGED_LINE`] commits and a lightweight tag at every second one, each tag a
/// version of its own to derive.
fn tagged_line_request() -> Vec<u8> {
  let mut objects = Vec::new();
  let mut commits = Vec::new();
  let mut parent = None;
  for at in 0..DERIVE_TAGGED_LINE {
    let (commit, made) = flat_commit(1, &format!("tagged line {at}"), parent);
    objects.extend(made);
    commits.push(commit.to_string());
    parent = Some(commit);
  }
  let names: Vec<String> = (0..DERIVE_TAGGED_LINE / 2)
    .map(|at| format!("refs/tags/v{at}"))
    .collect();
  let head = commits.last().expect("a head").clone();
  let mut created: Vec<(&str, &str, &[u8])> =
    vec![("", head.as_str(), b"refs/heads/main".as_slice())];
  for (at, name) in names.iter().enumerate() {
    created.push(("", commits[2 * at].as_str(), name.as_bytes()));
  }
  request(&created, CAPABILITIES, &pack_of_objects(&objects))
}

/// The derivation as this shard counted it: a reader's turns, the task behind's, handed over, and its nanoseconds.
fn derive_driven(state: &mut ShardState) -> [u64; 5] {
  use crate::vcs_store::git_derive::{
    BEHIND_HANDED, BEHIND_TURNS, NS, READ_TURNS, READ_TURNS_YIELDED,
  };
  let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
  [
    count(READ_TURNS),
    count(BEHIND_TURNS),
    count(BEHIND_HANDED),
    count(NS),
    count(READ_TURNS_YIELDED),
  ]
}

/// A fetch's derivation of [`tagged_line_request`]'s repository `name` on `daemon`, the push made `behind` as the edge
/// makes it (a task of the shard, so a derivation begins behind it as it ends) or not (in a step, so none does): the
/// fetch's read turns, the hand-overs, and its own time, timed on its shard. Behind a push, the read arrives
/// mid-derivation by the shard's own state ([`read_on_the_shard`]), never by how soon the test's thread runs after the
/// push: main 01a20182's 8a loop of 2026-11-25 found the task behind done before the thread's read arrived (0 turns,
/// 0 handed). Red: with the test's thread held 3 s after the push, the thread's read arrived after it the same way
/// (0 turns, 0 handed); the read waiting on the shard was handed the derivation held or not (1 handed).
fn fetch_after_tagged_push(
  daemon: &crate::Daemon,
  name: &'static str,
  (behind, neighbour): (bool, bool),
) -> Fetched {
  let repository = git_repository_on(daemon, name);
  let request = tagged_line_request();
  let before = crate::daemon::observe_first(daemon, derive_driven);
  let read = if behind {
    // Shared by this thread and the shard's task: leaked for the test's life, so neither owns it (D-8, no `Arc`).
    let pushed: &'static std::sync::atomic::AtomicBool =
      Box::leak(Box::new(std::sync::atomic::AtomicBool::new(false)));
    let read = read_on_the_shard(daemon, repository, (Some(pushed), neighbour));
    let (created, _) = pushed_in_steps(daemon, repository, &request).unwrap();
    pushed.store(true, std::sync::atomic::Ordering::Release);
    assert!(reasons(&created).iter().all(|reason| reason == b"ok"));
    read
  } else {
    let said = reasons(&pushed_on(daemon, repository, &request));
    assert!(said.iter().all(|reason| reason == b"ok"));
    read_on_the_shard(daemon, repository, (None, neighbour))
  };
  let (took_ns, brought) = read
    .recv()
    .expect("the read answered")
    .unwrap_or_else(|missed| panic!("{missed}"));
  let after = crate::daemon::observe_first(daemon, derive_driven);
  Fetched {
    turns: after[0] - before[0],
    yielded: after[4] - before[4],
    handed: after[2] - before[2],
    took_ns,
    brought,
  }
}

/// What [`fetch_after_tagged_push`] saw of a fetch's derivation: its read turns, those of them it gave the shard's
/// other tasks, the hand-overs, its own time, and the let-go windows brought back on its shard while it read (a landed
/// pack's let-go behind the push may run during the read, whose reads then bring its windows back: the design's own
/// interleaving, read in main 01a20182's A/B of 2026-11-28).
#[derive(Debug)]
struct Fetched {
  turns: u64,
  yielded: u64,
  handed: u64,
  took_ns: u64,
  brought: u64,
}

/// A fetch's read of `repository` ([`git_derive::derive_for_read`]) as a task of the shard, timed there from its start to
/// its end, with the let-go windows brought back on the shard meanwhile; a live fetch from its arrival, as a fetch's
/// answer is. Given `pushed` (set once the push behind which the read must arrive has answered), it waits first, a step
/// quantum at a time, until the derivation behind that push has kept a turn under way while its task still runs, and
/// begins in that same poll, so the task behind cannot finish between the look and the read. Refused where the task
/// behind ended before a look found its derivation under way, or where none began behind a push that answered.
///
/// [`git_derive::derive_for_read`]: crate::vcs_store::git_derive::derive_for_read
fn read_on_the_shard(
  daemon: &crate::Daemon,
  repository: RepositoryId,
  (pushed, neighbour): (Option<&'static std::sync::atomic::AtomicBool>, bool),
) -> std::sync::mpsc::Receiver<Result<(u64, u64), String>> {
  use crate::vcs_store::git_derive::{BEHIND, behind_and_under_way, derive_for_read};
  let (done, read) = std::sync::mpsc::channel();
  crate::daemon::observe_first(daemon, move |state| {
    let begun_before = state.refusals.get(BEHIND).copied().unwrap_or(0);
    let quantum_ns = state.config.step_quantum_ns();
    // A fetch's answer is counted live from its arrival (`vcs_share::Live::fetch`), as an edge's request is: a landed
    // pack's let-go behind the push is owed past it, never made under it (`vcs_store::landed_let_go_may`).
    let live = crate::vcs_share::Live::fetch(repository);
    let task = slates_rt::futures::spawn(async move {
      let _live = live;
      while let Some(pushed) = pushed {
        let look = crate::state::with_state_counted(|state| {
          let begun = state.refusals.get(BEHIND).copied().unwrap_or(0) > begun_before;
          (begun, behind_and_under_way(state, repository))
        });
        match look {
          Some((true, (true, true))) => break,
          Some((true, (false, _))) => {
            let _ = done.send(Err(
              "the derivation behind the push ended before a look found it under way".to_owned(),
            ));
            return;
          }
          Some((false, _)) if pushed.load(std::sync::atomic::Ordering::Acquire) => {
            let _ = done.send(Err("no derivation began behind the push".to_owned()));
            return;
          }
          _ => {
            let _ = slates_rt::futures::sleep(quantum_ns).await;
          }
        }
      }
      let neighbour = neighbour.then(yielding_neighbour);
      let brought_before = crate::state::with_state(|state| brought_back_count(state)).unwrap_or(0);
      let began = slates_rt::futures::now_ns();
      derive_for_read(repository).await;
      let took = slates_rt::futures::now_ns().saturating_sub(began);
      let brought = crate::state::with_state(|state| brought_back_count(state))
        .unwrap_or(0)
        .saturating_sub(brought_before);
      if let Some(ended) = neighbour {
        ended.store(true, std::sync::atomic::Ordering::Release);
      }
      let _ = done.send(Ok((took, brought)));
    })
    .expect("the read's task");
    slates_rt::futures::detach(task).expect("the read's task detached");
  });
  read
}

/// A task of this shard that waits on it, a yield at a time, until the flag it answers is set: the shard's other work a
/// slow host keeps waiting through a fetch's derivation (diag CI 12's TSan lane), which ends each of the reader's turns
/// early ([`crate::vcs_store::git_derive::READ_TURNS_YIELDED`]). The flag is leaked for the test's life, shared by the
/// reader and this task (D-8, no `Arc`).
fn yielding_neighbour() -> &'static std::sync::atomic::AtomicBool {
  let ended: &'static std::sync::atomic::AtomicBool =
    Box::leak(Box::new(std::sync::atomic::AtomicBool::new(false)));
  let task = slates_rt::futures::spawn(async move {
    while !ended.load(std::sync::atomic::Ordering::Acquire) {
      slates_rt::futures::yield_now().await;
    }
  })
  .expect("the neighbour's task");
  slates_rt::futures::detach(task).expect("the neighbour's task detached");
  ended
}

/// Main 01a20182's ruling of 2026-11-25 (derive_behind withdrawn: a clone arriving mid-derivation ran it in slivers, the
/// task behind and the fetch each yielding to the other at every unit, 721,260 turns against 338). Do: push
/// [`tagged_line_request`] as the edge does, so a derivation begins behind it, and at once derive as the first fetch's
/// request does; then the same to another repository pushed in a step, nothing behind it. Expect: the fetch handed the
/// derivation (the task behind stopped, `vcs_store.git_derive.behind_handed`), so it is the arrival mid-derivation this
/// measures; and the fetch no later than the one with nothing behind: no more of its own turns than it, but the
/// hand-over's ([`PACED_TURNS`]: its first turns meet the task behind waiting until that task's next poll stops it),
/// and no more than twice its time. Red before: the two yielding to each other, the fetch's turns many times the other's.
/// The derivation by driver as this shard counted it from its start: [turns, ns, derived] for a reader, for the task
/// behind, and in all; and the readers that left versions due.
fn by_driver(state: &mut ShardState) -> ([[u64; 3]; 3], u64) {
  use crate::vcs_store::git_derive::{
    BEHIND_TURNS, BY_DRIVER, DERIVED, NS, READ_LEFT_DUE, READ_TURNS, TURNS,
  };
  let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
  (
    [
      [count(READ_TURNS), count(BY_DRIVER[0]), count(BY_DRIVER[1])],
      [
        count(BEHIND_TURNS),
        count(BY_DRIVER[2]),
        count(BY_DRIVER[3]),
      ],
      [count(TURNS), count(NS), count(DERIVED)],
    ],
    count(READ_LEFT_DUE),
  )
}

/// Main 01a20182's order of 2026-11-25 (the clone after a push derived its units at twice the cost, 4,670 of its 5,110
/// turns the task behind's, and the counters could not say whose time or which side of the hand-over). Do: push
/// [`tagged_line_request`] as the edge does, a derivation begun behind it, and derive at once as the first fetch does.
/// Expect: the reader's and the task behind's turns, nanoseconds and versions each sum to the derivation's own
/// (`vcs_store.git_derive.{read,behind}_{ns,derived}` beside `turns`, `ns`, `derived`), whichever drove how much (the task
/// behind may finish before the reader begins), and no reader left versions due (`vcs_store.git_derive.read_left_due`). Red before: no split counted.
#[test]
fn a_derivations_turns_time_and_versions_are_counted_by_who_drove_them() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let _ = fetch_after_tagged_push(&daemon, "by-driver", (true, false));
  let (counted, left_due) = crate::daemon::observe_first(&daemon, by_driver);
  daemon.stop();
  let [read, behind, all] = counted;
  eprintln!(
    "derive by driver [turns, ns, derived]: read {read:?}, behind {behind:?}, all {all:?}; left due {left_due}"
  );
  for at in 0..3 {
    assert_eq!(
      read[at] + behind[at],
      all[at],
      "reader and task behind sum to the whole: {counted:?}"
    );
  }
  assert!(all[2] > 0, "the derivation ran: {counted:?}");
  assert_eq!(left_due, 0, "no reader left versions due");
}

/// Main 01a20182's ruling of 2026-11-25 (a fetch arriving mid-derivation is handed it, never run in slivers beside the
/// task behind). Do: push the tagged line as the edge does, a fetch reading it mid-derivation behind the push, then the
/// same push and read with nothing behind. Expect: the fetch handed the derivation; no more of its own turns than alone
/// but the hand-over's ([`own_turns`], [`PACED_TURNS`]); and no later than twice alone. A turn the shard's other work
/// asked for is not the derivation's: diag CI 12's TSan lane counted 21 turns against 9 when they were counted in.
#[test]
fn a_fetch_arriving_mid_derivation_is_no_later_than_one_with_nothing_behind() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let mid = fetch_after_tagged_push(&daemon, "mid-derivation", (true, false));
  let alone = fetch_after_tagged_push(&daemon, "nothing-behind", (false, false));
  daemon.stop();
  eprintln!(
    "mid-derivation: {mid:?}; alone: {alone:?}; windows brought back while handed {}, alone {}",
    mid.brought, alone.brought
  );
  assert_turns_alone_but_the_hand_overs(&mid, &alone);
  assert!(
    mid.took_ns <= 2 * alone.took_ns,
    "no later than alone: {} ns against {}",
    mid.took_ns,
    alone.took_ns
  );
}

/// The turns of a fetch's derivation its own work's ceiling ended ([`Fetched::turns`] less [`Fetched::yielded`]): a
/// reader runs to the step's ceiling unless another task waits on the shard (`git_derive::paced`), so each turn it
/// yields is the shard's other work's, never the derivation's.
fn own_turns(fetched: &Fetched) -> u64 {
  fetched.turns.saturating_sub(fetched.yielded)
}

/// Holds `mid`, a fetch handed a derivation, to no more of its own turns than `alone` but the hand-over's
/// ([`PACED_TURNS`]), to having been handed it, and to having brought no window back: its let-go owed past it.
fn assert_turns_alone_but_the_hand_overs(mid: &Fetched, alone: &Fetched) {
  // A landed pack's let-go is never made under a fetch's answer (`vcs_store::landed_let_go_may`): the read is a live
  // fetch, so it meets no window let go behind the push (main 01a20182's ruling of 2026-11-28 03:02).
  assert_eq!(mid.brought, 0, "a live fetch brought windows back: {mid:?}");
  assert!(
    mid.handed >= 1,
    "the fetch arrived mid-derivation and was handed it"
  );
  assert!(
    own_turns(mid) <= own_turns(alone) + PACED_TURNS,
    "no more of its own turns than alone, but the hand-over's: {mid:?} against {alone:?}"
  );
}

/// Main 01a20182's diag CI 12 (TSan lane, run 46099781322: "no more turns than alone, but the hand-over's: 21 against
/// 9"). Do: as [`a_fetch_arriving_mid_derivation_is_no_later_than_one_with_nothing_behind`], with a task of the shard
/// waiting through the mid-derivation fetch's read, a yield at a time ([`yielding_neighbour`]), as a slow host's other
/// work does. Expect: the fetch handed the derivation, turns of it yielded to the neighbour, and no more of its own
/// turns than alone but the hand-over's ([`own_turns`]). Red with every turn counted: 935 against 3, 934 of them
/// yielded.
#[test]
fn a_fetch_handed_a_derivation_while_its_shard_has_other_work_takes_no_more_turns_than_alone() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let mid = fetch_after_tagged_push(&daemon, "mid-neighboured", (true, true));
  let alone = fetch_after_tagged_push(&daemon, "alone-quiet", (false, false));
  daemon.stop();
  eprintln!("mid-derivation beside a neighbour: {mid:?}; alone: {alone:?}");
  assert!(
    mid.yielded >= 1,
    "the neighbour waited through the read: {mid:?}"
  );
  assert_turns_alone_but_the_hand_overs(&mid, &alone);
}

/// Lets go of every window of `pack` on this shard by hand, as a landed pack's let-go would (its home told first, each
/// window marked landed; the commit's own let-go is withdrawn, `vcs_store::LANDED_LET_GO`): the windows.
fn let_go_by_hand(state: &mut ShardState, pack: &[u8]) -> Vec<slates_vcs::ContentId> {
  let window = state
    .vcs_stores
    .content()
    .map_or(1 << 18, slates_vcs::ContentStore::window);
  let ids: Vec<slates_vcs::ContentId> =
    pack.chunks(window).map(slates_vcs::ContentId::of).collect();
  crate::vcs_store::homes::landed_pack_here(state, slates_vcs::ContentId::of(pack));
  crate::vcs_store::within_budget(state, 0, |stores| {
    let content = stores.content_mut().expect("the content store");
    for id in &ids {
      content.mark_landed(id);
    }
  });
  for id in &ids {
    let _ = crate::vcs_store::let_go_read(state, id);
  }
  ids
}

/// How many of `windows` this shard holds (not let go).
fn held_of(state: &ShardState, windows: &[slates_vcs::ContentId]) -> usize {
  let content = state.vcs_stores.content();
  windows
    .iter()
    .filter(|window| content.is_some_and(|content| !content.is_away(window)))
    .count()
}

/// Windows brought back from the node's store, as this shard counts them.
fn brought_back_count(state: &ShardState) -> u64 {
  let name = crate::vcs_store::read_through::BROUGHT_BACK;
  state.refusals.get(name).copied().unwrap_or(0)
}

/// Shape: the files of the first tree [`b1_a_thin_pushs_check_brings_its_trees_let_go_base_back_and_lands`] pushes:
/// enough that the second tree's delta against it is shorter than the tree, as git sends it.
const THIN_TREE_FILES: usize = 64;

/// Precondition B1 of the landed let-go's lift (main's order of 2026-11-26; w-git's read sweep: the push's quarantine
/// reads, `intake::Quarantined::content`, answered none on a let-go window and noted nothing, so the connectivity check
/// took the object as unreadable). Do: create `main` at a commit of a flat tree of [`THIN_TREE_FILES`] files; then
/// update it to a commit whose tree adds a file, sent as git sends a thin pack: the tree a REF_DELTA against the first
/// tree, which the pack does not carry. Drive the update as an edge does, the window each turn met brought back
/// ([`let_go_at_its_checks`]), and once its pack is read and its checks are due, let every window of the first push's
/// pack go by hand, as a landed pack's let-go does. Expect: `ok`; the check read the new tree through its base's
/// window, brought back after the let-go (`vcs_store.read_through.brought_back` moved past it). Red before: `missing
/// necessary objects`, the check's read of the tree from the quarantine answering none.
#[test]
fn b1_a_thin_pushs_check_brings_its_trees_let_go_base_back_and_lands() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let (repository, update, pack) = thin_update_over_a_create(&daemon, "thin-check-away");
  let (updated, (at_let_go, after), _, _) = crate::test_store::run_on_first(
    &daemon,
    move || async move { let_go_at_its_checks(repository, &update, (&pack, Meddle::Not)).await },
    HISTORY_PATIENCE,
  )
  .unwrap();
  let refused = crate::daemon::observe_first(&daemon, bring_backs_refused);
  let one_call = crate::daemon::observe_first(&daemon, |state| {
    state
      .refusals
      .get(super::ONE_CALL_BUILDS)
      .copied()
      .unwrap_or(0)
  });
  daemon.stop();
  assert_eq!(
    reasons(&updated),
    [b"ok"],
    "{:?}; bring-backs refused, past patience, unanswered: {refused:?}",
    updated.outcomes
  );
  assert!(
    after > at_let_go,
    "the base's window brought back after its let-go: {at_let_go} -> {after}"
  );
  // B6 (main's ruling of 2026-11-27): the verdict took the build its ready prepared, never one made whole in one call.
  assert_eq!(one_call, 0, "no work built in one call");
}

/// B1's one rule keyed by the let-go met, not the window's place (main's order of 2026-11-26: the interleaving forced,
/// not met by luck in a concurrent run). Do: [`b1_a_thin_pushs_check_brings_its_trees_let_go_base_back_and_lands`]'s
/// update, but at the push's first stop on the let-go base, another reader brings that window back first (so the
/// push's driver finds it back and brings nothing), then lets it go again before the push's next step
/// ([`another_reader_brings_back_and_lets_go`]): the push meets the window let go with nothing read between. Expect:
/// `ok`, the window waited for again and brought back by the push's driver. Red with the stop keyed by the window's
/// offset (489aab9a1): `missing necessary objects`, the second let-go taken for the first met twice.
#[test]
fn b1_a_window_brought_back_and_let_go_again_by_another_reader_is_waited_for_again() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let (repository, update, pack) = thin_update_over_a_create(&daemon, "thin-let-go-again");
  let (updated, (at_let_go, after), again, _) =
    crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let_go_at_its_checks(repository, &update, (&pack, Meddle::LetGoAgain)).await
      },
      HISTORY_PATIENCE,
    )
    .unwrap();
  let refused = crate::daemon::observe_first(&daemon, bring_backs_refused);
  daemon.stop();
  assert!(
    again,
    "another reader brought the window back and let it go again"
  );
  assert_eq!(
    reasons(&updated),
    [b"ok"],
    "{:?}; bring-backs refused, past patience, unanswered: {refused:?}",
    updated.outcomes
  );
  assert!(
    after > at_let_go.saturating_add(1),
    "the other reader's bring-back and the push's own after it: {at_let_go} -> {after}"
  );
}

/// What this shard's bring-backs of let-go windows were refused, by its counters: refused (by the node's store, or with
/// no store: `upload::RESIDENT_REFUSED`), past their patience (`upload::BRING_BACK_PAST_PATIENCE`), and a piece the
/// store never answered (`read_through::UNANSWERED`); so a B1 test whose window was never brought back says why.
fn bring_backs_refused(state: &mut ShardState) -> (u64, u64, u64) {
  let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
  (
    count(crate::vcs_store::upload::RESIDENT_REFUSED),
    count(crate::vcs_store::upload::BRING_BACK_PAST_PATIENCE),
    count(crate::vcs_store::read_through::UNANSWERED),
  )
}

/// B1's second cause under load (main's lines of agents/w-git-b1-debug, run 15: "derivation turn cleared the
/// repository's note" between the push's stop and its driver): the push's wait is its own, not the repository's one
/// slot. Do: [`b1_a_thin_pushs_check_brings_its_trees_let_go_base_back_and_lands`]'s update, but at the push's first stop
/// on the let-go base, the repository's note of a miss is cleared before the push's driver looks, as a derivation's turn
/// clears it at its start (`git_derive::turn`). Expect: `ok`, the push's driver bringing back the window its own slot
/// noted. Red with the push's waits noted on the repository's slot (1c4ecec27): `missing necessary objects`, the driver
/// finding nothing to bring back and the walk meeting the same let-go again.
#[test]
fn b1_a_note_cleared_on_the_repository_between_a_pushs_stop_and_its_driver_leaves_the_push_its_own()
{
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let (repository, update, pack) = thin_update_over_a_create(&daemon, "thin-note-cleared");
  let (updated, (at_let_go, after), cleared, _) =
    crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let_go_at_its_checks(repository, &update, (&pack, Meddle::NoteCleared)).await
      },
      HISTORY_PATIENCE,
    )
    .unwrap();
  let refused = crate::daemon::observe_first(&daemon, bring_backs_refused);
  daemon.stop();
  assert!(cleared, "the repository's note cleared at the push's stop");
  assert_eq!(
    reasons(&updated),
    [b"ok"],
    "{:?}; bring-backs refused, past patience, unanswered: {refused:?}",
    updated.outcomes
  );
  assert!(
    after > at_let_go,
    "the base's window brought back after its let-go: {at_let_go} -> {after}"
  );
}

/// B1b of the landed let-go's lift (main's order of 2026-11-26; w-git's read sweep: unpack's read of an in-pack base
/// back from the quarantine). Do: on a daemon whose step budget is a nanosecond, so a resolution turn takes one unit,
/// create `main` at a commit of a flat tree of [`THIN_TREE_FILES`] files; then update it to a commit whose tree is an
/// OFS_DELTA on a second tree, itself a REF_DELTA on the first tree, which the pack does not carry. Once the second
/// tree is resolved and admitted to the quarantine, let every window of the first push's pack go by hand
/// ([`let_go_when`]): the third tree's base is then read back from the quarantine through the first tree's let-go
/// window. Expect: `ok`, that window brought back after the let-go (`vcs_store.read_through.brought_back` moved).
/// Red before: `unpacker error`, the pack refused, the read back's miss taken for a base held nowhere (unpack's
/// `DeltaBaseMissing`, its unit red `b1b_a_deltas_in_pack_base_read_back_through_a_let_go_window_stops_the_resolution_
/// until_it_is_back`).
#[test]
fn b1b_a_thin_pushs_delta_on_a_delta_whose_base_was_let_go_is_resolved_once_it_is_back() {
  let (_store, daemon) =
    crate::test_store::audit_daemon_stored_configured(|config| config.runtime.step_budget_ns = 1);
  let (repository, update, pack, middle) =
    thin_chain_update_over_a_create(&daemon, "thin-chain-away");
  let (updated, (at_let_go, after), _, _) = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      let_go_when(
        repository,
        &update,
        (&pack, LetGoAt::Admitted(middle), Meddle::Not),
      )
      .await
    },
    HISTORY_PATIENCE,
  )
  .unwrap();
  let refused = crate::daemon::observe_first(&daemon, bring_backs_refused);
  daemon.stop();
  assert_eq!(
    reasons(&updated),
    [b"ok"],
    "{:?}; bring-backs refused, past patience, unanswered: {refused:?}",
    updated.outcomes
  );
  assert!(
    after > at_let_go,
    "the first tree's window brought back after its let-go: {at_let_go} -> {after}"
  );
}

/// [`thin_update_over_a_create`]'s create, then the request updating `main` to a commit whose tree adds two files, sent
/// as a chain: that tree an OFS_DELTA on a tree adding the first file, itself a REF_DELTA on the first tree, which the
/// pack does not carry. The repository, that request, the create's pack, and the middle tree's name.
fn thin_chain_update_over_a_create(
  daemon: &crate::Daemon,
  name: &str,
) -> (RepositoryId, Vec<u8>, Vec<u8>, ObjectId) {
  use slates_git::object_name::{Kind, name_of};
  let repository = git_repository_on(daemon, name);
  let (first, objects) = flat_commit(THIN_TREE_FILES, "base", None);
  let pack = pack_of_objects(&objects);
  let create = request(
    &[("", &first.to_string(), b"refs/heads/main")],
    CAPABILITIES,
    &pack,
  );
  let (created, _) = pushed_in_steps(daemon, repository, &create).unwrap();
  assert_eq!(reasons(&created), [b"ok"]);
  let base_tree = objects[1].1.clone();
  let (one, two) = (b"added\n".to_vec(), b"added again\n".to_vec());
  let mut middle = base_tree.clone();
  middle.extend_from_slice(b"100644 zz\0");
  middle.extend_from_slice(
    name_of(ObjectFormat::Sha1, Kind::Blob, &one)
      .unwrap()
      .as_bytes(),
  );
  let mut top = middle.clone();
  top.extend_from_slice(b"100644 zzz\0");
  top.extend_from_slice(
    name_of(ObjectFormat::Sha1, Kind::Blob, &two)
      .unwrap()
      .as_bytes(),
  );
  let commit = format!(
    "tree {}\nparent {first}\nauthor A <a@example.com> 1700000001 +0000\n\
     committer A <a@example.com> 1700000001 +0000\n\nadded twice\n",
    name_of(ObjectFormat::Sha1, Kind::Tree, &top).unwrap()
  )
  .into_bytes();
  let second = name_of(ObjectFormat::Sha1, Kind::Commit, &commit).unwrap();
  let thin = entries_pack(&[
    (Entry::Whole(Kind::Commit), commit),
    (
      Entry::Ref(name_of(ObjectFormat::Sha1, Kind::Tree, &base_tree).unwrap()),
      slates_git::store::delta_of(&base_tree, &middle).expect("a delta shorter than the tree"),
    ),
    (
      Entry::Ofs(1),
      slates_git::store::delta_of(&middle, &top).expect("a delta shorter than the tree"),
    ),
    (Entry::Whole(Kind::Blob), one),
    (Entry::Whole(Kind::Blob), two),
  ]);
  let update = request(
    &[(&first.to_string(), &second.to_string(), b"refs/heads/main")],
    CAPABILITIES,
    &thin,
  );
  let middle = name_of(ObjectFormat::Sha1, Kind::Tree, &middle).unwrap();
  (repository, update, pack, middle)
}

/// B2 of the landed let-go's lift (main's order of 2026-11-26; w-git's read sweep: the server's tag-headed green,
/// `ShardGreens::tree_of`, read the annotated tag at its green's head through `IndexedObjects`, and on a let-go window
/// answered no version, which the verdicts took as a ref that moved). Do: create `main` and `refs/tags/v1`, an
/// annotated tag of `main`'s commit lying in a window of its own past a filler blob ([`tag_headed_create`]); let every
/// window of that pack go and the repository go idle, its reads' cache given back; then update `refs/tags/v1` to
/// another annotated tag of the same commit, the pack that tag alone. Expect: `ok`, the old tag's window brought back
/// by the push's own driver ([`tag_headed_pushed`]: let go in the push's task, asserted let go before it reads). Red
/// before: `ng refs/tags/v1 failed to update ref` ("cannot lock ref"), the old value read as moved.
#[test]
fn b2_an_update_of_a_ref_whose_green_is_headed_by_a_let_go_tag_brings_it_back_and_lands() {
  let (updated, driven, refused) = tag_headed_pushed("tag-headed-update", |old, commit| {
    let (new, tag) = tag_object("v1 again", (commit, "commit"));
    let pack = pack_of_objects(&[(slates_git::object_name::Kind::Tag, tag)]);
    request(
      &[(&old.to_string(), &new.to_string(), b"refs/tags/v1")],
      CAPABILITIES,
      &pack,
    )
  });
  assert_eq!(
    reasons(&updated),
    [b"ok"],
    "{:?}; bring-backs refused, past patience, unanswered: {refused:?}",
    updated.outcomes
  );
  assert!(
    driven > 0,
    "the push's own driver brought the old tag's window back"
  );
}

/// B2's delete: [`b2_an_update_of_a_ref_whose_green_is_headed_by_a_let_go_tag_brings_it_back_and_lands`]'s create and
/// let-go, then a delete of `refs/tags/v1`. Expect: `ok`, zero bring-back refusals, and zero pack reads driven
/// because `ObjectRow::tag_target` resolves the indexed tag directly to its commit without reading its let-go pack
/// window (`slates_git::receive::tests::works::deleting_a_tag_of_a_let_go_tag_waits_for_its_window_and_reaches_its_green`
/// covers the fallback when a tag's target is not cached in the index). Red before: `ng refs/tags/v1`, the delete's
/// check that its old value is its green's head reading no version.
#[test]
fn b2_a_delete_of_a_ref_whose_green_is_headed_by_a_let_go_tag_brings_it_back_and_lands() {
  let (deleted, driven, refused) = tag_headed_pushed("tag-headed-delete", |old, _| {
    request(
      &[(&old.to_string(), "", b"refs/tags/v1")],
      CAPABILITIES,
      &[],
    )
  });
  assert_eq!(
    reasons(&deleted),
    [b"ok"],
    "{:?}; bring-backs refused, past patience, unanswered: {refused:?}",
    deleted.outcomes
  );
  assert_eq!(refused, (0, 0, 0), "no bring-back refusal on tag delete");
  assert_eq!(
    driven, 0,
    "indexed ObjectRow::tag_target peels the let-go tag without reading its pack window"
  );
}

/// On a stored daemon's repository `name`: [`tag_headed_create`] pushed, `ok`, and the derivation behind it ended, so
/// no write path holds or lets go its pack's windows after; then, in the next push's own task, before its first step
/// and with nothing between (main's order of 2026-11-26: B2's delete once brought nothing back under burners, the
/// window resident when it read it), every window of that pack let go by hand and the repository idle
/// (`git_encode::give_back_idle`, so no read is served from what its reads kept), the tag's window asserted let go by
/// its let-go's number; then the request `second` makes of the tag's id and its commit's, driven as an edge drives it
/// ([`let_go_when`]). What that push received, the windows its own driver brought back of ones its steps noted, and the
/// bring-backs refused.
fn tag_headed_pushed(
  name: &str,
  second: impl FnOnce(ObjectId, ObjectId) -> Vec<u8>,
) -> (Received, u64, (u64, u64, u64)) {
  pushed_over_a_let_go(name, |window| {
    let (create, pack, (tag, commit)) = tag_headed_create(window);
    ((create, pack, tag), second(tag, commit))
  })
}

/// On a stored daemon's repository `name`: the create `made` makes of the content store's window size pushed, `ok`
/// for each of its commands, and the derivation behind it ended, so no write path holds or lets go its pack's windows
/// after; then, in the next push's own task, before its first step and with nothing between, every window of that
/// pack let go by hand and the repository idle (`git_encode::give_back_idle`), the window of the object `made` names
/// asserted let go by its let-go's number; then the request `made` makes next, driven as an edge drives it
/// ([`let_go_when`]). What that push received, the windows its own driver brought back of ones its steps noted, and the
/// bring-backs refused.
fn pushed_over_a_let_go(
  name: &str,
  made: impl FnOnce(usize) -> ((Vec<u8>, Vec<u8>, ObjectId), Vec<u8>),
) -> (Received, u64, (u64, u64, u64)) {
  pushed_over_a_let_go_after(name, made, |_| {})
}

/// [`pushed_over_a_let_go`], `between` run on the repository's shard once the create's derivation has ended and before
/// the let-go (a policy set after the create it would refuse).
fn pushed_over_a_let_go_after(
  name: &str,
  made: impl FnOnce(usize) -> ((Vec<u8>, Vec<u8>, ObjectId), Vec<u8>),
  between: impl FnOnce(&mut ShardState) + Clone + Send + 'static,
) -> (Received, u64, (u64, u64, u64)) {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let repository = git_repository_on(&daemon, name);
  let window = crate::daemon::observe_first(&daemon, |state| {
    state
      .vcs_stores
      .content()
      .map(slates_vcs::ContentStore::window)
  })
  .expect("the content store");
  let ((create, pack, away), request) = made(window);
  let (created, _) = pushed_in_steps(&daemon, repository, &create).unwrap();
  assert!(
    reasons(&created).iter().all(|reason| reason == b"ok"),
    "{:?}",
    created.outcomes
  );
  assert!(
    derivation_ended(&daemon, repository),
    "the create's derivation behind it ended"
  );
  crate::daemon::observe_first(&daemon, between);
  let (received, _, _, driven) = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      let number = on_state(|state| {
        let _ = let_go_by_hand(state, &pack);
        crate::vcs_store::git_encode::give_back_idle(state, repository);
        away_number_of(state, repository, &away)
      });
      assert!(
        number.is_some(),
        "the object's window let go before the push"
      );
      let_go_when(repository, &request, (&[], LetGoAt::Already, Meddle::Not)).await
    },
    HISTORY_PATIENCE,
  )
  .unwrap();
  let refused = crate::daemon::observe_first(&daemon, bring_backs_refused);
  daemon.stop();
  (received, driven, refused)
}

/// Whether repository `repository`'s derivation behind its last push has ended, within the test's patience
/// ([`HISTORY_PATIENCE`]): none behind it and none under way (`git_derive::behind_and_under_way`).
fn derivation_ended(daemon: &crate::Daemon, repository: RepositoryId) -> bool {
  let began = std::time::Instant::now();
  while crate::daemon::observe_first(daemon, move |state| {
    crate::vcs_store::git_derive::behind_and_under_way(state, repository)
  }) != (false, false)
  {
    if began.elapsed() > HISTORY_PATIENCE {
      return false;
    }
    std::thread::yield_now();
  }
  true
}

/// The let-go number of the window repository `repository`'s index places object `id` in (`ContentStore::away_number`):
/// none where it is held, or not in a pack.
fn away_number_of(state: &ShardState, repository: RepositoryId, id: &ObjectId) -> Option<u64> {
  let (content, store) = state.vcs_stores.git_ref(repository)?;
  match store.repository.stored(content, id)? {
    (_, slates_git::store::StoredAt::InPack(place), _) => {
      content.away_number(&place.pack, place.len, place.offset)
    }
    _ => None,
  }
}

/// Shape: the filler blob [`tag_headed_create`] lays between its commit and its tag, in content store windows: past
/// one, so the tag lies in a window of its own.
const FILLER_WINDOWS: usize = 2;

/// A create of `main` at a commit of one file and of `refs/tags/v1` at an annotated tag of it, the pack laid commit,
/// tree, file, a filler blob of [`FILLER_WINDOWS`] content store windows of bytes that do not compress, then the tag,
/// so the tag's window (each `window` bytes) is not its commit's: the request, its pack, and the tag's and the commit's
/// ids.
fn tag_headed_create(window: usize) -> (Vec<u8>, Vec<u8>, (ObjectId, ObjectId)) {
  use slates_git::object_name::Kind;
  let (commit, mut objects) = flat_commit(1, "tagged", None);
  objects.push((
    Kind::Blob,
    crate::vcs_store::tests::incompressible(window * FILLER_WINDOWS),
  ));
  let (tag, tag_bytes) = tag_object("v1", (commit, "commit"));
  objects.push((Kind::Tag, tag_bytes));
  let pack = pack_of_objects(&objects);
  let create = request(
    &[
      ("", &commit.to_string(), b"refs/heads/main"),
      ("", &tag.to_string(), b"refs/tags/v1"),
    ],
    CAPABILITIES,
    &pack,
  );
  (create, pack, (tag, commit))
}

/// B3 at the admission's own site (main's ruling of 2026-11-26: an admission answering ready over a swallowed typed
/// refusal is a lost error, CLAUDE.md §2 item 9, whatever re-read heals it later). Do: create `main` at `first` and
/// `refs/heads/side` at `second` in separate packs; once each derivation has ended, let `second`'s pack go and the
/// repository idle; then run one turn of the admission of moving `main` to `second` (`SealedPush::admission_turn`),
/// whose `Phase::Brought` walk reads `second`'s tree bytes through its let-go window. Expect: not ready, the let-go
/// noted in the push's own slot, nothing on the repository's shared one. Red before: ready, the refusal swallowed, and
/// the note left on the shared slot.
#[test]
fn b3_an_admission_turn_over_a_let_go_tag_answers_not_ready_and_notes_the_push_alone() {
  use slates_git::object_name::{Kind, name_of};
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let repository = git_repository_on(&daemon, "admission-let-go");
  let (first, first_objects) = flat_commit(4, "first", None);
  let create_main = request(
    &[("", &first.to_string(), b"refs/heads/main")],
    CAPABILITIES,
    &pack_of_objects(&first_objects),
  );
  let (created_main, _) = pushed_in_steps(&daemon, repository, &create_main).unwrap();
  assert_eq!(reasons(&created_main), [b"ok"]);
  assert!(
    derivation_ended(&daemon, repository),
    "main's derivation ended"
  );
  let (second, second_objects) = flat_commit(4, "second", Some(first));
  let second_tree = name_of(ObjectFormat::Sha1, Kind::Tree, &second_objects[1].1).unwrap();
  let second_pack = pack_of_objects(&second_objects);
  let create_side = request(
    &[("", &second.to_string(), b"refs/heads/side")],
    CAPABILITIES,
    &second_pack,
  );
  let (created_side, _) = pushed_in_steps(&daemon, repository, &create_side).unwrap();
  assert_eq!(reasons(&created_side), [b"ok"]);
  assert!(
    derivation_ended(&daemon, repository),
    "side's derivation ended"
  );
  let (number, ready, shared) = crate::daemon::observe_first(&daemon, move |state| {
    let _ = let_go_by_hand(state, &second_pack);
    crate::vcs_store::git_encode::give_back_idle(state, repository);
    let number = away_number_of(state, repository, &second_tree);
    let main_key = super::bound(state, repository, b"refs/heads/main")
      .map(crate::vcs_store::green_key)
      .expect("main bound");
    let mut sealed = crate::vcs_store::GitPush::begin(&state.vcs_stores, repository)
      .expect("a git store")
      .seal(state)
      .expect("sealed");
    let waits = slates_git::away::Waits::default();
    let ready = sealed.admission_turn(state, (main_key, second), (&mut None, u64::MAX), &waits);
    let shared = state
      .vcs_stores
      .git(repository)
      .and_then(|(_, store)| store.repository.peek_waiting());
    sealed.abandon(state);
    (number, (ready, waits.peek()), shared.is_some())
  });
  daemon.stop();
  let (ready, noted) = ready;
  assert!(number.is_some(), "second's tree window let go");
  assert!(!ready, "not ready over its let-go window");
  assert!(noted.is_some(), "the let-go noted in the push's own slot");
  assert!(!shared, "nothing on the repository's shared slot");
}

/// B4 of the landed let-go's lift (main's order of 2026-11-26; w-git's read sweep: the policy's reads, `store::protect`
/// `signature_refused` through `bytes_of`, refused on a let-go window, and the verdict declined the command
/// `Unjudged`). Do: from A-644's golden vectors (`crates/git/fixtures/protected`, the `signed` scenario, its commits
/// signed by the trusted key), create `refs/heads/base` at `second`, the pack laid so `second`'s and `first`'s commits
/// lie in a window apart from their trees ([`signed_base_create`]); once its derivation has ended, set a policy denying
/// unsigned commits on `main` that trusts the fixtures' key; let every window go in the next push's task; then create
/// `main` at `third`, its pack the scenario's. The policy judges `third`, then `second` and `first` through their
/// let-go window, which the command's preparation never reads (it reads `third` and `base`'s trees). Expect: `ok`,
/// every commit signed by the trusted key, the window brought back by the push's own driver. Red before: `ng
/// refs/heads/main`, "its commits cannot be read".
#[test]
fn b4_a_signed_commits_rule_reading_a_let_go_commit_brings_it_back_and_judges_it() {
  let (created, driven, refused) = pushed_over_a_let_go_after(
    "let-go-signed",
    |window| {
      let (create, pack, second) = signed_base_create(window);
      let (third, objects) = signed_third();
      let request = request(
        &[("", &third.to_string(), b"refs/heads/main")],
        CAPABILITIES,
        &pack_of_objects(&objects),
      );
      ((create, pack, second), request)
    },
    |state| signed_commits_on_main(state, "let-go-signed"),
  );
  assert_eq!(
    reasons(&created),
    [b"ok"],
    "{:?}; bring-backs refused, past patience, unanswered: {refused:?}",
    created.outcomes
  );
  assert!(driven > 0, "the push's own driver brought the window back");
}

/// Sets repository `name`'s policy: unsigned commits denied on `refs/heads/main`, the A-644 fixtures' trusted key its
/// one signer.
fn signed_commits_on_main(state: &mut ShardState, name: &str) {
  let line = include_str!("../../../git/fixtures/protected/trusted.pub");
  let field = line.split_whitespace().nth(1).expect("the key's base64");
  let blob = crate::signed_work::base64_decode(field).expect("the key's blob");
  let reply = dispatch(
    state,
    1,
    &owner(),
    RequestBody::SetRepositoryPolicy {
      repository: name.to_owned(),
      read: 0,
      rules: vec![deny(PolicyRight::UnsignedCommit, "refs/heads/main")],
      hooks: Vec::new(),
      hooks_env: Vec::new(),
      signers: vec![blob],
      hg_publishing: true,
    },
  );
  assert_eq!(reply, ReplyBody::Acknowledged);
}

/// The objects of A-644's `signed` scenario's repository before its push (`first` and `second`, signed by the trusted
/// key, their trees and blobs), as a create of `refs/heads/base` at `second` whose pack lays every tree and blob, a
/// filler blob of [`FILLER_WINDOWS`] content store windows (each `window` bytes) of bytes that do not compress, then
/// the commits, so the commits lie in no window a tree does: the request, its pack, and `second`'s id.
fn signed_base_create(window: usize) -> (Vec<u8>, Vec<u8>, ObjectId) {
  use slates_git::object_name::Kind;
  let before = include_bytes!("../../../git/fixtures/protected/signed.before.pack");
  let refs = include_str!("../../../git/fixtures/protected/signed.before.refs");
  let second = named(refs.split_whitespace().next().expect("main's id"));
  let objects = fixture_objects(before);
  let (commits, mut laid): (Vec<_>, Vec<_>) = objects
    .into_iter()
    .partition(|(kind, _)| *kind == Kind::Commit);
  laid.push((
    Kind::Blob,
    crate::vcs_store::tests::incompressible(window * FILLER_WINDOWS),
  ));
  laid.extend(commits);
  let pack = pack_of_objects(&laid);
  let create = request(
    &[("", &second.to_string(), b"refs/heads/base")],
    CAPABILITIES,
    &pack,
  );
  (create, pack, second)
}

/// A-644's `signed` scenario's pushed objects (`third`, signed by the trusted key, its tree and blob) and `third`'s id,
/// from what its `git push` sent.
fn signed_third() -> (ObjectId, Vec<(slates_git::object_name::Kind, Vec<u8>)>) {
  let sent = include_bytes!("../../../git/fixtures/protected/signed.request.bin");
  let at = sent
    .windows(4)
    .position(|magic| magic == b"PACK")
    .expect("its pack");
  let line = String::from_utf8_lossy(&sent[4..at]).into_owned();
  let third = named(line.split_whitespace().nth(1).expect("its new id"));
  (third, fixture_objects(&sent[at..]))
}

/// The objects of a fixture's `pack`, each whole: its type and bytes.
fn fixture_objects(pack: &[u8]) -> Vec<(slates_git::object_name::Kind, Vec<u8>)> {
  let unpacked = slates_git::unpack::read_whole(
    pack,
    ObjectFormat::Sha1,
    &slates_git::unpack::NoIndex,
    &mut slates_git::Admission::new(u64::MAX),
  )
  .expect("the fixture's pack");
  unpacked
    .objects
    .into_iter()
    .map(|object| (object.kind, object.content))
    .collect()
}

/// B4's policy readiness at its own site (main's ruling of 2026-11-26: when another party lets a window go between
/// preparation and verdict, `ServerJudge::policy_ready` must wait for it rather than answering ready and declining
/// "its commits cannot be read"). With `ObjectRow::tag_target` and `CommitRow` answering `MergeCommit` straight from
/// the index, `UnsignedCommit` is the policy rule that reads raw commit bytes from the pack. Do: create
/// `refs/heads/base` at `second` ([`signed_base_create`], its commits laid in their own window past the filler); once
/// its derivation has ended, set `UnsignedCommit` on `refs/heads/main` trusting the fixtures' key; on the repository's
/// shard, drive the judge of creating `refs/heads/main` at `second` (`ServerJudge::ready`) until it answers ready,
/// everything resident; then let `second`'s commit window alone go and ask it ready again. Expect: not ready, the
/// let-go noted in the push's own slot and nothing on the shared one; the same let-go met again with nothing brought
/// back between, ready, its verdict the typed refusal; and the window brought back, ready and its verdict `Ok`.
#[test]
fn b4_a_linear_rules_check_over_a_let_go_old_tag_waits_for_it_before_its_verdict() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let name = "let-go-linear";
  let repository = git_repository_on(&daemon, name);
  let seeded = seed_signed_base_and_stage(&daemon, repository, name);
  let answered = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      judged_over_a_let_go(
        repository,
        seeded.commits,
        (seeded.base_pack, seeded.third_pack, seeded.laid),
      )
      .await
    },
    HISTORY_PATIENCE,
  );
  daemon.stop();
  let (not_ready, (noted, shared), brought, again) = answered;
  assert!(not_ready, "not ready over the let-go commit");
  assert!(noted, "the let-go noted in the push's own slot");
  assert!(!shared, "nothing on the repository's shared slot");
  assert_let_go_verdicts(brought, again);
}

/// Seeded commits and packs for
/// [`b4_a_linear_rules_check_over_a_let_go_old_tag_waits_for_it_before_its_verdict`].
struct SeededSignedStage {
  commits: (ObjectId, ObjectId),
  base_pack: Vec<u8>,
  third_pack: Vec<u8>,
  laid: (slates_vcs::ContentId, u64, u64),
}

/// Pushes `refs/heads/base` (`second`, commits laid in their own window past the filler) and
/// `refs/heads/stage` (`third`, in its own pack so `third` stays resident when `second`'s window is
/// let go), awaits both derivations, and sets `UnsignedCommit` on `refs/heads/main`.
fn seed_signed_base_and_stage(
  daemon: &crate::Daemon,
  repository: RepositoryId,
  name: &'static str,
) -> SeededSignedStage {
  let window = crate::daemon::observe_first(daemon, |state| {
    state
      .vcs_stores
      .content()
      .map(slates_vcs::ContentStore::window)
  })
  .expect("the content store");
  let (create_base, base_pack, second) = signed_base_create(window);
  let (created_base, _) = pushed_in_steps(daemon, repository, &create_base).unwrap();
  assert_eq!(reasons(&created_base), [b"ok"]);
  assert!(
    derivation_ended(daemon, repository),
    "base's derivation ended"
  );
  // Push `third` (child of `second`) in its own pack so `third` stays resident when `second`'s window is let go:
  // `build_turn`'s peel of `third` succeeds immediately and `policy_ready` alone hits `second`'s let-go window.
  let (third, third_objects) = signed_third();
  let third_pack = pack_of_objects(&third_objects);
  let create_stage = request(
    &[("", &third.to_string(), b"refs/heads/stage")],
    CAPABILITIES,
    &third_pack,
  );
  let (created_stage, _) = pushed_in_steps(daemon, repository, &create_stage).unwrap();
  assert_eq!(reasons(&created_stage), [b"ok"]);
  assert!(
    derivation_ended(daemon, repository),
    "stage's derivation ended"
  );
  crate::daemon::observe_first(daemon, move |state| {
    signed_commits_on_main(state, name);
  });
  let laid = (
    slates_vcs::ContentId::of(&base_pack),
    u64::try_from(base_pack.len()).unwrap(),
    u64::try_from(window).unwrap(),
  );
  SeededSignedStage {
    commits: (third, second),
    base_pack,
    third_pack,
    laid,
  }
}

/// Asserts both judge verdicts after `second`'s commit window is let go: once the window is back,
/// ready and `Ok(())`; when the same let-go is met twice without bringing it back, ready and the
/// typed `"its commits cannot be read"` refusal.
fn assert_let_go_verdicts(
  (brought_ready, verdict): (bool, Result<(), String>),
  (again_ready, refused): (bool, Result<(), String>),
) {
  assert!(brought_ready, "ready once the window is back");
  assert_eq!(verdict, Ok(()), "its verdict once the window is back");
  assert!(again_ready, "the same let-go met twice: ready");
  assert!(
    refused
      .as_ref()
      .is_err_and(|words| words.contains("its commits cannot be read")),
    "the same let-go met twice: the typed refusal: {refused:?}"
  );
}

/// On repository `repository`'s shard, the judge of a create of `refs/heads/main` at `tip` driven a ready at a time
/// over a sealed empty push, its let-go windows brought back from the push's own slot as an edge does, until it answers
/// ready; then every window of `base_pack` and `third_pack` brought back, `parent`'s window alone let go and the
/// repository idle, and ready asked; asked again with nothing brought back between, and judged; then the window it
/// noted brought back, ready asked and judged. What each answered.
async fn judged_over_a_let_go(
  repository: RepositoryId,
  (tip, parent): (ObjectId, ObjectId),
  (base_pack, third_pack, laid): (Vec<u8>, Vec<u8>, (slates_vcs::ContentId, u64, u64)),
) -> (
  bool,
  (bool, bool),
  (bool, Result<(), String>),
  (bool, Result<(), String>),
) {
  let mut judging = Judging::new(repository, tip);
  let began = std::time::Instant::now();
  while !judging.ready() {
    assert!(began.elapsed() < HISTORY_PATIENCE, "the judge never ready");
    let _ = crate::vcs_store::upload::brought_back_own(judging.waits.take()).await;
    slates_rt::futures::yield_now().await;
  }
  // Bring back every window of both packs so only `parent`'s commit window is let go next.
  let (pack_id, _, window) = laid;
  let third_pack_id = slates_vcs::ContentId::of(&third_pack);
  on_state(|state| {
    crate::vcs_store::homes::landed_pack_here(state, pack_id);
    crate::vcs_store::homes::landed_pack_here(state, third_pack_id);
  });
  let ((base_ref, base_len, parent_offset), (third_ref, third_len)) = on_state(|state| {
    let (content, store) = state.vcs_stores.git_ref(repository).expect("the git store");
    let base = match store.repository.stored(content, &parent) {
      Some((_, slates_git::store::StoredAt::InPack(place), _)) => {
        (place.pack, place.len, place.offset)
      }
      _ => panic!("the parent commit in a pack"),
    };
    let tip_pack = match store.repository.stored(content, &tip) {
      Some((_, slates_git::store::StoredAt::InPack(place), _)) => (place.pack, place.len),
      _ => panic!("the tip commit in a pack"),
    };
    (base, tip_pack)
  });
  let window_usize = usize::try_from(window).unwrap();
  let parent_index = usize::try_from(parent_offset / window).unwrap();
  let parent_window = slates_vcs::ContentId::of(
    base_pack
      .chunks(window_usize)
      .nth(parent_index)
      .expect("parent commit window"),
  );
  for (pack_ref, pack_len) in [(base_ref, base_len), (third_ref, third_len)] {
    for index in 0..pack_len.div_ceil(window) {
      let waited = slates_git::store::packed::Waited {
        pack: pack_ref,
        len: pack_len,
        offset: index * window,
      };
      let _ = crate::vcs_store::read_through::bring_back_window(waited).await;
    }
  }
  on_state(|state| let_go_window(state, repository, (pack_id, parent_window)));
  let not_ready = !judging.ready();
  let shared = on_state(|state| {
    state
      .vcs_stores
      .git(repository)
      .and_then(|(_, store)| store.repository.peek_waiting())
      .is_some()
  });
  let noted = judging.waits.take();
  let was_noted = noted.is_some();
  // The same let-go met again with nothing brought back between: ready, its verdict the typed refusal.
  let again_ready = judging.ready();
  let refused = judging.verdict();
  let _ = judging.waits.take();
  let _ = crate::vcs_store::upload::brought_back_own(noted).await;
  let brought_ready = judging.ready();
  let verdict = judging.verdict();
  on_state(|state| {
    core::mem::replace(&mut judging.ahead, super::JudgedAhead::new()).give_back(state);
    judging.sealed.take().map(|sealed| sealed.abandon(state))
  });
  (
    not_ready,
    (was_noted, shared),
    (brought_ready, verdict),
    (again_ready, refused),
  )
}

/// The window of repository `repository`'s pack `away` names (the pack's identity and the window's) let go by hand, as
/// a landed pack's let-go lets it go (its home told before, [`judged_over_a_let_go`]; the window marked landed), and
/// what the repository's reads keep lately given back, so no read is served from it.
fn let_go_window(
  state: &mut ShardState,
  repository: RepositoryId,
  away: (slates_vcs::ContentId, slates_vcs::ContentId),
) {
  let (_, window) = away;
  crate::vcs_store::within_budget(state, 0, |stores| {
    if let Some(content) = stores.content_mut() {
      content.mark_landed(&window);
    }
  });
  // Already let go is let go: the derivation behind the create lets go at its end the windows it brought back.
  let _ = crate::vcs_store::let_go_read(state, &window);
  let away = state
    .vcs_stores
    .content()
    .is_some_and(|content| content.is_away(&window));
  assert!(away, "the window let go");
  // What its reads keep lately given back alone (`git_encode::give_back_idle` would let the whole landed pack go too).
  if let Some((content, store)) = state.vcs_stores.git(repository) {
    let _ = store.repository.let_go_recent(content);
  }
}

/// What [`ServerJudge`] keeps across a push's steps, for one command judged by hand ([`judged_over_a_let_go`]).
struct Judging {
  repository: RepositoryId,
  command: slates_git::receive::Command,
  sealed: Option<crate::vcs_store::SealedPush>,
  hooks: super::HookVerdicts,
  admitting: Option<slates_git::store::Admitting>,
  restaging: Option<slates_git::store::Staging>,
  preparing: Option<slates_git::receive::works::Preparing>,
  peel_away: Option<u64>,
  policy_away: Option<u64>,
  making_room: Option<Vec<slates_db::catalog::VolumeId>>,
  door: Option<slates_db::catalog::VolumeId>,
  ahead: super::JudgedAhead,
  non_atomic_batch: super::NonAtomicBatch,
  policy_checked: Option<super::PolicyChecked>,
  create_prepared: Option<super::PreparedCreateEntry>,
  waits: slates_git::away::Waits,
}

impl Judging {
  /// The judge of a create of `refs/heads/main` in `repository` at `commit`, over a sealed empty push.
  fn new(repository: RepositoryId, commit: ObjectId) -> Self {
    let sealed = on_state(|state| {
      crate::vcs_store::GitPush::begin(&state.vcs_stores, repository)
        .expect("a git store")
        .seal(state)
        .expect("sealed")
    });
    Self {
      repository,
      command: slates_git::receive::Command {
        old: ObjectId::null(ObjectFormat::Sha1),
        new: commit,
        name: b"refs/heads/main".to_vec(),
      },
      sealed: Some(sealed),
      hooks: super::HookVerdicts::default(),
      admitting: None,
      restaging: None,
      preparing: None,
      peel_away: None,
      policy_away: None,
      making_room: None,
      door: None,
      ahead: super::JudgedAhead::new(),
      non_atomic_batch: super::NonAtomicBatch::default(),
      policy_checked: None,
      create_prepared: None,
      waits: slates_git::away::Waits::default(),
    }
  }

  /// One `ready` of the judge, made for the call over what it keeps.
  fn ready(&mut self) -> bool {
    self.with_judge(|judge, command, pushed| {
      slates_git::receive::Judge::ready(judge, command, pushed)
    })
  }

  /// The judge's verdict: `Ok` where it judged an entry, else its refusal's words.
  fn verdict(&mut self) -> Result<(), String> {
    self.with_judge(|judge, command, pushed| {
      slates_git::receive::Judge::judge(judge, command, pushed)
        .map(|_| ())
        .map_err(|declined| String::from_utf8_lossy(&declined.hook).into_owned())
    })
  }

  /// `act` over the judge made of what this keeps, on the shard's state.
  fn with_judge<T>(
    &mut self,
    act: impl FnOnce(
      &mut super::ServerJudge<'_>,
      &slates_git::receive::Command,
      &slates_git::receive::Pushed<'_>,
    ) -> T,
  ) -> T {
    let repository = self.repository;
    on_state(|state| {
      let record = super::record_of(state, repository).expect("the record");
      let pushed =
        slates_git::receive::Pushed::new(&[], None, &mut slates_git::Admission::new(u64::MAX))
          .expect("pushed");
      let principal = owner();
      let hidden = super::PolicyHidden::of(&record, &principal).expect("the policy");
      let mut judge = super::ServerJudge {
        state,
        push: self.sealed.as_mut().expect("the push"),
        record: &record,
        principal: &principal,
        hidden: &hidden,
        name: [0; 32],
        hooks: &mut self.hooks,
        admitting: &mut self.admitting,
        restaging: &mut self.restaging,
        preparing: &mut self.preparing,
        peel_away: &mut self.peel_away,
        policy_away: &mut self.policy_away,
        making_room: &mut self.making_room,
        door: &mut self.door,
        ahead: &mut self.ahead,
        non_atomic_batch: &mut self.non_atomic_batch,
        batch_admission_cap: u64::MAX,
        policy_checked: &mut self.policy_checked,
        create_prepared: &mut self.create_prepared,
        last_df_clean: core::cell::RefCell::new(None),
        waits: &self.waits,
      };
      act(&mut judge, &self.command, &pushed)
    })
  }
}

/// B4's linear rule's healed path, kept as its net (main's ruling of 2026-11-26): on one push's path the rule's reads
/// (its peels of the new value and of the old head) meet what the preparation's peel and base read brought back. Do:
/// create `main` and `refs/tags/v1`, the tag in a window of its own ([`tag_headed_create`]); once its derivation has
/// ended, set a policy denying merge commits on `refs/tags/v1`; let every window go in the next push's task; update
/// `refs/tags/v1` to another annotated tag of `main`'s commit. Expect: `ok`.
#[test]
fn b4_a_linear_rules_update_of_a_let_go_tag_head_lands() {
  let (updated, _, refused) = pushed_over_a_let_go_after(
    "let-go-linear-net",
    |window| {
      let (create, pack, (tag, commit)) = tag_headed_create(window);
      let (new, bytes) = tag_object("v1 again", (commit, "commit"));
      let request = request(
        &[(&tag.to_string(), &new.to_string(), b"refs/tags/v1")],
        CAPABILITIES,
        &pack_of_objects(&[(slates_git::object_name::Kind::Tag, bytes)]),
      );
      ((create, pack, tag), request)
    },
    |state| {
      set_policy(
        state,
        "let-go-linear-net",
        0,
        (
          vec![deny(PolicyRight::MergeCommit, "refs/tags/v1")],
          Vec::new(),
        ),
      );
    },
  );
  assert_eq!(
    reasons(&updated),
    [b"ok"],
    "{:?}; bring-backs refused, past patience, unanswered: {refused:?}",
    updated.outcomes
  );
}

/// B5 of the landed let-go's lift (main's order of 2026-11-26; w-git's read sweep: `views::PushedObjects::bytes` of a
/// pushed object answered `Malformed` where `Push::bytes` met a let-go window, noting nothing, so the verdict's build
/// refused the command). On one push's own path the push's reads keep the pushed tree its checks resolved, so the build
/// reads it kept; it bites once the push's read cache has turned that tree over. Its red at its site: do, after
/// [`thin_update_over_a_create`]'s create, let every window of its pack go; hand a push that has read nothing the
/// update's thin pack (its new tree a REF_DELTA against the create's tree) and admit each object where it lies; read
/// the new tree through the view the verdict's build reads (`PushedObjects::tree`). Expect: not yet
/// (`Unavailable::NotYet`), the let-go noted in the push's own slot and nothing on the repository's shared one. Red
/// before: `Malformed`.
#[test]
fn b5_a_pushed_delta_read_over_a_let_go_base_is_not_yet_and_noted_for_the_push() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let repository = git_repository_on(&daemon, "pushed-delta-away");
  let (first, objects) = flat_commit(THIN_TREE_FILES, "base", None);
  let pack = pack_of_objects(&objects);
  let create = request(
    &[("", &first.to_string(), b"refs/heads/main")],
    CAPABILITIES,
    &pack,
  );
  let (created, _) = pushed_in_steps(&daemon, repository, &create).unwrap();
  assert_eq!(reasons(&created), [b"ok"]);
  assert!(
    derivation_ended(&daemon, repository),
    "the create's derivation ended"
  );
  let (thin, (tree_id, tree)) = thin_tree_entries(&objects[1].1);
  let (read, noted, shared) = crate::daemon::observe_first(&daemon, move |state| {
    let _ = let_go_by_hand(state, &pack);
    if let Some((content, store)) = state.vcs_stores.git(repository) {
      let _ = store.repository.let_go_recent(content);
    }
    let mut push = slates_git::store::Push::new(ObjectFormat::Sha1);
    crate::vcs_store::within_budget(state, 0, |stores| {
      let content = stores.content_mut().expect("the content store");
      push.extend_pack(content, &thin.0).expect("the pack put");
    });
    let naming = slates_git::store::GitNaming {
      format: ObjectFormat::Sha1,
    };
    let (content, store) = state.vcs_stores.git_ref(repository).expect("the git store");
    for (offset, kind, bytes, depth) in &thin.1 {
      let incoming = slates_git::store::Incoming {
        kind: *kind,
        claimed: None,
        content: bytes,
        depth: *depth,
      };
      push
        .admit_placed::<_, std::convert::Infallible>(content, &naming, (incoming, *offset))
        .expect("admitted");
    }
    let waits = slates_git::away::Waits::default();
    let objects = slates_git::store::views::PushedObjects::new(&store.repository, content, &push)
      .noting(&waits);
    let key = slates_merge::push::ObjectKey::new(tree_id.as_bytes()).expect("its key");
    let read = slates_merge::push::PushObjects::tree(&objects, key).map(|entries| entries.len());
    let _ = tree;
    let shared = store.repository.peek_waiting().is_some();
    (read, waits.peek().is_some(), shared)
  });
  daemon.stop();
  assert_eq!(
    read,
    Err(slates_merge::push::Unavailable::NotYet),
    "not yet over the let-go base"
  );
  assert!(noted, "the let-go noted in the push's own slot");
  assert!(!shared, "nothing on the repository's shared slot");
}

/// The thin pack of [`thin_update_over_a_create`]'s update over the create's tree `base`: its bytes and each entry's
/// offset, type, whole bytes and delta depth (the new tree a REF_DELTA against `base`, which the pack does not carry);
/// and the new tree's id and bytes.
#[allow(clippy::type_complexity)]
fn thin_tree_entries(
  base: &[u8],
) -> (
  (
    Vec<u8>,
    Vec<(u64, slates_git::object_name::Kind, Vec<u8>, u64)>,
  ),
  (ObjectId, Vec<u8>),
) {
  use slates_git::object_name::{Kind, name_of};
  let blob = b"added\n".to_vec();
  let mut tree = base.to_vec();
  tree.extend_from_slice(b"100644 zz\0");
  tree.extend_from_slice(
    name_of(ObjectFormat::Sha1, Kind::Blob, &blob)
      .unwrap()
      .as_bytes(),
  );
  let tree_id = name_of(ObjectFormat::Sha1, Kind::Tree, &tree).unwrap();
  let delta = slates_git::store::delta_of(base, &tree).expect("a delta shorter than the tree");
  let base_id = name_of(ObjectFormat::Sha1, Kind::Tree, base).unwrap();
  let entries = [
    (Entry::Ref(base_id), delta, Kind::Tree, tree.clone(), 1u64),
    (
      Entry::Whole(Kind::Blob),
      blob.clone(),
      Kind::Blob,
      blob,
      0u64,
    ),
  ];
  let laid: Vec<(Entry, Vec<u8>)> = entries
    .iter()
    .map(|(entry, data, ..)| (*entry, data.clone()))
    .collect();
  let (pack, offsets) = entries_pack_at(&laid);
  let objects = entries
    .into_iter()
    .zip(offsets)
    .map(|((_, _, kind, bytes, depth), offset)| (offset, kind, bytes, depth))
    .collect();
  ((pack, objects), (tree_id, tree))
}

/// B5's healed path, kept as its net: on one push's own path its reads keep the pushed tree its checks resolved, so the
/// verdict's build reads it kept. Do: [`b1_a_thin_pushs_check_brings_its_trees_let_go_base_back_and_lands`]'s update,
/// every window of the first push's pack let go once its verdicts are being decided ([`LetGoAt::Deciding`]). Expect:
/// `ok`.
#[test]
fn b5_a_verdicts_build_of_a_pushed_delta_over_a_let_go_base_lands() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let (repository, update, pack) = thin_update_over_a_create(&daemon, "thin-verdict-away");
  let (updated, _, _, _) = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      let_go_when(repository, &update, (&pack, LetGoAt::Deciding, Meddle::Not)).await
    },
    HISTORY_PATIENCE,
  )
  .unwrap();
  let refused = crate::daemon::observe_first(&daemon, bring_backs_refused);
  daemon.stop();
  assert_eq!(
    reasons(&updated),
    [b"ok"],
    "{:?}; bring-backs refused, past patience, unanswered: {refused:?}",
    updated.outcomes
  );
}

/// B3's healed path, kept as its net (main's ruling of 2026-11-26): a create at a commit a green holds is made at that
/// green (A-753), no base search read. Do: create `main` at `C2` over `C1` over `C0`, `C0`'s window apart from `C1`'s
/// ([`three_commit_create`]); let every window go in the next push's task; create `refs/heads/x` at `C1`, the empty
/// pack stock git sends for a commit the server holds. Expect: `ok`, what the push read brought back by its own driver.
#[test]
fn b3_a_create_at_a_commit_a_green_holds_lands_over_let_go_windows() {
  let (created, driven, refused) = pushed_over_a_let_go("let-go-held-create", |window| {
    let (create, pack, (zero, one)) = three_commit_create(window, Apart::Zero);
    let request = request(
      &[("", &one.to_string(), b"refs/heads/x")],
      CAPABILITIES,
      empty_pack(),
    );
    ((create, pack, zero), request)
  });
  assert_eq!(
    reasons(&created),
    [b"ok"],
    "{:?}; bring-backs refused, past patience, unanswered: {refused:?}",
    created.outcomes
  );
  assert!(
    driven > 0,
    "the push's own driver brought back what it read"
  );
}

/// B3's healed path, kept as its net: a create's search back for its base reads its commits' parents from the index's
/// rows, never their bytes. Do: [`b3_a_create_at_a_commit_a_green_holds_lands_over_let_go_windows`]'s create with
/// `C1`'s window apart from `C2`'s; let every window go; create `refs/heads/x` at a new commit over `C1`, its pack that
/// commit's objects. Expect: `ok`.
#[test]
fn b3_a_create_whose_base_search_runs_over_a_let_go_commit_lands() {
  let (created, _, refused) = pushed_over_a_let_go("let-go-base-search", |window| {
    let (create, pack, (_, one)) = three_commit_create(window, Apart::One);
    let (new, objects) = flat_commit(1, "over one", Some(one));
    let request = request(
      &[("", &new.to_string(), b"refs/heads/x")],
      CAPABILITIES,
      &pack_of_objects(&objects),
    );
    ((create, pack, one), request)
  });
  assert_eq!(
    reasons(&created),
    [b"ok"],
    "{:?}; bring-backs refused, past patience, unanswered: {refused:?}",
    created.outcomes
  );
}

/// Which of [`three_commit_create`]'s commits lies past its filler blob, in a window apart from the commits before it.
#[derive(Clone, Copy)]
enum Apart {
  /// `C0`, its window apart from `C1`'s.
  Zero,
  /// `C1` (and `C0` with it), its window apart from `C2`'s.
  One,
}

/// A create of `main` at `C2` over `C1` over `C0`, each a commit of one file, the pack laid in that order with a filler
/// blob of [`FILLER_WINDOWS`] content store windows (each `window` bytes) of bytes that do not compress before the
/// commit `apart` names: the request, its pack, and `C0`'s and `C1`'s ids.
fn three_commit_create(window: usize, apart: Apart) -> (Vec<u8>, Vec<u8>, (ObjectId, ObjectId)) {
  use slates_git::object_name::Kind;
  let (zero, under) = flat_commit(1, "zero", None);
  let (one, middle) = flat_commit(1, "one", Some(zero));
  let (two, mut objects) = flat_commit(1, "two", Some(one));
  let filler = (
    Kind::Blob,
    crate::vcs_store::tests::incompressible(window * FILLER_WINDOWS),
  );
  match apart {
    Apart::Zero => {
      objects.extend(middle);
      objects.push(filler);
    }
    Apart::One => {
      objects.push(filler);
      objects.extend(middle);
    }
  }
  objects.extend(under);
  let pack = pack_of_objects(&objects);
  let create = request(
    &[("", &two.to_string(), b"refs/heads/main")],
    CAPABILITIES,
    &pack,
  );
  (create, pack, (zero, one))
}

/// B3 of the landed let-go's lift (main's order of 2026-11-26; w-git's read sweep: the admission's reads,
/// `admitting.rs` through `Repository::bytes_of`, refused on a let-go window, and the server's `admission_turn` took
/// the refusal as ready, so the append's own admission answered it). Do: create `main` at `C1` and `side` at `S`, both
/// over `C0`, `S`'s commit in a window of its own past a filler blob ([`branched_create`]); let every window go in the
/// next push's task ([`pushed_over_a_let_go`]); then move `main` to a merge of `C1` and `S`, its pack the merge and its
/// tree. The admission's walk of what the move brings reads `S`, which `main` has not reached, through its let-go
/// window; the command's preparation never reads it (it builds the merge's tree, whose files are `C1`'s and `S`'s
/// blobs). Expect: `ok`, the push's own driver bringing the window back. Red before: `ng refs/heads/main`, the append's
/// admission refusing what the admission's turn had answered ready.
#[test]
fn b3_a_merge_whose_admission_walks_a_let_go_parent_brings_it_back_and_lands() {
  let (moved, driven, refused) = pushed_over_a_let_go("let-go-admission-walk", |window| {
    let (create, pack, (one, side), files) = branched_create(window);
    let (merge, objects) = merge_of((one, side), files);
    let request = request(
      &[(&one.to_string(), &merge.to_string(), b"refs/heads/main")],
      CAPABILITIES,
      &pack_of_objects(&objects),
    );
    ((create, pack, side), request)
  });
  assert_eq!(
    reasons(&moved),
    [b"ok"],
    "{:?}; bring-backs refused, past patience, unanswered: {refused:?}",
    moved.outcomes
  );
  assert!(driven > 0, "the push's own driver brought the window back");
}

/// [`branched_create`]'s request, its pack, `C1`'s and `S`'s ids, and the ids of `C1`'s and `S`'s blobs.
type BranchedCreate = (Vec<u8>, Vec<u8>, (ObjectId, ObjectId), (ObjectId, ObjectId));

/// A create of `main` at `C1` and `side` at `S`, each a commit of one file over `C0`, the pack laid `C1`'s objects,
/// `S`'s tree and blob, a filler blob of [`FILLER_WINDOWS`] content store windows (each `window` bytes) of bytes that
/// do not compress, then `S`'s commit and `C0`'s objects, so `S`'s commit lies in no window its files do: the request,
/// its pack, `C1`'s and `S`'s ids, and the ids of `C1`'s and `S`'s blobs.
fn branched_create(window: usize) -> BranchedCreate {
  use slates_git::object_name::{Kind, name_of};
  let (zero, under) = flat_commit(1, "zero", None);
  let (one, mut objects) = flat_commit(1, "one", Some(zero));
  let (side, mut sided) = flat_commit(1, "side", Some(zero));
  let blob_of = |objects: &[(Kind, Vec<u8>)]| {
    let (_, blob) = objects
      .iter()
      .find(|(kind, _)| *kind == Kind::Blob)
      .unwrap();
    name_of(ObjectFormat::Sha1, Kind::Blob, blob).unwrap()
  };
  let files = (blob_of(&objects), blob_of(&sided));
  let side_commit = sided.remove(0);
  objects.extend(sided);
  objects.push((
    Kind::Blob,
    crate::vcs_store::tests::incompressible(window * FILLER_WINDOWS),
  ));
  objects.push(side_commit);
  objects.extend(under);
  let pack = pack_of_objects(&objects);
  let create = request(
    &[
      ("", &one.to_string(), b"refs/heads/main"),
      ("", &side.to_string(), b"refs/heads/side"),
    ],
    CAPABILITIES,
    &pack,
  );
  (create, pack, (one, side), files)
}

/// A merge of `C1` and `S` (`parents`) whose tree holds `C1`'s file as `f00000` and `S`'s as `g` (`files`, their blobs'
/// ids): its id and its objects (the merge, its tree), the blobs the repository holds.
fn merge_of(
  (one, side): (ObjectId, ObjectId),
  (first, second): (ObjectId, ObjectId),
) -> (ObjectId, Vec<(slates_git::object_name::Kind, Vec<u8>)>) {
  use slates_git::object_name::{Kind, name_of};
  let mut tree = b"100644 f00000\0".to_vec();
  tree.extend_from_slice(first.as_bytes());
  tree.extend_from_slice(b"100644 g\0");
  tree.extend_from_slice(second.as_bytes());
  let tree_id = name_of(ObjectFormat::Sha1, Kind::Tree, &tree).unwrap();
  let commit = format!(
    "tree {tree_id}\nparent {one}\nparent {side}\nauthor A <a@example.com> 1700000002 +0000\n\
     committer A <a@example.com> 1700000002 +0000\n\nmerge side\n"
  )
  .into_bytes();
  let merge = name_of(ObjectFormat::Sha1, Kind::Commit, &commit).unwrap();
  (merge, vec![(Kind::Commit, commit), (Kind::Tree, tree)])
}

/// On a repository `name` of `daemon`: `main` created, `ok`, at a commit of a flat tree of [`THIN_TREE_FILES`] files,
/// then the request updating it to a commit whose tree adds a file, sent as git sends a thin pack (the tree a REF_DELTA
/// against the first tree, which the pack does not carry): the repository, that request, and the create's pack.
fn thin_update_over_a_create(
  daemon: &crate::Daemon,
  name: &str,
) -> (RepositoryId, Vec<u8>, Vec<u8>) {
  use slates_git::object_name::{Kind, name_of};
  let repository = git_repository_on(daemon, name);
  let (first, objects) = flat_commit(THIN_TREE_FILES, "base", None);
  let pack = pack_of_objects(&objects);
  let create = request(
    &[("", &first.to_string(), b"refs/heads/main")],
    CAPABILITIES,
    &pack,
  );
  let (created, _) = pushed_in_steps(daemon, repository, &create).unwrap();
  assert_eq!(reasons(&created), [b"ok"]);
  let base_tree = objects[1].1.clone();
  let blob = b"added\n".to_vec();
  let mut tree = base_tree.clone();
  tree.extend_from_slice(b"100644 zz\0");
  tree.extend_from_slice(
    name_of(ObjectFormat::Sha1, Kind::Blob, &blob)
      .unwrap()
      .as_bytes(),
  );
  let tree_id = name_of(ObjectFormat::Sha1, Kind::Tree, &tree).unwrap();
  let commit = format!(
    "tree {tree_id}\nparent {first}\nauthor A <a@example.com> 1700000001 +0000\n\
     committer A <a@example.com> 1700000001 +0000\n\nadded\n"
  )
  .into_bytes();
  let second = name_of(ObjectFormat::Sha1, Kind::Commit, &commit).unwrap();
  let thin = thin_tree_pack((&commit, &blob), (&base_tree, &tree));
  let update = request(
    &[(&first.to_string(), &second.to_string(), b"refs/heads/main")],
    CAPABILITIES,
    &thin,
  );
  (repository, update, pack)
}

/// A thin pack of `commit` and `blob` whole and `tree` a REF_DELTA against `base`, which it does not carry, its data in
/// stored zlib blocks, as git's client sends a push over a history the server holds.
fn thin_tree_pack((commit, blob): (&[u8], &[u8]), (base, tree): (&[u8], &[u8])) -> Vec<u8> {
  use slates_git::object_name::{Kind, name_of};
  let delta = slates_git::store::delta_of(base, tree).expect("a delta shorter than the tree");
  let base = name_of(ObjectFormat::Sha1, Kind::Tree, base).unwrap();
  entries_pack(&[
    (Entry::Whole(Kind::Commit), commit.to_vec()),
    (Entry::Ref(base), delta),
    (Entry::Whole(Kind::Blob), blob.to_vec()),
  ])
}

/// How [`entries_pack`] writes an entry.
#[derive(Clone, Copy)]
enum Entry {
  /// Whole, of this type.
  Whole(slates_git::object_name::Kind),
  /// A REF_DELTA against the object of this name.
  Ref(ObjectId),
  /// An OFS_DELTA against the entry written this many places before it in the list.
  Ofs(usize),
}

/// A pack of `entries`, each its data in stored zlib blocks, in order.
fn entries_pack(entries: &[(Entry, Vec<u8>)]) -> Vec<u8> {
  entries_pack_at(entries).0
}

/// [`entries_pack`], with where each entry begins in it.
fn entries_pack_at(entries: &[(Entry, Vec<u8>)]) -> (Vec<u8>, Vec<u64>) {
  entries_pack_in(ObjectFormat::Sha1, entries)
}

/// [`entries_pack_at`] of objects of `format`.
fn entries_pack_in(format: ObjectFormat, entries: &[(Entry, Vec<u8>)]) -> (Vec<u8>, Vec<u64>) {
  use slates_git::entry::{self, Header, Representation};
  let mut pack = Vec::new();
  let count = u32::try_from(entries.len()).unwrap();
  let mut writer = slates_git::pack::Writer::new(format, count, &mut pack);
  let mut at = entry::PACK_HEADER_LEN;
  let mut begun: Vec<u64> = Vec::new();
  for (written, data) in entries {
    let representation = match *written {
      Entry::Whole(kind) => Representation::Whole(kind),
      Entry::Ref(base) => Representation::RefDelta { base },
      Entry::Ofs(back) => Representation::OfsDelta {
        base: begun[begun.len() - back],
      },
    };
    let header = Header {
      representation,
      size: u64::try_from(data.len()).unwrap(),
    };
    let zlib = stored_zlib(data);
    begun.push(at);
    entry::write(header, at, &mut writer).unwrap();
    slates_git::out::Out::put(&mut writer, &zlib);
    at += entry::written_len(header, at).unwrap() + u64::try_from(zlib.len()).unwrap();
  }
  writer.finish().unwrap();
  (pack, begun)
}

/// What another reader of the repository does at the push's first stop after its let-go, in [`let_go_at_its_checks`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Meddle {
  /// Nothing: the push's driver brings the window back, as an edge's.
  Not,
  /// It brings the window back first and lets it go again before the push's next step
  /// ([`another_reader_brings_back_and_lets_go`]).
  LetGoAgain,
  /// It clears the repository's note of a miss, as a derivation's turn does at its start (`git_derive::turn`, "a miss
  /// an earlier step left noted is not this turn's"), before the push's driver looks.
  NoteCleared,
}

/// `request` pushed to `repository` by its owner from a task of its shard, driven as an edge drives it (each turn's
/// let-go window brought back at once, [`driven_bring_back`], then its homing carried), every window of `let_go` let
/// go by hand ([`let_go_by_hand`]) once the push's pack is read and its checks are due, and the first stop after that
/// met by `meddle`. What was received, the windows brought back at the let-go and at the end, and whether the meddling
/// was done at a stop.
async fn let_go_at_its_checks(
  repository: RepositoryId,
  request: &[u8],
  (let_go, meddle): (&[u8], Meddle),
) -> Result<(Received, (u64, u64), bool, u64), String> {
  let_go_when(repository, request, (let_go, LetGoAt::Checks, meddle)).await
}

/// When [`let_go_when`] lets the first push's pack go.
#[derive(Clone, Copy)]
enum LetGoAt {
  /// Once the push's pack is read and its checks are due.
  Checks,
  /// Once the object of this name is admitted to the push's quarantine.
  Admitted(ObjectId),
  /// Before the push began: its test let the pack go itself, and `let_go` is empty.
  Already,
  /// Once the push's pack is checked and sealed and its verdicts are being decided.
  Deciding,
}

/// [`let_go_at_its_checks`], the pack let go at `at`.
async fn let_go_when(
  repository: RepositoryId,
  request: &[u8],
  (let_go, at, meddle): (&[u8], LetGoAt, Meddle),
) -> Result<(Received, (u64, u64), bool, u64), String> {
  let (_, mut push) = on_state(|state| started(state, repository));
  for piece in request.chunks(PIECE) {
    on_state(|state| push.input(state, piece)).map_err(|failed| format!("{failed:?}"))?;
  }
  on_state(|state| push.end(state)).map_err(|failed| format!("{failed:?}"))?;
  let mut at_let_go = None;
  let mut meddled = meddle == Meddle::Not;
  let mut driven = 0u64;
  let mut answer = Vec::new();
  let received = loop {
    if at_let_go.is_none() && is_due(&push, at) {
      at_let_go = Some(on_state(|state| {
        if !let_go.is_empty() {
          let _ = let_go_by_hand(state, let_go);
        }
        brought_back_count(state)
      }));
    }
    let step = on_state(|state| push.answer_step(state, &mut answer))
      .map_err(|failed| format!("a step failed: {failed:?}"))?;
    match step {
      Answering::Answered(received) => break *received,
      Answering::Turned => {
        if at_let_go.is_some() && !meddled {
          meddled = meddled_at_a_stop(&mut push, repository, meddle).await;
        } else {
          driven = driven.saturating_add(logged_bring_back(&mut push, repository).await);
        }
        slates_rt::futures::yield_now().await;
        carry_awaited(&mut push).await?;
      }
      #[cfg(unix)]
      step @ Answering::Hook(_) => return Err(format!("no hook runs here: {step:?}")),
    }
  };
  dropped_in_a_step(push);
  let at_let_go = at_let_go.ok_or("the push's checks were never due")?;
  let after = on_state(|state| brought_back_count(state));
  Ok((
    received,
    (at_let_go, after),
    meddled && meddle != Meddle::Not,
    driven,
  ))
}

/// Whether `push` is where `at` lets the first push's pack go.
fn is_due(push: &ReceivePack, at: LetGoAt) -> bool {
  match at {
    LetGoAt::Checks => push.session.is_checking() && !push.session.is_resolving(),
    LetGoAt::Admitted(id) => push
      .quarantine
      .as_ref()
      .is_some_and(|quarantine| quarantine.quarantine().object(&id).is_some()),
    LetGoAt::Already => true,
    LetGoAt::Deciding => matches!(push.answer, super::AnswerState::Deciding(_)),
  }
}

/// The let-go window the push's last step met and noted for its driver in the push's own slot, left as it is.
fn noted_wait(
  push: &ReceivePack,
  _repository: RepositoryId,
) -> Option<slates_git::store::packed::Waited> {
  push.waits.peek()
}

/// The push's driver's bring-back after a step, as the edges do it: the window the step met brought back at once from
/// the push's own slot, before anything else on the shard runs.
async fn driven_bring_back(push: &mut ReceivePack, _repository: RepositoryId) {
  push.bring_back_waited().await;
}

/// [`driven_bring_back`], each stop printed (libtest shows it for a failing test alone: what main's runs under load
/// read; main's order of 2026-11-26, a cause shown, never guessed): its offset and let-go number, and the windows
/// brought back before and after with the bring-backs refused. The windows it brought back of one the push noted.
async fn logged_bring_back(push: &mut ReceivePack, repository: RepositoryId) -> u64 {
  let noted = noted_wait(push, repository).map(|waited| {
    on_state(|state| {
      let number = state
        .vcs_stores
        .content()
        .and_then(|content| content.away_number(&waited.pack, waited.len, waited.offset));
      (waited.offset, number)
    })
  });
  let before = on_state(|state| brought_back_count(state));
  driven_bring_back(push, repository).await;
  if noted.is_none() {
    return 0;
  }
  let after = on_state(|state| (brought_back_count(state), bring_backs_refused(state)));
  eprintln!("b1 stop: (offset, let-go number) {noted:?}; brought back {before} -> {after:?}");
  after.0.saturating_sub(before)
}

/// `meddle` done at the push's stop, then its driver's bring-back: whether the step stopped (a window noted for the
/// driver), so the meddling met a stop; where it did not, the driver's bring-back alone, as an edge's.
async fn meddled_at_a_stop(
  push: &mut ReceivePack,
  repository: RepositoryId,
  meddle: Meddle,
) -> bool {
  let Some(waited) = noted_wait(push, repository) else {
    driven_bring_back(push, repository).await;
    return false;
  };
  match meddle {
    Meddle::Not => driven_bring_back(push, repository).await,
    Meddle::LetGoAgain => another_reader_brings_back_and_lets_go(push, repository, waited).await,
    Meddle::NoteCleared => {
      on_state(|state| {
        if let Some((_, store)) = state.vcs_stores.git(repository) {
          let _ = store.repository.waiting();
        }
      });
      driven_bring_back(push, repository).await;
    }
  }
  true
}

/// `waited` brought back as the product's drivers bring a window back: asked again where the node's store did not
/// answer within the read-through's patience (`ReadThroughRefused::Unanswered`, a load's legitimate answer: main's run
/// 10 of 16 under 12 burners), at most as many asks as the test's own patience holds of it ([`HISTORY_PATIENCE`] over
/// `read_through::PATIENCE_NS`). The last answer, and how many asks it took.
async fn brought_back_asking_again(
  waited: slates_git::store::packed::Waited,
) -> (
  Result<Option<(slates_vcs::ContentId, u64)>, crate::vcs_store::read_through::ReadThroughRefused>,
  u64,
) {
  let patience = u64::try_from(HISTORY_PATIENCE.as_nanos()).unwrap_or(u64::MAX);
  let most = (patience / crate::vcs_store::read_through::PATIENCE_NS.max(1)).max(1);
  let mut asks = 0u64;
  loop {
    asks += 1;
    let brought = crate::vcs_store::read_through::bring_back_window(waited).await;
    let unanswered = matches!(
      brought,
      Err(crate::vcs_store::read_through::ReadThroughRefused::Unanswered { .. })
    );
    if !unanswered || asks >= most {
      // The other reader's pin drops here: it has read the window when it lets it go again.
      return (
        brought.map(|brought| brought.map(|brought| (brought.window, brought.len))),
        asks,
      );
    }
  }
}

/// The interleaving a concurrent reader makes (a derivation, which lets go at its end the windows it brought back),
/// forced: `waited`, the window the push's step met and noted, is brought back by another reader first
/// (`read_through::bring_back_window`); the push's driver then finds it back and brings nothing
/// ([`driven_bring_back`]); then the other reader lets it go again, as a landed window (`vcs_store::let_go_read`).
async fn another_reader_brings_back_and_lets_go(
  push: &mut ReceivePack,
  repository: RepositoryId,
  waited: slates_git::store::packed::Waited,
) {
  let (brought, asks) = brought_back_asking_again(waited).await;
  let Ok(Some((window, _))) = brought else {
    panic!("the other reader brought the window back, in {asks} asks: {brought:?}");
  };
  driven_bring_back(push, repository).await;
  let let_go = on_state(|state| {
    crate::vcs_store::within_budget(state, 0, |stores| {
      if let Some(content) = stores.content_mut() {
        content.mark_landed(&window);
      }
    });
    crate::vcs_store::let_go_read(state, &window).is_ok()
  });
  assert!(let_go, "the other reader let the window go again");
}

/// Main 01a20182's ruling of 2026-11-24 (w-hg's sweep of the bring-back sites: a write path's bring-back never let go).
/// Do: push a line of [`PACED_HISTORY`] commits, let its pack's windows go by hand before it is derived, then derive it
/// as a fetch's request does (`git_derive::derive_for_read`). Expect: every window let go first; the derivation brought
/// windows back to read them (so it is the bring-back this measures); and once it ended, none of the pack's windows held
/// (its bring-backs let go again, `vcs_store.read_through.write_path_let_go`). Red before: the windows it brought back
/// stayed held.
#[test]
fn a_derivation_lets_go_the_windows_it_brought_back_once_it_ends() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let repository = git_repository_on(&daemon, "derive-brought-back");
  let pack = paced_line_pushed_on(&daemon, repository);
  let (windows, let_go_first) = crate::daemon::observe_first(&daemon, move |state| {
    let windows = let_go_by_hand(state, &pack);
    let held = held_of(state, &windows);
    (windows, held)
  });
  let brought_before = crate::daemon::observe_first(&daemon, |state| brought_back_count(state));
  derived_for_read(&daemon, repository);
  let (brought, held_after) = crate::daemon::observe_first(&daemon, move |state| {
    (
      brought_back_count(state) - brought_before,
      held_of(state, &windows),
    )
  });
  daemon.stop();
  assert_eq!(let_go_first, 0, "every window let go first");
  assert!(
    brought > 0,
    "the derivation brought windows back: {brought}"
  );
  assert_eq!(
    held_after, 0,
    "the windows it brought back let go again once it ended"
  );
}

/// Shape: the longest the clone-thrash red waits for its derivation, in seconds: a thrash never ends, so the red fails
/// at this wait rather than hanging the suite; a derivation that ends takes well under a second.
const THRASH_WAIT_SECONDS: u64 = 120;

/// Shape: the commits of [`spread_line_pushed_on`]'s line, each half a window from the next: a pack of eight windows,
/// enough that a grant of half of it binds.
const SPREAD_COMMITS: usize = 16;

/// A line of [`SPREAD_COMMITS`] commits pushed as one create to `repository`, each commit's one file half a content
/// window of noise stored as it is, so the commits a derivation reads lie across the pack's windows: the pack it
/// landed.
fn spread_line_pushed_on(daemon: &crate::Daemon, repository: RepositoryId) -> Vec<u8> {
  use slates_git::object_name::{Kind, name_of};
  let window = crate::daemon::observe_first(daemon, |state| {
    state
      .vcs_stores
      .content()
      .map_or(1 << 18, slates_vcs::ContentStore::window)
  });
  let noise = crate::test_store::noise(window / 2);
  let mut objects = Vec::new();
  let mut parent: Option<ObjectId> = None;
  for at in 0..SPREAD_COMMITS {
    let mut blob = format!("spread {at}\n").into_bytes();
    blob.extend_from_slice(&noise);
    let blob_id = name_of(ObjectFormat::Sha1, Kind::Blob, &blob).unwrap();
    let mut tree = b"100644 noise\0".to_vec();
    tree.extend_from_slice(blob_id.as_bytes());
    let tree_id = name_of(ObjectFormat::Sha1, Kind::Tree, &tree).unwrap();
    let parent_line = parent
      .map(|parent| format!("parent {parent}\n"))
      .unwrap_or_default();
    let commit = format!(
      "tree {tree_id}\n{parent_line}author A <a@example.com> 1700000000 +0000\n\
       committer A <a@example.com> 1700000000 +0000\n\nspread {at}\n"
    )
    .into_bytes();
    parent = Some(name_of(ObjectFormat::Sha1, Kind::Commit, &commit).unwrap());
    objects.extend([
      (Kind::Commit, commit),
      (Kind::Tree, tree),
      (Kind::Blob, blob),
    ]);
  }
  let head = parent.unwrap().to_string();
  let created = [("", head.as_str(), b"refs/heads/main".as_slice())];
  let pack = pack_of_objects(&objects);
  let received = pushed_on(daemon, repository, &request(&created, CAPABILITIES, &pack));
  assert_eq!(reasons(&received), [b"ok".to_vec()]);
  pack
}

/// Another reader of a pack, as a clone's upload reads it while the derivation runs: every turn of the shard until the
/// derivation counted past `derived_before` ends (or [`THRASH_WAIT_SECONDS`] pass), it reads each of `windows` resident
/// (`ContentStore::bytes_of` notes the read whether or not the window storage lends its bytes), so the windows a
/// derivation holds are read again while its bring-back waits on the node's store.
async fn reading_alongside(windows: Vec<slates_vcs::ContentId>, derived_before: u64) {
  let began = std::time::Instant::now();
  let limit = std::time::Duration::from_secs(THRASH_WAIT_SECONDS);
  loop {
    let ended = crate::state::with_state(|state| {
      if let Some(content) = state.vcs_stores.content() {
        for window in &windows {
          if !content.is_away(window) {
            let _ = content.bytes_of(window);
          }
        }
      }
      derive_counts(state).1 > derived_before
    })
    .unwrap_or(true);
    if ended || began.elapsed() > limit {
      return;
    }
    slates_rt::futures::yield_now().await;
  }
}

/// What [`derived_past_grant`] saw: whether the derivation ended, the versions it derived, the bytes it brought back,
/// the pack's bytes, and the pinned windows the read-backs' let-go passed over (`read_backs::PINNED_KEPT`).
type PastGrant = (bool, u64, u64, u64, u64);

/// A line of [`SPREAD_COMMITS`] commits pushed to a repository named `name` ([`spread_line_pushed_on`]), its windows
/// let go by hand, the repository granted `grant` of (its pack's bytes, a window's bytes) and no spare
/// (`grants::granted_by_hand`), then derived as a fetch's request does, another reader reading the pack's resident
/// windows every turn where `alongside` ([`reading_alongside`]); waited for at most [`THRASH_WAIT_SECONDS`].
fn derived_past_grant(name: &str, grant: fn(u64, u64) -> u64, alongside: bool) -> PastGrant {
  use crate::vcs_share::read_backs::PINNED_KEPT;
  use crate::vcs_store::read_through::BROUGHT_BACK_BYTES;
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let repository = git_repository_on(&daemon, name);
  let pack = spread_line_pushed_on(&daemon, repository);
  let pack_bytes = u64::try_from(pack.len()).unwrap();
  let count = |state: &ShardState, name: &str| state.refusals.get(name).copied().unwrap_or(0);
  let (windows, before) = crate::daemon::observe_first(&daemon, move |state| {
    let windows = let_go_by_hand(state, &pack);
    let window = u64::try_from(state.vcs_stores.content().unwrap().window()).unwrap();
    crate::vcs_share::grants::granted_by_hand(state, repository, grant(pack_bytes, window));
    let counted = (count(state, BROUGHT_BACK_BYTES), count(state, PINNED_KEPT));
    (windows, (counted, derive_counts(state).1))
  });
  assert!(
    windows.len() >= 4,
    "a pack of {} windows: too few for a grant of half of it to bind",
    windows.len()
  );
  let (done, finished) = std::sync::mpsc::channel();
  crate::daemon::observe_first(&daemon, move |_| {
    if alongside {
      let reader = slates_rt::futures::spawn(reading_alongside(windows, before.1)).unwrap();
      slates_rt::futures::detach(reader).unwrap();
    }
    let task = slates_rt::futures::spawn(async move {
      crate::vcs_store::git_derive::derive_for_read(repository).await;
      let _ = done.send(());
    })
    .unwrap();
    slates_rt::futures::detach(task).unwrap();
  });
  let ended = finished
    .recv_timeout(std::time::Duration::from_secs(THRASH_WAIT_SECONDS))
    .is_ok();
  let (brought, kept, derived) = crate::daemon::observe_first(&daemon, move |state| {
    (
      count(state, BROUGHT_BACK_BYTES) - before.0.0,
      count(state, PINNED_KEPT) - before.0.1,
      derive_counts(state).1 - before.1,
    )
  });
  if ended {
    daemon.stop();
  }
  (ended, derived, brought, pack_bytes, kept)
}

/// Asserts the derivation [`derived_past_grant`] saw ended and derived its one version, having brought back no more
/// than its pack's bytes (each window at most once).
fn assert_derived_bringing_each_window_back_at_most_once(
  (ended, derived, brought, pack_bytes, _): PastGrant,
) {
  assert!(
    ended && derived == 1,
    "the derivation ended ({ended}) and derived ({derived}), {brought} bytes brought back of a {pack_bytes}-byte pack"
  );
  assert!(brought > 0, "the derivation brought windows back");
  assert!(
    brought <= pack_bytes,
    "{brought} bytes brought back of a {pack_bytes}-byte pack: a window brought back twice"
  );
}

/// git/git v2.0.0's clone thrash (main 01a20182's note of 2026-11-28 04:41; w-perf's reading of
/// `read_backs::let_go_past`). Do: as [`derived_past_grant`], the repository granted half its pack, another reader
/// reading the pack's resident windows every turn (as a clone's upload does). Expect: it derives, having brought back
/// no more bytes than the pack's (each window at most once). Red before, both guards removed: a window brought back
/// kept the read count of the derivation's miss, before its wait on the node's store, and the other reader's reads
/// meanwhile made every other window warmer; so once the read-backs passed the grant each one was let go as it came
/// back, before the derivation read it, and was brought back again. Each guard alone holds it: the window's pin
/// (`read_through::Reading`) keeps it from the let-go, and its fresh tick (`ContentStore::bring_back`) makes it the
/// warmest.
#[test]
fn a_derivation_over_a_pack_past_its_grant_brings_each_window_back_at_most_once() {
  let seen = derived_past_grant("derive-past-grant", |pack, _| pack / 2, true);
  assert_derived_bringing_each_window_back_at_most_once(seen);
}

/// Main 01a20182's ruling of 2026-11-28 07:38 (w-git's sibling: a grant under one window): a git reader holds what it
/// brought back until it has read it. Do: as [`derived_past_grant`], the repository granted half a window, so every
/// bring-back takes it past its bound and the read-backs' let-go runs at once. Expect: it derives, each window brought
/// back at most once; the let-go passed over the window pinned for its read (`read_backs::PINNED_KEPT` moved). Red
/// before, the pin removed: the let-go took the window just brought back at once, the fresh tick no help with nothing
/// else to let go, and the derivation brought it back again without end.
#[test]
fn a_derivation_granted_under_one_window_reads_each_window_it_brings_back() {
  let seen = derived_past_grant("derive-under-window", |_, window| window / 2, false);
  let kept = seen.4;
  assert_derived_bringing_each_window_back_at_most_once(seen);
  assert!(
    kept > 0,
    "the let-go passed over the window pinned for its read"
  );
}

/// What a derivation's pace allowed: its wall time, the step's ceiling and quantum.
type Paced = (u64, u64, u64);

/// `repository`'s derivation run as a fetch runs it, a task of the shard, this thread waiting on a channel so nobody else
/// waits there: how long it took, and the ceiling and quantum its turns ran under.
fn derived_for_read(daemon: &crate::Daemon, repository: RepositoryId) -> Paced {
  let (done, finished) = std::sync::mpsc::channel();
  let (ceiling_ns, quantum_ns) = crate::daemon::observe_first(daemon, |state| {
    let quantum = state.config.step_quantum_ns();
    (
      slates_rt::futures::step_ceiling_ns()
        .unwrap_or(quantum)
        .max(quantum),
      quantum,
    )
  });
  let began = std::time::Instant::now();
  crate::daemon::observe_first(daemon, move |_| {
    let task = slates_rt::futures::spawn(async move {
      crate::vcs_store::git_derive::derive_for_read(repository).await;
      let _ = done.send(());
    })
    .unwrap();
    slates_rt::futures::detach(task).unwrap();
  });
  finished.recv().unwrap();
  let took_ns = u64::try_from(began.elapsed().as_nanos()).unwrap_or(u64::MAX);
  (took_ns, ceiling_ns, quantum_ns)
}

/// The pace's rule (A-783, `git_derive::paced`): a turn runs to its ceiling less a quantum unless someone else waits on
/// the shard, so the turns are the work's time over that span, those that yielded to a waiter (counted), and
/// [`PACED_TURNS`] besides; never the history's objects. The bound is the rule, judged at any machine's speed: a slow
/// lane's turns are fewer of its longer time, never a scaled count (`crate::test_lane`: a bound the daemon keeps is
/// never scaled).
fn assert_paced(
  (took_ns, ceiling_ns, quantum_ns): &Paced,
  (before, after): (DeriveCounts, DeriveCounts),
) {
  let (turns, derived, yielded) = (after.0 - before.0, after.1 - before.1, after.2 - before.2);
  assert_eq!(derived, 1);
  let span = ceiling_ns.saturating_sub(*quantum_ns).max(1);
  let filled = took_ns.div_ceil(span);
  assert!(
    turns <= PACED_TURNS + filled + yielded,
    "{turns} turns over {took_ns} ns at a {ceiling_ns} ns ceiling and a {quantum_ns} ns quantum, {yielded} yielded"
  );
}

/// Shape: the files of [`t_p2_an_unborn_default_branchs_first_push_owes_its_tree_and_reads_as_its_commit`]'s first
/// version: enough that building it is many quanta.
const UNBORN_FILES: usize = 1_500;

/// P2 (main's ruling of 2026-11-21 08:10 PST, `BranchChange::UpdateDeferred`; found by use: git/git's unborn master,
/// 4,876 files, built whole in one step at its push). Do: push the unborn default branch `main` at a commit of a flat
/// tree of [`UNBORN_FILES`] files, a step at a time; then reach its green through the door (`green_ready`) and wait for
/// it to be made. Expect: the push `ok`, its build taking at most the one turn its command takes to name the owed
/// push, its green owing the push (an update deferred, counted); once reached, the green made once, holding every file
/// of the commit with its bytes, as the eager update made it.
/// Red before the change: the push built the whole tree in its steps (14,273 quanta) and the green held it at once.
#[test]
fn t_p2_an_unborn_default_branchs_first_push_owes_its_tree_and_reads_as_its_commit() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let (first, objects) = flat_commit(UNBORN_FILES, "unborn", None);
  let repository = git_repository_on(&daemon, "unborn");
  let (repository, green, before) = crate::daemon::observe_first(&daemon, move |state| {
    let green = state
      .db
      .partition()
      .repositories()
      .branch(repository, "main")
      .unwrap();
    (repository, green, state.push_turns)
  });
  let create = request(
    &[("", &first.to_string(), b"refs/heads/main")],
    CAPABILITIES,
    &pack_of_objects(&objects),
  );
  let (created, _) = pushed_in_steps(&daemon, repository, &create).unwrap();
  let (after, owing, deferred) = crate::daemon::observe_first(&daemon, move |state| {
    (
      state.push_turns,
      state.greens.is_owing(&green),
      state
        .refusals
        .get("repository.push.updates_deferred")
        .copied()
        .unwrap_or(0),
    )
  });
  crate::daemon::observe_first(&daemon, move |state| {
    crate::green_ready::green_ready(state, green);
  });
  let began = std::time::Instant::now();
  while crate::daemon::observe_first(&daemon, move |state| state.greens.is_owing(&green))
    && began.elapsed() < std::time::Duration::from_secs(120)
  {}
  let materialized = crate::daemon::observe_first(&daemon, move |state| {
    state
      .refusals
      .get(crate::green_ready::MATERIALIZED)
      .copied()
      .unwrap_or(0)
  });
  let read = crate::daemon::observe_first(&daemon, move |state| files(state, repository, "main"));
  daemon.stop();
  assert_eq!(reasons(&created), [b"ok"]);
  let quanta = (after.more_quanta - before.more_quanta) + (after.turns - before.turns);
  assert_eq!(
    (quanta <= 1, owing, deferred),
    (true, true, 1),
    "the push built nothing, its one turn the create's naming its owed push; its green owes the push ({quanta} quanta)"
  );
  let expected: Vec<(String, Vec<u8>)> = (0..UNBORN_FILES)
    .map(|at| (format!("f{at:05}"), format!("unborn {at}\n").into_bytes()))
    .collect();
  assert_eq!(materialized, 1, "made once, through the door");
  assert_eq!(read, expected, "made as the eager update made it");
}

/// Shape: the files of [`a_green_build_lets_go_the_windows_it_brought_back_once_it_is_made`]'s commit: a few, so its pack
/// is one window or two and the test small.
const BUILT_FILES: usize = 40;

/// Repository `name`'s unborn default branch `main` pushed at a commit of [`BUILT_FILES`] files, so its green owes the
/// push (P2): the repository, the green and the pack it landed.
fn owed_default_pushed(
  daemon: &crate::Daemon,
  name: &'static str,
) -> (RepositoryId, slates_db::catalog::VolumeId, Vec<u8>) {
  let (head, objects) = flat_commit(BUILT_FILES, name, None);
  let repository = git_repository_on(daemon, name);
  let (repository, green) = crate::daemon::observe_first(daemon, move |state| {
    let repositories = state.db.partition().repositories();
    (repository, repositories.branch(repository, "main").unwrap())
  });
  let pack = pack_of_objects(&objects);
  let create = request(
    &[("", &head.to_string(), b"refs/heads/main")],
    CAPABILITIES,
    &pack,
  );
  let (created, _) = pushed_in_steps(daemon, repository, &create).unwrap();
  assert_eq!(reasons(&created), [b"ok"]);
  (repository, green, pack)
}

/// `green` reached through the door (`green_ready`) and waited for until it owes nothing: whether it was made in time.
fn reached_and_made(daemon: &crate::Daemon, green: slates_db::catalog::VolumeId) -> bool {
  crate::daemon::observe_first(daemon, move |state| {
    crate::green_ready::green_ready(state, green);
  });
  let began = std::time::Instant::now();
  while crate::daemon::observe_first(daemon, move |state| state.greens.is_owing(&green)) {
    if began.elapsed() > std::time::Duration::from_secs(120) {
      return false;
    }
  }
  true
}

/// Main 01a20182's ruling of 2026-11-24 (w-hg's sweep: a write path's bring-back never let go; its red for the green
/// build). Do: push the unborn default branch at a commit of [`BUILT_FILES`] files, so its green owes the push; let the
/// pack's windows go by hand; then reach the green through the door and wait for it to be made. Expect: every window let
/// go first; the build brought windows back to read the files (`merge.green.materialize_brought_back`, so it is the
/// bring-back this measures); the green made; and none of the pack's windows held once it was
/// (`vcs_store.read_through.write_path_let_go`). Red before: the windows it brought back stayed held.
#[test]
fn a_green_build_lets_go_the_windows_it_brought_back_once_it_is_made() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let (_, green, pack) = owed_default_pushed(&daemon, "built-brought-back");
  let (windows, held_first) = crate::daemon::observe_first(&daemon, move |state| {
    let windows = let_go_by_hand(state, &pack);
    let held = held_of(state, &windows);
    (windows, held)
  });
  let made = reached_and_made(&daemon, green);
  let (brought, held_after) = crate::daemon::observe_first(&daemon, move |state| {
    let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
    (
      count(crate::green_ready::MATERIALIZE_BROUGHT_BACK),
      held_of(state, &windows),
    )
  });
  daemon.stop();
  assert_eq!(held_first, 0, "every window let go first");
  assert!(made, "the green made");
  assert!(brought > 0, "the build brought windows back: {brought}");
  assert_eq!(
    held_after, 0,
    "the windows it brought back let go again once it was made"
  );
}

/// `green`'s owed push as its record encodes it, and its head: what a replay of it must hold again (P2).
fn owed_of(green: &slates_merge::engine::Green) -> (u64, Option<Vec<u8>>) {
  (
    green.head(),
    green
      .deferred()
      .map(slates_merge::push::DeferredPush::encode),
  )
}

/// P2's oracle (main's order of 2026-11-21 08:10 PST: the deferred green, materialized, equals the eager one byte for
/// byte, before and after a replay, per branch and tag). Do: push the fixtures' `create` (the unborn default `main`, an
/// update deferred), `update`, `tag` (`refs/tags/v1`, a create deferred, its owed push the change from `main`'s first
/// version) and `copy` (`refs/heads/copy`, a create deferred at the commit `main` holds); for each created ref, replay
/// its green from its durable chain, make the live green through the door, then replay it again. Expect: each created
/// green owes its push after the pushes, at its base, version 0; each replay holds the live green's debt byte for byte
/// (the same head and the same owed push's record, version 1), before the live green was made and after; made, the live
/// green holds the second commit's text, as the eager create's did, at version 1. The made content follows from the base
/// and the push alone (one builder over one input, A-812), so a replay owing the same push at the same base is made the
/// same; making a recovered owing green over a restarted node's shares is the fleet test GAPS owes (A-812 (b)).
#[test]
fn t_p2_a_created_branch_and_tag_owe_one_push_across_a_replay_and_are_made_as_the_eager_create() {
  on_stored_shard_awaited(["p2-oracle"], |[repository]| async move {
    pushed_from_the_fixtures_awaited(repository, &["create", "update", "tag", "copy"]).await;
    on_state(|state| {
      let second = vec![("text".to_owned(), text(true))];
      for name in ["refs/tags/v1", "copy"] {
        let green = state
          .db
          .partition()
          .repositories()
          .branch(repository, name)
          .unwrap();
        let live = owed_of(&state.greens.lend(&green).expect("the green"));
        assert_eq!(
          (live.0, live.1.is_some()),
          (0, true),
          "{name}: owes its push at its base"
        );
        let before = crate::verbs::replayed_green_for_test(state, green).unwrap();
        assert_eq!(owed_of(&before), live, "{name}: replayed before it is made");
        assert_eq!(
          before
            .deferred()
            .map(slates_merge::push::DeferredPush::version),
          Some(1),
          "{name}: version 1 owed"
        );
        crate::green_ready::made_now(state, green);
        let engine = state.greens.get(&green).expect("made");
        let files: Vec<(String, Vec<u8>)> = engine
          .files_bytes()
          .map(|(path, bytes)| (path, bytes.to_vec()))
          .collect();
        assert_eq!(
          (engine.head(), files),
          (1, second.clone()),
          "{name}: the eager create's"
        );
        drop(engine);
        let after = crate::verbs::replayed_green_for_test(state, green).unwrap();
        assert_eq!(owed_of(&after), live, "{name}: replayed after it is made");
      }
    });
  });
}

/// Shape: the pushes [`t_a722_p4e_a_stage_a_landing_overtook_is_made_again_in_turns_before_its_append`] answers at
/// once, a step of each in turn.
#[cfg(unix)]
const INTERLEAVED: usize = 12;

/// A-722 part 4e (the answer's longest step at 100 concurrent pushes to one repository: a commit staging again whole a
/// push whose stage another's landing overtook). Do: start [`INTERLEAVED`] pushes to one repository, each creating its
/// own branch at the fixtures' first commit with its whole pack; hand each its request; answer them a step of each in
/// turn. Expect: every push `ok`, and no commit staged a push again whole (the store's `restaged` count none): each
/// stage the first landing overtook was made again in its push's turns before its append.
#[cfg(unix)]
#[test]
fn t_a722_p4e_a_stage_a_landing_overtook_is_made_again_in_turns_before_its_append() {
  let (outcomes, restaged) = interleaved_creates("overtaken", CAPABILITIES);
  assert!(
    outcomes.iter().all(|reasons| reasons == &[b"ok".to_vec()]),
    "{outcomes:?}"
  );
  assert_eq!(restaged, Some(0));
}

/// P2 piece 4 (CLAUDE.md §3; A-722 part 4e's owed "a stale restage"): an atomic push judges its commands a step each
/// and appends in a step of its own, so a landing between its last command's turn and its append overtook its stage,
/// and the append's commit staged it again whole. Do: as A-722 part 4e's test above ([`interleaved_creates`]), each
/// push `atomic`. Expect: every push `ok`, and no commit staged a push again whole (`restaged` none): the append waits
/// for the stage made again in its push's turns. Red before: commits staged pushes again whole.
#[cfg(unix)]
#[test]
fn an_atomic_pushs_stage_a_landing_overtook_before_its_append_is_made_again_in_turns() {
  let (outcomes, restaged) = interleaved_creates("overtaken-atomic", ATOMIC);
  assert!(
    outcomes.iter().all(|reasons| reasons == &[b"ok".to_vec()]),
    "{outcomes:?}"
  );
  assert_eq!(restaged, Some(0));
}

/// [`INTERLEAVED`] pushes to repository `name`, each creating its own branch at the fixtures' first commit with its
/// whole pack under `capabilities`, answered a step of each in turn: each push's reasons, and the store's `restaged`.
#[cfg(unix)]
fn interleaved_creates(
  name: &'static str,
  capabilities: &'static [u8],
) -> (Vec<Vec<Vec<u8>>>, Option<u64>) {
  on_stored_shard_awaited([name], move |[repository]| async move {
    let pack = pack_of(scenario!("create").request);
    let mut pushes: Vec<Option<ReceivePack>> = on_state(|state| {
      (0..INTERLEAVED)
        .map(|k| {
          let name = format!("refs/heads/p{k}");
          let created = [("", FIRST, name.as_bytes())];
          let body = request(&created, capabilities, pack);
          let (_, mut push) = started(state, repository);
          for piece in body.chunks(PIECE) {
            push.input(state, piece).expect("taken");
          }
          push.end(state).expect("ended");
          Some(push)
        })
        .collect()
    });
    let mut outcomes = vec![Vec::new(); INTERLEAVED];
    while pushes.iter().any(Option::is_some) {
      for (at, slot) in pushes.iter_mut().enumerate() {
        let Some(push) = slot.as_mut() else {
          continue;
        };
        if let Answering::Answered(received) =
          on_state(|state| push.answer_step(state, &mut Vec::new())).expect("answered")
        {
          outcomes[at] = reasons(&received);
          // Dropped where the state is lent, as a step drops it ([`pushed_awaited`]).
          let done = slot.take();
          on_state(|_| drop(done));
        } else {
          slates_rt::futures::yield_now().await;
          carry_awaited(push).await.expect("carried");
        }
      }
    }
    let restaged = on_state(|state| {
      state
        .vcs_stores
        .git_ref(repository)
        .map(|(_, git)| git.repository.counters().restaged)
    });
    (outcomes, restaged)
  })
}

// ---------------------------------------------------------------------------------------------------------------------
// The hooks (A-665 part 3; Unix, where the hook driver runs).

/// A hook program: a shell script running `body`, in a scratch directory of its own removed with
/// it, and its configuration at `point` under `name`.
#[cfg(unix)]
struct Script {
  /// Its directory.
  _dir: crate::git_hooks::tests::ScratchDir,
  /// The hook as the repository's policy names it.
  config: HookConfig,
}

/// Writes the script `name` running `body` and configures it at `point`.
#[cfg(unix)]
#[allow(clippy::disallowed_methods)] // test code: a script in its own scratch directory
fn script(point: HookPointName, name: &str, body: &str) -> Script {
  use std::os::unix::fs::PermissionsExt;
  let dir = crate::git_hooks::tests::ScratchDir::new();
  let path = dir.path.join(name);
  std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
  std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
  let config = HookConfig {
    point,
    name: name.to_owned(),
    program: path.to_string_lossy().into_owned(),
  };
  Script { _dir: dir, config }
}

/// What a push driven with its hooks answered: what the driver wrote, what it received, and how
/// many views the presenter showed and withdrew; or why the drive stopped.
#[cfg(unix)]
type Driven = Result<(Vec<u8>, Received, (u32, u32)), String>;

/// What the driver of a push with its hooks tells its test as it goes: each step it took or hook it ran, then the end.
/// The test's deadline is derived from these (the push's own answer): a test's bound for each, so a push of more steps
/// is waited for longer and one that stops is given up on one bound after its last.
#[cfg(unix)]
enum Progress {
  /// A step of the push taken, or one of its hooks run.
  Went,
  /// The push answered, or its drive stopped.
  Done(Box<Driven>),
}

/// `request` pushed to `repository` by its owner as the HTTP edge pushes one
/// (`vcs_http::git::receive`): a task on the daemon's shard drives the push a step at a time, the
/// shard's state lent for each step, yielding while a view is sealed and running each hook off the
/// shard's step in a view the scratch presenter shows. What it answered.
#[cfg(unix)]
fn pushed_with_hooks(daemon: &crate::Daemon, repository: RepositoryId, request: &[u8]) -> Driven {
  let (sent, got) = std::sync::mpsc::channel();
  let request = request.to_vec();
  crate::daemon::observe_first(daemon, move |_| {
    let task =
      slates_rt::futures::spawn(drive(repository, request, sent)).expect("the push's task");
    slates_rt::futures::detach(task).expect("the task detached");
  });
  // Each step or hook within a test's bound (`git_hooks::tests::TEST_BOUND_NS`, ten liveness budgets) of the last: the
  // deadline the push's own steps make, never a fixed whole.
  let bound = std::time::Duration::from_nanos(crate::git_hooks::tests::TEST_BOUND_NS);
  let mut went = 0u64;
  loop {
    match got.recv_timeout(bound) {
      Ok(Progress::Went) => went += 1,
      Ok(Progress::Done(driven)) => return *driven,
      Err(_) => {
        return Err(format!(
          "the push went no further within the test's bound after {went} steps"
        ));
      }
    }
  }
}

/// Drives the push of [`pushed_with_hooks`], telling `sent` of each step, then what it answered.
#[cfg(unix)]
async fn drive(
  repository: RepositoryId,
  request: Vec<u8>,
  sent: std::sync::mpsc::Sender<Progress>,
) {
  let driven = driven(repository, &request, &sent).await;
  let _ = sent.send(Progress::Done(Box::new(driven)));
}

/// The push of [`pushed_with_hooks`], driven, `progress` told of each step and hook.
#[cfg(unix)]
async fn driven(
  repository: RepositoryId,
  request: &[u8],
  progress: &std::sync::mpsc::Sender<Progress>,
) -> Driven {
  let went = || {
    let _ = progress.send(Progress::Went);
  };
  use crate::state::with_state;
  let presenter = crate::git_hooks::tests::ScratchPresenter::default();
  let mut push = with_state(|state| {
    ReceivePack::start(
      state,
      (&owner(), repository),
      false,
      &mut Vec::new(),
      presenter,
    )
  })
  .ok_or("no state to start")?
  .map_err(|failed| format!("not started: {failed:?}"))?;
  for piece in request.chunks(PIECE) {
    with_state(|state| push.input(state, piece))
      .ok_or("no state for the request")?
      .map_err(|failed| format!("not taken: {failed:?}"))?;
    went();
  }
  with_state(|state| push.end(state))
    .ok_or("no state for the end")?
    .map_err(|failed| format!("not ended: {failed:?}"))?;
  let mut answer = Vec::new();
  let received = loop {
    let step = with_state(|state| push.answer_step(state, &mut answer))
      .ok_or("no state for a step")?
      .map_err(|failed| format!("a step failed: {failed:?}"))?;
    went();
    match step {
      Answering::Answered(received) => break *received,
      Answering::Turned => {
        // As the HTTP edge does: a let-go window the turn met brought back from the push's own slot (B9 of the landed
        // let-go's lift, a hook's view sealed over a let-go pack), then the homing carried.
        push.bring_back_waited().await;
        slates_rt::futures::yield_now().await;
        carry_awaited(&mut push).await?;
      }
      Answering::Hook(call) => {
        let ran = call.run(std::future::pending()).await;
        with_state(|state| push.hook_ran(state, ran, &mut answer))
          .ok_or("no state for the hook's answer")?
          .map_err(|failed| format!("its answer not taken: {failed:?}"))?;
        went();
      }
    }
  };
  let shown = (push.presenter.presented, push.presenter.withdrawn);
  Ok((answer, received, shown))
}

/// Each packet of `answer` in order, as its band and payload: band 0 for a packet not multiplexed,
/// none for a flush.
fn bands(answer: &[u8]) -> Vec<(u8, Vec<u8>)> {
  let mut packets = Vec::new();
  let mut rest = answer;
  while rest.len() >= 4 {
    let len = usize::from_str_radix(std::str::from_utf8(&rest[..4]).unwrap(), 16).unwrap();
    if len == 0 {
      rest = &rest[4..];
      continue;
    }
    let (packet, after) = rest.split_at(len);
    packets.push((packet[4], packet[5..].to_vec()));
    rest = after;
  }
  packets
}

/// The text of `answer`'s band-2 packets, in order: what a stock client prints after `remote: `.
fn band_two(answer: &[u8]) -> String {
  let said: Vec<u8> = bands(answer)
    .into_iter()
    .filter(|(band, _)| *band == 2)
    .flat_map(|(_, payload)| payload)
    .collect();
  String::from_utf8(said).unwrap()
}

/// The pack of a request stock git made: its bytes from the pack's magic on.
fn pack_of(request: &[u8]) -> &[u8] {
  let at = request
    .windows(4)
    .position(|magic| magic == b"PACK")
    .unwrap();
  &request[at..]
}

/// The files the green `name` of `repository` holds on `daemon`'s shard, and the records its
/// register holds.
#[cfg(unix)]
fn held(
  daemon: &crate::Daemon,
  repository: RepositoryId,
  name: &'static str,
) -> (Vec<(String, Vec<u8>)>, usize, bool) {
  crate::daemon::observe_first(daemon, move |state| {
    let is_bound = bound(state, repository, name);
    let held_files = if is_bound {
      files(state, repository, name)
    } else {
      Vec::new()
    };
    (held_files, records(state, repository), is_bound)
  })
}

/// Makes git repository `name` on `daemon`'s shard with `hooks` configured: its id.
#[cfg(unix)]
fn hooked_repository(
  daemon: &crate::Daemon,
  name: &'static str,
  hooks: &[&Script],
) -> RepositoryId {
  let configs: Vec<HookConfig> = hooks.iter().map(|hook| hook.config.clone()).collect();
  let repository = git_repository_on(daemon, name);
  crate::daemon::observe_first(daemon, move |state| {
    set_policy(state, name, 0, (Vec::new(), configs));
    repository
  })
}

/// B9 of the landed let-go's lift, its push-level net (main 01a20182's ruling of 2026-11-27 07:21: a hook's view, a
/// reader the read sweep missed). Do: configure a `pre-receive` hook that reads its input and exits 0; push stock git's
/// `create` as the HTTP edge pushes; once its derivation behind it ends, let its pack go as a landed let-go does
/// ([`let_go_by_hand`]) and give back what the repository's reads keep lately; then push a new branch at `main`'s
/// commit, which brings no object, so nothing but the hook's view reads `main`'s objects, held whole in it where they
/// lie in the let-go pack. Expect: the branch lands, its hook run in one view shown and withdrawn, and windows brought
/// back for it by the push's driver. Red before: the view's seal refused `Read(Unreadable)`, the hook was not run, and
/// the branch was declined.
#[cfg(unix)]
#[test]
fn b9_a_hooked_push_over_a_let_go_pack_brings_its_views_windows_back_and_lands() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let hook = script(
    HookPointName::GitPreReceive,
    "pre-receive",
    "cat >/dev/null",
  );
  let repository = hooked_repository(&daemon, "b9-hooked", &[&hook]);
  let create = scenario!("create").request;
  let (_, created, _) = pushed_with_hooks(&daemon, repository, create).unwrap();
  assert_eq!(reasons(&created), [b"ok"], "the create landed");
  assert!(
    derivation_ended(&daemon, repository),
    "the create's derivation behind it ended"
  );
  let at = create
    .windows(4)
    .position(|magic| magic == b"PACK")
    .unwrap();
  let pack = create[at..].to_vec();
  let before = crate::daemon::observe_first(&daemon, move |state| {
    assert!(!let_go_by_hand(state, &pack).is_empty(), "the pack let go");
    if let Some((content, store)) = state.vcs_stores.git(repository) {
      let _ = store.repository.let_go_recent(content);
    }
    brought_back_count(state)
  });
  let branch = request(
    &[("", FIRST, b"refs/heads/other")],
    CAPABILITIES,
    empty_pack(),
  );
  let (_, received, shown) = pushed_with_hooks(&daemon, repository, &branch).unwrap();
  let after = crate::daemon::observe_first(&daemon, |state| brought_back_count(state));
  daemon.stop();
  assert_eq!(
    reasons(&received),
    [b"ok"],
    "the branch landed: {:?}",
    received.outcomes
  );
  assert_eq!(shown, (1, 1), "its hook's view shown and withdrawn");
  assert!(
    after > before,
    "windows brought back for the view: {before} then {after}"
  );
}

/// A-665 part 3 (§4.17.2 "Hooks, in git's terms"; git's `execute_commands`, `copy_to_sideband`).
/// Do: configure a `pre-receive` hook that writes a line and exits 1; push stock git's `create` as
/// the HTTP edge pushes, each hook's view shown in a scratch directory. Expect: `main` refused
/// `pre-receive hook declined`; the hook's line on band 2, once; nothing appended and `main`
/// holding no file; one view shown and withdrawn.
#[cfg(unix)]
#[test]
fn t_a665_a_push_whose_pre_receive_hook_refuses_gets_gits_words_and_moves_nothing() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let hook = script(
    HookPointName::GitPreReceive,
    "pre-receive",
    "cat >/dev/null\necho 'no pushes today'\nexit 1",
  );
  let repository = hooked_repository(&daemon, "refused", &[&hook]);
  let driven = pushed_with_hooks(&daemon, repository, scenario!("create").request);
  let held = held(&daemon, repository, "main");
  daemon.stop();
  let (answer, received, shown) = driven.unwrap();
  assert_eq!(reasons(&received), [protected::PRE_RECEIVE_HOOK_DECLINED]);
  assert_eq!(band_two(&answer), "no pushes today\n");
  assert_eq!(held, (Vec::new(), 0, true));
  assert_eq!(shown, (1, 1));
}

/// A-665 part 3 (§4.17.2 "Hooks, in git's terms"; git's `execute_commands`, `update()` and the end
/// of `cmd_receive_pack`). Do: configure `pre-receive` and `update` hooks that write what they were
/// handed and exit 0, and a `post-receive` hook that writes its standard input and the
/// `packed-refs` of the repository it runs in; push stock git's `create` as the HTTP edge pushes.
/// Expect: `main` applied and holding the first text, one record appended; on band 2,
/// `pre-receive`'s line naming the create, then `update`'s naming the ref and its two ids, before
/// the report on band 1, then `post-receive`'s lines after it, its view's `packed-refs` naming
/// `main` at the pushed commit: it ran after the update; three views shown and withdrawn; each hook's
/// one run taught the shard's table of learned times (A-665 part 4b).
#[cfg(unix)]
#[test]
fn t_a665_a_push_whose_hooks_accept_lands_and_post_receive_runs_after_the_update() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  crate::test_store::keep_landed(&daemon);
  let pre = script(
    HookPointName::GitPreReceive,
    "pre-receive",
    "echo \"pre-receive $(cat)\"",
  );
  let update = script(
    HookPointName::GitUpdate,
    "update",
    "echo \"update $1 $2 $3\"",
  );
  let post = script(
    HookPointName::GitPostReceive,
    "post-receive",
    "echo \"post-receive $(cat)\"\ncat packed-refs",
  );
  let repository = hooked_repository(&daemon, "accepted", &[&pre, &update, &post]);
  let driven = pushed_with_hooks(&daemon, repository, scenario!("create").request);
  let held = held(&daemon, repository, "main");
  let learned = finished_runs(&daemon, repository, &[&pre, &update, &post]);
  daemon.stop();
  let (answer, received, shown) = driven.unwrap();
  assert_eq!(reasons(&received), [b"ok"]);
  assert_eq!(held, (vec![("text".to_owned(), text(false))], 1, true));
  let zero = "0".repeat(FIRST.len());
  let said = band_two(&answer);
  let lines = format!(
    "pre-receive {zero} {FIRST} refs/heads/main\nupdate refs/heads/main {zero} {FIRST}\n\
     post-receive {zero} {FIRST} refs/heads/main\n"
  );
  assert!(said.starts_with(&lines), "{said}");
  assert!(
    said.contains(&format!("\n{FIRST} refs/heads/main\n")),
    "{said}"
  );
  assert_report_between_the_hooks(&answer);
  assert_eq!(shown, (3, 3));
  assert_eq!(learned, [Some(1); 3], "each hook learned its one run");
}

/// How many finished runs the shard's table of learned times (A-665 part 4b) holds for each of
/// `repository`'s `hooks` on `daemon`'s shard; none for a hook it holds nothing of.
#[cfg(unix)]
fn finished_runs(
  daemon: &crate::Daemon,
  repository: RepositoryId,
  hooks: &[&Script],
) -> Vec<Option<u64>> {
  let names: Vec<String> = hooks.iter().map(|hook| hook.config.name.clone()).collect();
  crate::daemon::observe_first(daemon, move |state| {
    let record = super::record_of(state, repository).expect("the repository's record");
    names
      .iter()
      .map(|name| {
        let hook = record.policy.hooks.iter().find(|hook| hook.name == *name)?;
        state
          .hook_times
          .times(repository, hook)
          .map(crate::vcs_hooks::HookTimes::finished_runs)
      })
      .collect()
  })
}

/// Asserts that `answer`'s report, on band 1, comes after two band-2 packets (`pre-receive`'s and
/// `update`'s words) and before at least one (`post-receive`'s), every other packet being band 2's.
#[cfg(unix)]
fn assert_report_between_the_hooks(answer: &[u8]) {
  let order: Vec<u8> = bands(answer).iter().map(|(band, _)| *band).collect();
  let report = order.iter().position(|band| *band == 1).unwrap();
  let others: Vec<u8> = order
    .iter()
    .enumerate()
    .filter(|(at, _)| *at != report)
    .map(|(_, band)| *band)
    .collect();
  assert!(others.iter().all(|band| *band == 2), "{order:?}");
  assert!(report >= 2 && report + 1 < order.len(), "{order:?}");
}

/// A-665 part 3 (§4.17.2 "Hooks, in git's terms"; git's `update()`, `run_update_hook()`). Do:
/// configure an `update` hook that refuses `refs/heads/other` with a line and lets every other ref
/// through; push one pack creating `main` and `other` at the fixtures' first commit, as the HTTP
/// edge pushes. Expect: `main` applied and holding the first text; `other` refused `hook declined`,
/// the hook's line then git's `error: hook declined to update refs/heads/other` on band 2, and left
/// unbound; one record appended; two views shown and withdrawn, the second command's hook having
/// run too.
#[cfg(unix)]
#[test]
fn t_a665_an_update_hook_refuses_its_own_command_alone() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let hook = script(
    HookPointName::GitUpdate,
    "update",
    "if [ \"$1\" = refs/heads/other ]; then echo \"no $1\"; exit 1; fi",
  );
  let repository = hooked_repository(&daemon, "update", &[&hook]);
  let pack = pack_of(scenario!("create").request);
  let main: &[u8] = b"refs/heads/main";
  let other: &[u8] = b"refs/heads/other";
  let both = request(&[("", FIRST, main), ("", FIRST, other)], CAPABILITIES, pack);
  let driven = pushed_with_hooks(&daemon, repository, &both);
  let main_held = held(&daemon, repository, "main");
  let other_held = held(&daemon, repository, "other");
  daemon.stop();
  let (answer, received, shown) = driven.unwrap();
  assert_eq!(
    reasons(&received),
    [b"ok".as_slice(), protected::HOOK_DECLINED]
  );
  assert_eq!(main_held, (vec![("text".to_owned(), text(false))], 1, true));
  assert!(!other_held.2);
  let words = "no refs/heads/other\nerror: hook declined to update refs/heads/other\n";
  assert_eq!(band_two(&answer), words);
  assert_eq!(shown, (2, 2));
}

/// Shape: the file of [`t_a719_a_pushs_pack_is_read_into_its_quarantine_holding_none_of_its_bytes`]: a mebibyte,
/// many times what the push's tables take.
const LARGE: usize = 1 << 20;
/// Format: the most bytes one stored deflate block holds (RFC 1951 §3.2.4).
const STORED_BLOCK: usize = 0xffff;
/// Format: Adler-32's modulus (RFC 1950 §8).
const ADLER_MODULUS: u32 = 65_521;

/// `data` as a zlib stream of stored blocks.
fn stored_zlib(data: &[u8]) -> Vec<u8> {
  let mut out = vec![0x78, 0x01];
  let mut blocks = data.chunks(STORED_BLOCK).peekable();
  while let Some(block) = blocks.next() {
    out.push(u8::from(blocks.peek().is_none()));
    let len = u16::try_from(block.len()).unwrap();
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(&(!len).to_le_bytes());
    out.extend_from_slice(block);
  }
  let (low, high) = data.iter().fold((1u32, 0u32), |(low, high), byte| {
    let low = (low + u32::from(*byte)) % ADLER_MODULUS;
    (low, (high + low) % ADLER_MODULUS)
  });
  out.extend_from_slice(&((high << 16) | low).to_be_bytes());
  out
}

/// A create of `main` at a root commit whose one file is `bytes` long, as stock git posts it, and the file's name.
pub(crate) fn large_create(bytes: usize) -> (Vec<u8>, ObjectId) {
  let blob: Vec<u8> = (0..bytes)
    .map(|at| u8::try_from(at % 251).unwrap_or(u8::MAX))
    .collect();
  create_of_file(blob)
}

/// A create of `main` at a root commit whose one file holds `blob`, as stock git posts it, and the file's name.
pub(crate) fn create_of_file(blob: Vec<u8>) -> (Vec<u8>, ObjectId) {
  use slates_git::entry::{self, Header, Representation};
  use slates_git::object_name::{Kind, name_of};
  let blob_id = name_of(ObjectFormat::Sha1, Kind::Blob, &blob).unwrap();
  let mut tree = b"100644 large\0".to_vec();
  tree.extend_from_slice(blob_id.as_bytes());
  let tree_id = name_of(ObjectFormat::Sha1, Kind::Tree, &tree).unwrap();
  let commit = format!(
    "tree {tree_id}\nauthor A <a@example.com> 1700000000 +0000\n\
     committer A <a@example.com> 1700000000 +0000\n\nlarge\n"
  )
  .into_bytes();
  let commit_id = name_of(ObjectFormat::Sha1, Kind::Commit, &commit).unwrap();
  let mut pack = Vec::new();
  let objects = [
    (Kind::Commit, &commit),
    (Kind::Tree, &tree),
    (Kind::Blob, &blob),
  ];
  let mut writer = slates_git::pack::Writer::new(ObjectFormat::Sha1, 3, &mut pack);
  let mut at = entry::PACK_HEADER_LEN;
  for (kind, content) in objects {
    let header = Header {
      representation: Representation::Whole(kind),
      size: u64::try_from(content.len()).unwrap(),
    };
    let zlib = stored_zlib(content);
    entry::write(header, at, &mut writer).unwrap();
    slates_git::out::Out::put(&mut writer, &zlib);
    at += entry::written_len(header, at).unwrap() + u64::try_from(zlib.len()).unwrap();
  }
  writer.finish().unwrap();
  let request = request(
    &[("", &commit_id.to_string(), b"refs/heads/main")],
    CAPABILITIES,
    &pack,
  );
  (request, blob_id)
}

/// Shape: the files of [`a_pushs_pack_is_put_as_it_arrives_its_buffer_a_window_and_its_cache_its_chains`]'s commit.
const BOUNDED_FILES: usize = 32;
/// Shape: each one's bytes, incompressible: the pack many windows long, each object a small fraction of it.
const BOUNDED_FILE: usize = 64 << 10;

/// Main's order of 2026-11-26 (C3 (b): content once on arrival, a bounded working set a push). Do: push a create of
/// `main` at a commit of [`BOUNDED_FILES`] incompressible files of [`BOUNDED_FILE`] bytes each, its pack many windows
/// of the content store long, its request handed to the driver a piece at a time. Expect: `main` created; the most the
/// push itself held of its pack at once (`git_push.pack_buffer_most`) within one window, the pack put in the content
/// store as it arrived; its read cache's budget at most (`git_push.read_cache_budget_most`) what one longest object's
/// chain asks (`Recent::budget_keeping`, its objects whole), a fraction of the pack, and never refused; the pack homed
/// on this one-shard node by its identity, the homing holding no copy of it (b2a, `git_push.carry_buffer_most` 0), the
/// landing's `Payload` read a piece at a time into one buffer (b2b, `git_push.land_buffer_most` within one piece). Red
/// before: the push held its pack whole in a buffer of its own, and its read cache's budget was the pack's length;
/// before b2a, the homing two copies; before b2b, the landing's buffer the whole pack (2,213,177 B at 0f3e49ab9).
#[test]
fn a_pushs_pack_is_put_as_it_arrives_its_buffer_a_window_and_its_cache_its_chains() {
  use crate::vcs_store::{
    PUSH_PACK_BUFFER_MOST, PUSH_READ_CACHE_BUDGET_MOST, PUSH_READ_CACHE_REFUSED,
  };
  on_stored_shard_awaited(["bounded"], |[repository]| async move {
    let bytes = crate::vcs_store::tests::incompressible(BOUNDED_FILES * BOUNDED_FILE);
    let files: Vec<(Vec<u8>, Vec<u8>)> = bytes
      .chunks(BOUNDED_FILE)
      .enumerate()
      .map(|(n, file)| (format!("f{n:02}").into_bytes(), file.to_vec()))
      .collect();
    let (objects, head) =
      crate::vcs_store::tests::commit_of(&files, &[], crate::vcs_store::tests::FIRST_DATE);
    let pack = slates_git::pack::of_whole(
      ObjectFormat::Sha1,
      objects
        .iter()
        .map(|(kind, _, bytes)| (*kind, bytes.as_slice())),
    )
    .unwrap();
    let request = request(
      &[("", &head.to_string(), b"refs/heads/main")],
      CAPABILITIES,
      &pack,
    );
    let received = pushed_awaited(repository, &request).await;
    assert_eq!(reasons(&received), [b"ok".to_vec()], "main created");
    let (window, buffer, budget, refused, (shards, carried, landed)) = on_state(|state| {
      let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
      let carry = (
        state.shards.len(),
        count(crate::vcs_store::homes::CARRY_BUFFER_MOST),
        count(crate::git_push::LAND_BUFFER_MOST),
      );
      let window = state
        .vcs_stores
        .content()
        .map_or(0, slates_vcs::ContentStore::window);
      (
        u64::try_from(window).unwrap(),
        count(PUSH_PACK_BUFFER_MOST),
        count(PUSH_READ_CACHE_BUDGET_MOST),
        count(PUSH_READ_CACHE_REFUSED),
        carry,
      )
    });
    let pack_len = u64::try_from(pack.len()).unwrap();
    let chain =
      slates_git::store::packed::Recent::budget_keeping(u64::try_from(BOUNDED_FILE).unwrap() + 64);
    eprintln!(
      "a {pack_len}-byte pack: the push held at most {buffer} B, window {window} B; cache budget {budget} B"
    );
    assert!(pack_len > 8 * window, "the pack many windows long");
    assert!(
      buffer > 0 && buffer <= window,
      "the push held {buffer} B of its pack"
    );
    assert!(
      budget > 0 && budget <= chain && budget < pack_len / 4,
      "its read cache's budget {budget} B, a chain's {chain} B"
    );
    assert_eq!(refused, 0, "never refused");
    assert_eq!(
      shards, 1,
      "a one-shard node: the origin is every content's home"
    );
    assert_eq!(carried, 0, "the homing held {carried} B of the pack");
    let slab_cap = u64::try_from(slates_store::digest::predigest_slab_cap().get()).unwrap();
    assert!(
      landed > 0 && landed <= slab_cap,
      "the landing held {landed} B of the pack, one slab {slab_cap} B"
    );
  });
}

/// A-719 part 3 (§4.17.1 "A push's intake", rule 1). Do: push a create of `main` at a commit whose one file is a
/// mebibyte, handing the driver its request a piece at a time, then answer it. Expect: once its bytes are all taken,
/// the file in the push's quarantine and the push's admission holding the pack as sent (A-723's record) and less than
/// a sixteenth of the file beside it (each object's bytes given back once the quarantine took it); then `main`
/// created.
#[test]
fn t_a719_a_pushs_pack_is_read_into_its_quarantine_holding_none_of_its_bytes() {
  on_stored_shard_awaited(["large"], |[repository]| async move {
    let (_, mut push) = on_state(|state| started(state, repository));
    let (request, blob) = large_create(LARGE);
    let room = push.admission.left();
    for piece in request.chunks(LARGE / 16) {
      on_state(|state| push.input(state, piece)).expect("taken");
    }
    let held = room - push.admission.left();
    let quarantined = push
      .quarantine
      .as_ref()
      .and_then(|quarantine| quarantine.quarantine().object(&blob));
    assert!(quarantined.is_some(), "the file is not in the quarantine");
    // The pack as the client sent it is the record's (A-723); nothing inflated is held beside it.
    let sent = request.len() as u64;
    assert!(
      held < sent + (LARGE as u64) / 16,
      "the push holds {held} bytes of a {sent}-byte request"
    );
    on_state(|state| push.end(state)).expect("ended");
    let mut answer = Vec::new();
    let received = loop {
      match on_state(|state| push.answer_step(state, &mut answer)).expect("answered") {
        Answering::Answered(received) => break *received,
        Answering::Turned => {
          slates_rt::futures::yield_now().await;
          carry_awaited(&mut push).await.expect("carried");
        }
        #[cfg(unix)]
        Answering::Hook(_) => panic!("no hook is configured"),
      }
    };
    dropped_in_a_step(push);
    assert_eq!(reasons(&received), [b"ok"]);
  });
}

/// A-724 piece 1 (§4.17.5 "What a repository costs, counted"). Do: push stock git's fixture pushes into one repository
/// while a second repository on the same shard is left alone. Expect: the pushed repository's usage row counts every
/// push begun and answered, every byte the client sent, and steps that took the shard's time, with its owner the one
/// principal named for all of them; the idle repository has no row.
#[test]
fn t_a724_a_repositorys_pushes_are_counted_on_its_own_usage_row() {
  on_stored_shard_awaited(["pushed", "idle"], |[pushed_to, idle]| async move {
    let mut sent = 0u64;
    for (scenario, _) in chain() {
      let (_, mut push) = on_state(|state| started(state, pushed_to));
      answered_awaited(&mut push, scenario.request).await;
      dropped_in_a_step(push);
      sent += u64::try_from(scenario.request.len()).unwrap();
    }
    let pushes = u64::try_from(chain().len()).unwrap();
    on_state(|state| {
      let usage = state
        .vcs_usage
        .usage(&pushed_to)
        .expect("a row for the pushed repository");
      assert_eq!(
        (
          usage.intake.begun,
          usage.intake.answered,
          usage.intake.bytes_in
        ),
        (pushes, pushes, sent)
      );
      assert!(
        usage.intake.steps >= pushes,
        "every push takes steps: {usage:?}"
      );
      assert!(
        usage.intake.step_ns > 0,
        "the steps took the shard's time: {usage:?}"
      );
      assert_eq!(usage.fetch, slates_vcs::WorkUsage::default());
      let named: Vec<_> = usage
        .principals()
        .iter()
        .map(|slot| (slot.principal.clone(), slot.count, slot.overstated))
        .collect();
      assert_eq!(named, vec![(owner(), pushes, 0)]);
      assert!(
        state.vcs_usage.usage(&idle).is_none(),
        "the idle repository was counted"
      );
    });
  });
}

/// Shape: the branches of [`t_a719_a_push_is_decided_a_command_a_step`]: enough that a decision made whole is told
/// from one made a command a step.
#[cfg(unix)]
const BRANCHES: usize = 40;

/// A-719 (found by use: stock git's push of git/git, 1,027 refs, ran its whole decision in one step and spun its
/// shard). Do: push stock git's `create` pack with [`BRANCHES`] creates of branches at its commit, then answer it a step
/// at a time. Expect: every branch created `ok`; and once the push is checked, at least a step a command while it is
/// decided, so no step judges and appends more than one command.
#[cfg(unix)]
#[test]
fn t_a719_a_push_is_decided_a_command_a_step() {
  on_stored_shard_awaited(["many"], |[repository]| async move {
    let (_, mut push) = on_state(|state| started(state, repository));
    let names: Vec<Vec<u8>> = (0..BRANCHES)
      .map(|branch| format!("refs/heads/b{branch}").into_bytes())
      .collect();
    let commands: Vec<(&str, &str, &[u8])> = names
      .iter()
      .map(|name| ("", FIRST, name.as_slice()))
      .collect();
    let create = scenario!("create");
    let request = request(&commands, CAPABILITIES, pack_of(create.request));
    for piece in request.chunks(PIECE) {
      on_state(|state| push.input(state, piece)).expect("taken");
    }
    on_state(|state| push.end(state)).expect("ended");
    let mut answer = Vec::new();
    let mut deciding = 0;
    let received = loop {
      let was_deciding = matches!(push.answer, super::AnswerState::Deciding(_));
      match on_state(|state| push.answer_step(state, &mut answer)).expect("answered") {
        Answering::Answered(received) => break *received,
        Answering::Turned => {
          deciding += usize::from(was_deciding);
          slates_rt::futures::yield_now().await;
          carry_awaited(&mut push).await.expect("carried");
        }
        #[cfg(unix)]
        Answering::Hook(_) => panic!("no hook is configured"),
      }
    };
    dropped_in_a_step(push);
    let reasons = reasons(&received);
    assert_eq!(reasons.len(), BRANCHES);
    assert!(reasons.iter().all(|reason| reason == b"ok"), "{reasons:?}");
    // The first command is decided in the step that seals the push, the last in the step that answers it.
    assert!(
      deciding + 2 >= BRANCHES,
      "{deciding} decision steps for {BRANCHES} commands"
    );
  });
}

/// A-724's starvation fix (found by use: a push's last input step resolved every delta waiting on a base in one poll,
/// 1,435.7 ms for git/git v1.5.0 on the 32-core Studio, and the small repositories sharing its shard waited behind it).
/// Do: push stock git's `create`, then hand the driver `update`'s request (a thin pack whose deltas wait on bases in the
/// repository) whole, end it, and answer it a step at a time. Expect: once its bytes are in, the push is still resolving
/// its deltas (no input step resolved them), and its answer, made over turns, is the one git's own server gave.
#[test]
fn t_a724_a_pushs_waiting_deltas_resolve_in_its_answers_turns_never_in_an_input_step() {
  on_stored_shard_awaited(["deferred"], |[repository]| async move {
    let mut chained = chain().into_iter();
    let (create, _) = chained.next().unwrap();
    pushed_awaited(repository, create.request).await;
    let (update, _) = chained.next().unwrap();
    let (_, mut push) = on_state(|state| started(state, repository));
    on_state(|state| push.input(state, update.request)).expect("taken");
    on_state(|state| push.end(state)).expect("ended");
    assert!(
      push.session.is_resolving(),
      "the thin pack's deltas were resolved inside an input step"
    );
    let mut answer = Vec::new();
    let mut turns = 0;
    let received = loop {
      turns += 1;
      match on_state(|state| push.answer_step(state, &mut answer)).expect("answered") {
        Answering::Answered(received) => break received,
        Answering::Turned => {
          slates_rt::futures::yield_now().await;
          carry_awaited(&mut push).await.expect("carried");
        }
        #[cfg(unix)]
        step @ Answering::Hook(_) => panic!("no hook runs here: {step:?}"),
      }
    };
    dropped_in_a_step(push);
    assert!(turns >= 2, "resolved and checked in one step");
    assert_eq!(answer, gits_report(&update), "{}", update.name);
    assert!(reasons(&received).iter().all(|reason| reason == b"ok"));
  });
}

/// A-727 (holders made again; w-git's finding through main). Do: push the fixtures' `create` and `update` (a plain push
/// making `main`, then a thin pack moving it) and make the store again from the repository's records. Expect: the store
/// made again equal to the live one whole: its rows, `main`'s versions and every content with the holders it has, so
/// the live store holds no content the records would not, and the rebuilt none fewer.
#[test]
fn t_a727_a_plain_push_then_its_update_are_made_again_with_the_same_holders() {
  on_stored_shard_awaited(["again"], |[repository]| async move {
    pushed_from_the_fixtures_awaited(repository, &["create", "update"]).await;
    on_state(|state| {
      let main = state
        .db
        .partition()
        .repositories()
        .branch(repository, "main")
        .expect("main");
      crate::vcs_store::tests::assert_made_again_whole(
        state,
        repository,
        &[crate::vcs_store::green_key(main)],
      );
    });
  });
}

/// The edge's carry as a test's async driver runs it ([`super::carry`]): the homing or the landing the push asked,
/// handed back. Refused only where the shard's state is not lent.
pub(crate) async fn carry_awaited<P>(push: &mut ReceivePack<P>) -> Result<(), String> {
  use crate::state::with_state;
  if let Some(asked) = push.take_homing() {
    let (origin, shards) =
      with_state(|state| (state.shard, state.shards.clone())).ok_or("no state to carry")?;
    let carried = super::carry(origin, &shards, asked).await;
    with_state(|state| push.homed(state, carried)).ok_or("no state for the carried")?;
  }
  Ok(())
}

/// One push of `request` driven as an edge drives it (`crate::vcs_http::git::receive`): its answer a step at a time,
/// yielding after a turn, and the names it asks to home homed in the region off the step (A-724 piece 8c).
pub(crate) async fn homed_drive(
  repository: RepositoryId,
  request: &[u8],
) -> Result<super::Received, String> {
  use crate::state::with_state;
  let mut push = with_state(|state| {
    ReceivePack::start(
      state,
      (&owner(), repository),
      false,
      &mut Vec::new(),
      Unpresented,
    )
  })
  .ok_or("no state to start")?
  .map_err(|failed| format!("not started: {failed:?}"))?;
  with_state(|state| push.input(state, request))
    .ok_or("no state for the request")?
    .map_err(|failed| format!("not taken: {failed:?}"))?;
  with_state(|state| push.end(state))
    .ok_or("no state for the end")?
    .map_err(|failed| format!("not ended: {failed:?}"))?;
  let mut answer = Vec::new();
  loop {
    let step = with_state(|state| push.answer_step(state, &mut answer))
      .ok_or("no state for a step")?
      .map_err(|failed| format!("a step failed: {failed:?}"))?;
    match step {
      Answering::Answered(received) => return Ok(*received),
      Answering::Turned => {
        // As the edges do (goal 93 item 2b(b), push reader (b)): the window a step met let go, brought back from the
        // push's own slot at once, then the turn yielded.
        push.bring_back_waited().await;
        slates_rt::futures::yield_now().await;
        if let Some(asked) = push.take_homing() {
          let (origin, shards) =
            with_state(|state| (state.shard, state.shards.clone())).ok_or("no state")?;
          let carried = crate::git_push::carry(origin, &shards, asked).await;
          match &carried {
            crate::git_push::Carried::Homed(homed) if homed.outcome.is_err() => {
              return Err(format!("not homed: {:?}", homed.outcome));
            }
            crate::git_push::Carried::HomedPair { names, pack, .. }
              if names.outcome.is_err() || pack.outcome.is_err() =>
            {
              return Err(format!(
                "not homed: names={:?} pack={:?}",
                names.outcome, pack.outcome
              ));
            }
            crate::git_push::Carried::Landed(Err(refused)) => {
              return Err(format!("not landed: {refused:?}"));
            }
            _ => {}
          }
          with_state(|state| push.homed(state, carried)).ok_or("no state for the homing")?;
        }
      }
      #[cfg(unix)]
      step @ Answering::Hook(_) => return Err(format!("no hook runs here: {step:?}")),
    }
  }
}

/// C5 part 2b (main's ruling of 2026-11-21 00:50: a homing that falls short refuses the push, never a record naming its
/// objects inline). Do: on a store-backed shard, push stock git's `create`, driving its answer as an edge does but
/// handing its names' homing back fallen short (no region home answered). Expect: the push refused `Unlanded(HomedShort)`, and the
/// repository's register holding no record. Red before part 2b: answered `ok`, its record version 2.
#[test]
fn t_a767_c5b_a_push_whose_homing_falls_short_is_refused_and_records_nothing() {
  let (_store, daemon) = crate::test_store::audit_daemon_of_stored(1);
  let (sent, got) = std::sync::mpsc::channel();
  let repository = git_repository_on(&daemon, "short");
  crate::daemon::observe_first(&daemon, move |_| {
    let request = chain()
      .into_iter()
      .next()
      .map(|(scenario, _)| scenario.request.to_vec())
      .expect("create");
    let task = slates_rt::futures::spawn(async move {
      let outcome = short_homing_drive(repository, &request).await;
      let records =
        crate::state::with_state(|state| crate::vcs_store::tests::records(state, repository).len());
      let _ = sent.send((outcome, records));
    })
    .expect("the push's task");
    slates_rt::futures::detach(task).expect("detached");
  });
  let (outcome, records) = got.recv().expect("the push ended");
  assert_eq!(outcome, Err("Unlanded(HomedShort)".to_owned()));
  assert_eq!(records, Some(0), "nothing of the push in the register");
}

/// [`homed_drive`] whose first homing is handed back fallen short, as when no region home answers: the answer's
/// refusal (its kind), or `Ok` with the report's reasons.
async fn short_homing_drive(repository: RepositoryId, request: &[u8]) -> Result<Vec<u8>, String> {
  use crate::state::with_state;
  let mut push = with_state(|state| {
    ReceivePack::start(
      state,
      (&owner(), repository),
      false,
      &mut Vec::new(),
      Unpresented,
    )
  })
  .ok_or("no state")?
  .map_err(|failed| format!("{failed:?}"))?;
  with_state(|state| push.input(state, request))
    .ok_or("no state")?
    .map_err(|failed| format!("{failed:?}"))?;
  with_state(|state| push.end(state))
    .ok_or("no state")?
    .map_err(|failed| format!("{failed:?}"))?;
  let mut answer = Vec::new();
  loop {
    let step = with_state(|state| push.answer_step(state, &mut answer))
      .ok_or("no state")?
      .map_err(|failed| format!("{failed:?}"))?;
    match step {
      Answering::Answered(_) => return Ok(answer),
      Answering::Turned => {
        slates_rt::futures::yield_now().await;
        if let Some(asked) = push.take_homing() {
          let fallen = match asked {
            crate::git_push::Carry::Home(source, _) => {
              crate::git_push::Carried::Homed(crate::vcs_store::homes::Homed {
                outcome: Err(crate::vcs_store::homes::HomeRefused::Unanswered),
                bytes: source.into_given_back(),
              })
            }
            crate::git_push::Carry::HomePair { names, pack, .. } => {
              crate::git_push::Carried::HomedPair {
                names: crate::vcs_store::homes::Homed {
                  outcome: Err(crate::vcs_store::homes::HomeRefused::Unanswered),
                  bytes: names.into_given_back(),
                },
                pack: crate::vcs_store::homes::Homed {
                  outcome: Err(crate::vcs_store::homes::HomeRefused::Unanswered),
                  bytes: pack.into_given_back(),
                },
                tickets: crate::git_push::PairTickets::default(),
              }
            }
            asked @ crate::git_push::Carry::HashNames(..) => {
              let (origin, shards) =
                with_state(|state| (state.shard, state.shards.clone())).ok_or("no state")?;
              crate::git_push::carry(origin, &shards, asked).await
            }
            crate::git_push::Carry::Land(_) => {
              return Err("Land asked after homing fell short".to_owned());
            }
          };
          with_state(|state| push.homed(state, fallen)).ok_or("no state")?;
        }
      }
      #[cfg(unix)]
      step @ Answering::Hook(_) => return Err(format!("no hook runs here: {step:?}")),
    }
  }
}

/// Shape: the files of [`t_goal93_a_greens_owed_push_is_built_from_its_packs_windows_let_go`]'s commit.
const LET_GO_FILES: usize = 200;

/// Goal 93 item 2b, reader (a) (main 01a20182 by w-git, 2026-11-22: once a push's windows were let go, its green's owed
/// push was refused building `Object { path: "f0", .., why: Malformed }`, its parked requests `ContentUnavailable`: the
/// build read its trees and blobs through `views`, whose stored read answers none on a let-go window). Do: push the
/// unborn default branch `main` at a commit of a flat tree of [`LET_GO_FILES`] files, a step at a time; let every window
/// of its staged pack go as landed; then reach its green through the door (`green_ready`) and wait for it to be made.
/// Expect: the windows let go; the green made once, holding every file with its bytes, each window it read brought back
/// from the node's store. Failing first: the build refused `Malformed`, the green never made.
#[test]
fn t_goal93_a_greens_owed_push_is_built_from_its_packs_windows_let_go() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let (first, objects) = flat_commit(LET_GO_FILES, "away", None);
  let repository = git_repository_on(&daemon, "owed-away");
  let (repository, green) = crate::daemon::observe_first(&daemon, move |state| {
    let green = state
      .db
      .partition()
      .repositories()
      .branch(repository, "main")
      .unwrap();
    (repository, green)
  });
  let pack = pack_of_objects(&objects);
  let create = request(
    &[("", &first.to_string(), b"refs/heads/main")],
    CAPABILITIES,
    &pack,
  );
  let (created, _) = pushed_in_steps(&daemon, repository, &create).unwrap();
  let let_go = crate::daemon::observe_first(&daemon, move |state| {
    crate::vcs_store::within_budget(state, 0, |stores| {
      let Some(content) = stores.content_mut() else {
        return 0;
      };
      let window = content.window();
      pack
        .chunks(window)
        .map(slates_vcs::ContentId::of)
        .filter(|id| {
          if content.mark_landed(id) {
            let _ = content.let_go_landed(id, None);
          }
          content.is_away(id)
        })
        .count()
    })
  });
  crate::daemon::observe_first(&daemon, move |state| {
    crate::green_ready::green_ready(state, green);
  });
  let began = std::time::Instant::now();
  while crate::daemon::observe_first(&daemon, move |state| {
    state.greens.is_owing(&green) && crate::green_ready::is_building(state, green)
  }) && began.elapsed() < std::time::Duration::from_secs(120)
  {}
  let (materialized, owing) = crate::daemon::observe_first(&daemon, move |state| {
    (
      state
        .refusals
        .get(crate::green_ready::MATERIALIZED)
        .copied()
        .unwrap_or(0),
      state.greens.is_owing(&green),
    )
  });
  let read = crate::daemon::observe_first(&daemon, move |state| files(state, repository, "main"));
  daemon.stop();
  assert_eq!(reasons(&created), [b"ok"]);
  assert!(let_go > 0, "the pack's windows let go");
  assert_eq!(
    (materialized, owing),
    (1, false),
    "made once from windows let go"
  );
  let expected: Vec<(String, Vec<u8>)> = (0..LET_GO_FILES)
    .map(|at| (format!("f{at:05}"), format!("away {at}\n").into_bytes()))
    .collect();
  assert_eq!(read, expected, "every file with its bytes");
}

/// A pack of `objects`, each whole, as stock git writes one.
/// Builds a pack holding `objects` whole (stored zlib), returning `(pack_bytes, offsets)`.
pub(crate) fn whole_pack_with_offsets(
  objects: &[(slates_git::object_name::Kind, Vec<u8>)],
) -> (Vec<u8>, Vec<u64>) {
  use slates_git::entry::{self, Header, Representation};
  let mut pack = Vec::new();
  let count = u32::try_from(objects.len()).unwrap();
  let mut writer = slates_git::pack::Writer::new(ObjectFormat::Sha1, count, &mut pack);
  let mut at = entry::PACK_HEADER_LEN;
  let mut offsets = Vec::with_capacity(objects.len());
  for (kind, content) in objects {
    offsets.push(at);
    let header = Header {
      representation: Representation::Whole(*kind),
      size: u64::try_from(content.len()).unwrap(),
    };
    let zlib = stored_zlib(content);
    entry::write(header, at, &mut writer).unwrap();
    slates_git::out::Out::put(&mut writer, &zlib);
    at += entry::written_len(header, at).unwrap() + u64::try_from(zlib.len()).unwrap();
  }
  writer.finish().unwrap();
  (pack, offsets)
}

fn pack_of_objects(objects: &[(slates_git::object_name::Kind, Vec<u8>)]) -> Vec<u8> {
  whole_pack_with_offsets(objects).0
}

/// A commit of a flat tree of `files` files, each saying `word` and its number, over `parent`: its id and its objects
/// (the commit, the tree, every blob).
fn flat_commit(
  files: usize,
  word: &str,
  parent: Option<ObjectId>,
) -> (ObjectId, Vec<(slates_git::object_name::Kind, Vec<u8>)>) {
  use slates_git::object_name::{Kind, name_of};
  let mut objects = Vec::new();
  let mut tree = Vec::new();
  for at in 0..files {
    let blob = format!("{word} {at}\n").into_bytes();
    let id = name_of(ObjectFormat::Sha1, Kind::Blob, &blob).unwrap();
    tree.extend_from_slice(format!("100644 f{at:05}\0").as_bytes());
    tree.extend_from_slice(id.as_bytes());
    objects.push((Kind::Blob, blob));
  }
  let tree_id = name_of(ObjectFormat::Sha1, Kind::Tree, &tree).unwrap();
  let parent = parent
    .map(|parent| format!("parent {parent}\n"))
    .unwrap_or_default();
  let commit = format!(
    "tree {tree_id}\n{parent}author A <a@example.com> 1700000000 +0000\n\
     committer A <a@example.com> 1700000000 +0000\n\n{word}\n"
  )
  .into_bytes();
  let commit_id = name_of(ObjectFormat::Sha1, Kind::Commit, &commit).unwrap();
  objects.insert(0, (Kind::Tree, tree));
  objects.insert(0, (Kind::Commit, commit));
  (commit_id, objects)
}

/// An annotated tag object named `name` of the object `target` of `kind`, in its format: its id and its bytes as git
/// writes them.
fn tag_object(name: &str, (target, kind): (ObjectId, &str)) -> (ObjectId, Vec<u8>) {
  use slates_git::object_name::{Kind, name_of};
  let bytes = format!(
    "object {target}\ntype {kind}\ntag {name}\ntagger A <a@example.com> 1700000000 +0000\n\n{name}\n"
  )
  .into_bytes();
  (name_of(target.format(), Kind::Tag, &bytes).unwrap(), bytes)
}

/// Main's order of 2026-11-21 (w-interop's A/B of record, r16: git/git's push refused every ref whose target is
/// neither a commit nor a tree, `junio-gpg-pub`, a blob, and `v1.0rc1` to `v1.0rc6`, so its clones were short of
/// them). Git lets a ref name any object, and stock `git daemon` takes them. Do: push `main` at a commit, then in one
/// push `refs/tags/junio-gpg-pub` naming a blob, `refs/tags/signed-blob` naming an annotated tag of that blob, and
/// `refs/tags/rc` naming an annotated tag of an annotated tag of the commit; then read the refs advertised, list the tags
/// with `peel` and fetch the three. Expect: every command `ok`; each ref advertised at the object it names; `ls-refs`
/// naming each tag peeled through every tag it names (the signed blob's to the blob, `rc` to the commit) and none for the
/// bare blob; the fetch's pack holding the blob, both tags, the inner tag and the commit. Red before the change: each
/// refused `ref names no tree` ("names neither a commit nor a tree").
#[test]
fn t_a836_refs_naming_a_blob_and_tags_of_tags_are_taken_and_advertised() {
  use slates_git::object_name::{Kind, name_of};
  on_stored_shard_awaited(["targets"], |[repository]| async move {
    let (first, objects) = flat_commit(1, "first", None);
    let created = [("", first.to_string(), b"refs/heads/main".to_vec())];
    let created: Vec<(&str, &str, &[u8])> = created
      .iter()
      .map(|(old, new, name)| (*old, new.as_str(), name.as_slice()))
      .collect();
    let received = pushed_awaited(
      repository,
      &request(&created, CAPABILITIES, &pack_of_objects(&objects)),
    )
    .await;
    assert_eq!(reasons(&received), [b"ok"]);
    let key = b"-----BEGIN PGP PUBLIC KEY BLOCK-----\n".to_vec();
    let blob = name_of(ObjectFormat::Sha1, Kind::Blob, &key).unwrap();
    let (signed, signed_bytes) = tag_object("signed-blob", (blob, "blob"));
    let (inner, inner_bytes) = tag_object("rc-inner", (first, "commit"));
    let (rc, rc_bytes) = tag_object("rc", (inner, "tag"));
    let objects = vec![
      (Kind::Blob, key),
      (Kind::Tag, signed_bytes),
      (Kind::Tag, inner_bytes),
      (Kind::Tag, rc_bytes),
    ];
    let named = [
      (blob, b"refs/tags/junio-gpg-pub".to_vec()),
      (signed, b"refs/tags/signed-blob".to_vec()),
      (rc, b"refs/tags/rc".to_vec()),
    ];
    let ids: Vec<String> = named.iter().map(|(id, _)| id.to_string()).collect();
    let commands: Vec<(&str, &str, &[u8])> = named
      .iter()
      .zip(&ids)
      .map(|((_, name), id)| ("", id.as_str(), name.as_slice()))
      .collect();
    let received = pushed_awaited(
      repository,
      &request(&commands, CAPABILITIES, &pack_of_objects(&objects)),
    )
    .await;
    on_state(|state| {
      let advertised = super::advertised_refs(state, repository);
      assert_eq!(
        reasons(&received),
        [b"ok", b"ok", b"ok"],
        "{:?}",
        received.outcomes
      );
      for (id, name) in &named {
        assert!(
          advertised.contains(&(*id, name.clone())),
          "{} not advertised at {id}: {advertised:?}",
          String::from_utf8_lossy(name)
        );
      }
      // Served as git serves them: `ls-refs` with `peel` names each tag's object peeled through every tag it names, and a
      // fetch wanting the three answers a pack holding them and everything they reach.
      let lines = tags_listed_peeled(state, repository);
      for expected in [
        format!("{blob} refs/tags/junio-gpg-pub"),
        format!("{signed} refs/tags/signed-blob peeled:{blob}"),
        format!("{rc} refs/tags/rc peeled:{first}"),
      ] {
        assert!(
          lines.contains(&expected),
          "{expected} not listed: {lines:?}"
        );
      }
      let ids = fetched_ids(state, repository, &[blob, signed, rc]);
      for id in [blob, signed, rc, inner, first] {
        assert!(ids.contains(&id), "{id} not fetched: {ids:?}");
      }
    });
  });
}

/// Shape: the commits, each tagged, of [`t_goal93_a_whole_clone_of_a_line_with_an_annotated_tag_of_every_commit_is_whole`]:
/// enough tags that their versions' runs overlap many times, as git/git's 1,012 tags on master's history do.
const TAGGED_LINE: usize = 40;

/// A commit of one file, `notes`, holding the first `at + 1` lines of a long text, over `parent`: a line of these is a
/// history git and the encoder store as deltas of one another, as git/git's is. Its id and its objects.
fn growing_commit(
  at: usize,
  parent: Option<ObjectId>,
) -> (ObjectId, Vec<(slates_git::object_name::Kind, Vec<u8>)>) {
  use slates_git::object_name::{Kind, name_of};
  let blob: Vec<u8> = (0..=at)
    .flat_map(|line| {
      format!("line {line:04} of the notes, long enough that a delta of the file is far smaller than the file\n")
        .into_bytes()
    })
    .collect();
  let blob_id = name_of(ObjectFormat::Sha1, Kind::Blob, &blob).unwrap();
  let mut tree = b"100644 notes\0".to_vec();
  tree.extend_from_slice(blob_id.as_bytes());
  let tree_id = name_of(ObjectFormat::Sha1, Kind::Tree, &tree).unwrap();
  let parent = parent
    .map(|parent| format!("parent {parent}\n"))
    .unwrap_or_default();
  let commit = format!(
    "tree {tree_id}\n{parent}author A <a@example.com> 1700000000 +0000\n\
     committer A <a@example.com> 1700000000 +0000\n\nnotes {at}\n"
  )
  .into_bytes();
  let commit_id = name_of(ObjectFormat::Sha1, Kind::Commit, &commit).unwrap();
  (
    commit_id,
    vec![
      (Kind::Commit, commit),
      (Kind::Tree, tree),
      (Kind::Blob, blob),
    ],
  )
}

/// Shape: the most turns [`t_goal93_a_whole_clone_of_a_line_with_an_annotated_tag_of_every_commit_is_whole`]'s encoding
/// may take before the test calls it unending: far past its versions' work done once.
const ENCODE_TURNS_BOUND: usize = 1 << 16;

/// Goal 93's whole-clone abort, its shape at a unit's scale (w-sessionlog's red by use: a whole clone of git/git pushed
/// to slates is aborted "possible repository corruption on the remote side" once master's annotated tags are pushed with
/// it; master alone, or master and one tag, clones whole). Do: push a line of [`TAGGED_LINE`] commits of a growing file
/// (deltas of one another) as `main` with an annotated tag of each commit, all in one push; fetch every ref's object as
/// `git clone` asks, `done`, first with nothing encoded, then once the repository's encoding is idle (from the versions'
/// kept fragments, A-718). Expect: the push `ok` for every ref; each fetch answered with no refusal, its pack whole and
/// holding every object pushed, each once. Not red at this scale (the abort needs git/git's, w-sessionlog bisecting):
/// kept as the shape's guard. It prints the encoding's turns, which grow with tags times history (each tag's first
/// version is encoded over everything it reaches): 41 versions, 11,733 turns here.
#[test]
fn t_goal93_a_whole_clone_of_a_line_with_an_annotated_tag_of_every_commit_is_whole() {
  use slates_git::object_name::Kind;
  on_stored_shard_awaited(["tagged-line"], |[repository]| async move {
    let mut objects = Vec::new();
    let mut commits = Vec::new();
    let mut parent = None;
    for at in 0..TAGGED_LINE {
      let (commit, made) = growing_commit(at, parent);
      objects.extend(made);
      commits.push(commit);
      parent = Some(commit);
    }
    let mut named: Vec<(ObjectId, Vec<u8>)> =
      vec![(*commits.last().unwrap(), b"refs/heads/main".to_vec())];
    for (at, commit) in commits.iter().enumerate() {
      let name = format!("v{at}");
      let (tag, bytes) = tag_object(&name, (*commit, "commit"));
      objects.push((Kind::Tag, bytes));
      named.push((tag, format!("refs/tags/{name}").into_bytes()));
    }
    let ids: Vec<String> = named.iter().map(|(id, _)| id.to_string()).collect();
    let commands: Vec<(&str, &str, &[u8])> = named
      .iter()
      .zip(&ids)
      .map(|((_, name), id)| ("", id.as_str(), name.as_slice()))
      .collect();
    let received = pushed_awaited(
      repository,
      &request(&commands, CAPABILITIES, &pack_of_objects(&objects)),
    )
    .await;
    assert!(
      reasons(&received).iter().all(|reason| reason == b"ok"),
      "{:?}",
      received.outcomes
    );
    on_state(|state| {
      use crate::vcs_store::upload::tests::{answered, fetch, pack_of};
      let wants: Vec<ObjectId> = named.iter().map(|(id, _)| *id).collect();
      let pushed_ids: std::collections::BTreeSet<ObjectId> = objects
        .iter()
        .map(|(kind, bytes)| {
          slates_git::object_name::name_of(ObjectFormat::Sha1, *kind, bytes).unwrap()
        })
        .collect();
      // Fetched as a fresh repository answers (nothing encoded yet), then from the versions' kept fragments (A-718), as a
      // daemon serves a clone once its encoding has run.
      for round in ["before the encoding", "from the kept fragments"] {
        if round == "from the kept fragments" {
          let mut turns = 0usize;
          while crate::vcs_store::git_encode::turn(state, repository)
            != crate::vcs_store::git_encode::Turned::Idle
          {
            turns += 1;
            assert!(turns < ENCODE_TURNS_BOUND, "an encoding that never ended");
          }
          let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
          eprintln!(
            "goal 93 tagged line: {} versions encoded in {turns} turns",
            count(crate::vcs_store::git_encode::ENCODED)
          );
        }
        let fetched = answered(
          state,
          (repository, &owner()),
          slates_git::upload::Asked::Request(&fetch(&wants, &[])),
        );
        assert_eq!(fetched.1, None, "the clone's fetch refused, {round}");
        let unpacked = slates_git::unpack::read_whole(
          &pack_of(&fetched.0),
          ObjectFormat::Sha1,
          &slates_git::unpack::NoIndex,
          &mut slates_git::Admission::new(u64::MAX),
        )
        .unwrap_or_else(|refused| panic!("not a whole pack {round}: {refused:?}"));
        let fetched_ids: std::collections::BTreeSet<ObjectId> =
          unpacked.objects.iter().map(|object| object.id).collect();
        assert_eq!(
          (unpacked.objects.len(), &fetched_ids),
          (pushed_ids.len(), &pushed_ids),
          "the clone holds every object pushed, each once, {round}"
        );
      }
    });
  });
}

/// Goal 93's whole-clone abort (w-sessionlog's reduction, 2026-11-21 16:15: a clone of git/git with 506 tags or more
/// stops waiting for the repository's encoding, `encode_for_fetch`'s bounded wait, and is answered while the encoding is
/// under way; its pack ends `aborting due to possible repository corruption on the remote side`, every clone after it
/// too). Do: push the tagged line of [`t_goal93_a_whole_clone_of_a_line_with_an_annotated_tag_of_every_commit_is_whole`];
/// turn its encoding a few turns at a time, and between each few fetch every ref's object, as a clone that stopped
/// waiting does, until the encoding is idle. Expect: every fetch answered with no refusal, its pack whole and holding
/// every object pushed, each once, whatever the encoding had kept so far. Not red at this scale, even fetched after every
/// turn (the abort needs git/git's: objects past a window and a first version that never finishes encoding); kept as the
/// guard of a fetch answered mid-encoding, and the HTTP edge now counts and logs a refused answer's cause.
#[test]
fn t_goal93_a_clone_answered_while_the_encoding_is_under_way_is_whole() {
  use slates_git::object_name::Kind;
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let mut objects = Vec::new();
  let mut commits = Vec::new();
  let mut parent = None;
  for at in 0..TAGGED_LINE {
    let (commit, made) = growing_commit(at, parent);
    objects.extend(made);
    commits.push(commit);
    parent = Some(commit);
  }
  let mut named: Vec<(ObjectId, Vec<u8>)> =
    vec![(*commits.last().unwrap(), b"refs/heads/main".to_vec())];
  for (at, commit) in commits.iter().enumerate() {
    let name = format!("v{at}");
    let (tag, bytes) = tag_object(&name, (*commit, "commit"));
    objects.push((Kind::Tag, bytes));
    named.push((tag, format!("refs/tags/{name}").into_bytes()));
  }
  let ids: Vec<String> = named.iter().map(|(id, _)| id.to_string()).collect();
  let commands: Vec<(&str, &str, &[u8])> = named
    .iter()
    .zip(&ids)
    .map(|((_, name), id)| ("", id.as_str(), name.as_slice()))
    .collect();
  let pushing = request(&commands, CAPABILITIES, &pack_of_objects(&objects));
  // The push a poll of its own, as each round below is: the shard steps between them, as a daemon's does.
  let repository = git_repository_on(&daemon, "encoding-under-way");
  let reasons_pushed = reasons(&pushed_on(&daemon, repository, &pushing));
  assert!(
    reasons_pushed.iter().all(|reason| reason == b"ok"),
    "{reasons_pushed:?}"
  );
  let pushed_ids: std::collections::BTreeSet<ObjectId> = objects
    .iter()
    .map(|(kind, bytes)| {
      slates_git::object_name::name_of(ObjectFormat::Sha1, *kind, bytes).unwrap()
    })
    .collect();
  let wants: Vec<ObjectId> = named.iter().map(|(id, _)| *id).collect();
  let mut fetches = 0usize;
  let mut rounds = 0usize;
  loop {
    let wanting = wants.clone();
    // A round: a few turns of the encoding, then a fetch of every ref's object as a clone that stopped waiting asks.
    let (fetched, idle) = crate::daemon::observe_first(&daemon, move |state| {
      let mut idle = false;
      for _ in 0..ENCODING_TURNS_BETWEEN_FETCHES {
        if crate::vcs_store::git_encode::turn(state, repository)
          == crate::vcs_store::git_encode::Turned::Idle
        {
          idle = true;
          break;
        }
      }
      (fetched_ids(state, repository, &wanting), idle)
    });
    fetches += 1;
    rounds += 1;
    let set: std::collections::BTreeSet<ObjectId> = fetched.iter().copied().collect();
    assert_eq!(
      (fetched.len(), &set),
      (pushed_ids.len(), &pushed_ids),
      "fetch {fetches}: every object pushed, each once"
    );
    if idle {
      break;
    }
    assert!(rounds < ENCODE_TURNS_BOUND, "an encoding that never ended");
  }
  daemon.stop();
  assert!(
    fetches > 1,
    "fetched only once: the encoding was never under way"
  );
}

/// Shape: the encoding's turns between two fetches of [`t_goal93_a_clone_answered_while_the_encoding_is_under_way_is_whole`]:
/// few enough that many fetches meet a version's encoding under way.
const ENCODING_TURNS_BETWEEN_FETCHES: usize = 1;

/// Goal 93's whole-clone abort, its likely cause (w-sessionlog's reduction: past ~500 tags of git/git a clone stops
/// waiting for the repository's encoding, `encode_for_fetch`'s bounded wait, which derives each version's reach sets
/// first, A-614 amended, and is answered with its pack unfinished). Do: push a line of [`PACED_HISTORY`] commits as one
/// create (its versions' reach sets deferred, as git/git's whole push leaves them), then, with no derivation run, fetch
/// its head as `git clone` asks. Expect: the fetch answered with no refusal, its pack whole, holding every object pushed,
/// each once: a fetch costs time, never its answer. Red before the fix: refused, the pack ended with git's abort words.
#[test]
fn t_goal93_a_clone_answered_before_its_reach_sets_are_derived_is_whole() {
  on_stored_shard_awaited(["underived"], |[repository]| async move {
    let mut objects = Vec::new();
    let mut parent = None;
    for at in 0..PACED_HISTORY {
      let (commit, made) = flat_commit(1, &format!("line {at}"), parent);
      objects.extend(made);
      parent = Some(commit);
    }
    let head = parent.unwrap();
    let head_hex = head.to_string();
    let created = [("", head_hex.as_str(), b"refs/heads/main".as_slice())];
    let received = pushed_awaited(
      repository,
      &request(&created, CAPABILITIES, &pack_of_objects(&objects)),
    )
    .await;
    assert_eq!(reasons(&received), [b"ok".to_vec()]);
    let fetched = on_state(|state| fetched_ids(state, repository, &[head]));
    let set: std::collections::BTreeSet<ObjectId> = fetched.iter().copied().collect();
    let pushed_ids: std::collections::BTreeSet<ObjectId> = objects
      .iter()
      .map(|(kind, bytes)| {
        slates_git::object_name::name_of(ObjectFormat::Sha1, *kind, bytes).unwrap()
      })
      .collect();
    assert_eq!((fetched.len(), &set), (pushed_ids.len(), &pushed_ids));
  });
}

/// Shape: r16's history at a unit's scale (main's ruling of 2026-11-21 22:40: git/git's master and its tags pushed
/// whole into an empty repository in one push): the commits of the line, a tag on every [`TAG_EVERY`]th.
const R16_HISTORY: usize = 1012;

/// Shape: how far apart r16's tags lie on its line: [`R16_HISTORY`] over this is 506 tags, w-sessionlog's count past
/// which the clone aborted.
const TAG_EVERY: usize = 2;

/// A commit of one small file of its own, `at`, over `parent`, as a long history's commits are at the scale a unit
/// test holds: its id and its objects (the commit, its tree, its blob).
fn line_commit(
  at: usize,
  parent: Option<ObjectId>,
) -> (ObjectId, Vec<(slates_git::object_name::Kind, Vec<u8>)>) {
  use slates_git::object_name::{Kind, name_of};
  let blob = format!("commit {at} of the line\n").into_bytes();
  let blob_id = name_of(ObjectFormat::Sha1, Kind::Blob, &blob).unwrap();
  let mut tree = b"100644 at\0".to_vec();
  tree.extend_from_slice(blob_id.as_bytes());
  let tree_id = name_of(ObjectFormat::Sha1, Kind::Tree, &tree).unwrap();
  let parent = parent
    .map(|parent| format!("parent {parent}\n"))
    .unwrap_or_default();
  let commit = format!(
    "tree {tree_id}\n{parent}author A <a@example.com> 1700000000 +0000\n\
     committer A <a@example.com> 1700000000 +0000\n\nline {at}\n"
  )
  .into_bytes();
  let commit_id = name_of(ObjectFormat::Sha1, Kind::Commit, &commit).unwrap();
  (
    commit_id,
    vec![
      (Kind::Commit, commit),
      (Kind::Tree, tree),
      (Kind::Blob, blob),
    ],
  )
}

/// A-850, r16's shape (main's ruling of 2026-11-21 22:40: git/git's master and its ~1,000 tags pushed whole into an
/// empty repository in one push never finished encoding, each tag's first version bringing everything its commit
/// reaches). Do: push a line of [`R16_HISTORY`] commits as `main` and an annotated tag of every [`TAG_EVERY`]th commit,
/// their commands sent by ref name as git sends them, into an empty repository in one push; derive every version's
/// sets; sum what each version of each ref brought (D(k), what its fragments encode); encode to the end; fetch every ref
/// whole. Expect: every ref `ok`; the sum exactly the objects pushed, each brought once (the derived multiple of history
/// and tags is one on a line: the push's commands are decided oldest commit first, so each create's search back at its
/// admission meets the move below it, its base, and brings only what that base does not reach); the search's counter
/// moved and within the history's commits; the encoding ends within its bound; the fetch's pack whole, every object
/// pushed once. Red before: each tag's first version brought its commit's whole history, about tags times history; with
/// the search but its commands decided as sent, 9,557 brought against 3,542 (2026-11-21, this Mac).
/// A pushed history: its objects (each a type and its bytes) and each ref's object and name.
type PushedHistory = (
  Vec<(slates_git::object_name::Kind, Vec<u8>)>,
  Vec<(ObjectId, Vec<u8>)>,
);

/// r16's history (A-850): a line of [`R16_HISTORY`] commits as `main` and an annotated tag of every [`TAG_EVERY`]th
/// commit, the refs sorted by name as git sends them.
fn r16_history() -> PushedHistory {
  use slates_git::object_name::Kind;
  let mut objects = Vec::new();
  let mut commits = Vec::new();
  let mut parent = None;
  for at in 0..R16_HISTORY {
    let (commit, made) = line_commit(at, parent);
    objects.extend(made);
    commits.push(commit);
    parent = Some(commit);
  }
  let mut named: Vec<(ObjectId, Vec<u8>)> =
    vec![(*commits.last().unwrap(), b"refs/heads/main".to_vec())];
  for (at, commit) in commits
    .iter()
    .enumerate()
    .filter(|(at, _)| at % TAG_EVERY == 0)
  {
    let name = format!("v{at}");
    let (tag, bytes) = tag_object(&name, (*commit, "commit"));
    objects.push((Kind::Tag, bytes));
    named.push((tag, format!("refs/tags/{name}").into_bytes()));
  }
  // Sent as git sends a push's commands, by ref name: v0, v10, v100, v1000, v1002, ..., far from the history's order.
  named.sort_by(|one, other| one.1.cmp(&other.1));
  (objects, named)
}

/// Turns `turn` a poll at a time on `daemon` until it answers `idle`, at most [`ENCODE_TURNS_BOUND`] times: the turns.
fn turned_to_idle<T: PartialEq + Send + 'static>(
  daemon: &crate::daemon::Daemon,
  turn: impl Fn(&mut ShardState) -> T + Clone + Send + 'static,
  idle: T,
) -> usize {
  let mut turns = 0usize;
  while crate::daemon::observe_first(daemon, turn.clone()) != idle {
    turns += 1;
    assert!(turns < ENCODE_TURNS_BOUND, "a turn that never ended");
  }
  turns
}

/// What every version of each of `names`' refs in `repository` brought, summed (D(k), what its fragments encode), and the
/// commits its admissions' searches back for a base met.
fn brought_and_searched(
  state: &mut ShardState,
  repository: RepositoryId,
  names: &[Vec<u8>],
) -> (u64, u64) {
  let keys: Vec<u64> = names
    .iter()
    .map(|name| {
      let name = std::str::from_utf8(name).unwrap();
      let green = state
        .db
        .partition()
        .repositories()
        .branch(repository, name.strip_prefix("refs/heads/").unwrap_or(name))
        .unwrap_or_else(|| panic!("{name} bound"));
      crate::vcs_store::green_key(green)
    })
    .collect();
  let lent = crate::vcs_store::Lent::new(&mut state.store, &mut state.vcs_stores);
  let (content, git) = lent.stores.git_ref(repository).expect("the store");
  let mut brought = 0u64;
  for key in keys {
    for version in 0..git.versions(key).len() {
      brought += git
        .repository
        .brought(content, key, version)
        .unwrap_or_else(|refused| panic!("{key} v{version}: {refused:?}"))
        .len();
    }
  }
  (brought, git.repository.counters().base_searched)
}

/// The reasons of `request` pushed to `repository` by its owner as an edge pushes one (`vcs_ssh::receive`'s steps): a
/// task on the daemon's first shard takes each step of the push on a poll of its own, the shard's state lent for each
/// and the task yielding between: each piece of the request as an edge hands it in, its end, and each step of its
/// answer, the names it asks to home carried between them. The test thread waits on the task's channel, never on the
/// shard. Until 2026-11-23 [`t_a850_r16_a_history_and_its_tags_pushed_whole_into_an_empty_repository_bring_each_object_once`]
/// drove its whole push inside one observation: 4,151 input pieces and 10,217 answer steps held the shard in one poll for
/// 1,540 to 1,763 ms on adacachy2 (a plain debug build), and under ThreadSanitizer past the watchdog's window, which ended
/// the library's test process (exit 4) with about 1,000 of its tests unrun.
fn pushed_a_step_a_poll(
  daemon: &crate::Daemon,
  repository: RepositoryId,
  request: &[u8],
) -> Vec<Vec<u8>> {
  let (sent, got) = std::sync::mpsc::channel();
  let request = request.to_vec();
  crate::daemon::observe_first(daemon, move |_| {
    let task = slates_rt::futures::spawn(async move {
      let _ = sent.send(stepped_drive(repository, &request).await);
    })
    .expect("the push's task");
    slates_rt::futures::detach(task).expect("the task detached");
  });
  got
    .recv()
    .expect("the push's task reported")
    .expect("the push answered")
}

/// The push of [`pushed_a_step_a_poll`], a step a poll: its reasons, or why it stopped.
async fn stepped_drive(repository: RepositoryId, request: &[u8]) -> Result<Vec<Vec<u8>>, String> {
  use crate::state::with_state;
  let mut push = with_state(|state| {
    ReceivePack::start(
      state,
      (&owner(), repository),
      true,
      &mut Vec::new(),
      Unpresented,
    )
  })
  .ok_or("no state to start")?
  .map_err(|failed| format!("not started: {failed:?}"))?;
  for piece in request.chunks(PIECE) {
    with_state(|state| push.input(state, piece))
      .ok_or("no state for the request")?
      .map_err(|failed| format!("not taken: {failed:?}"))?;
    slates_rt::futures::yield_now().await;
  }
  with_state(|state| push.end(state))
    .ok_or("no state for the end")?
    .map_err(|failed| format!("not ended: {failed:?}"))?;
  let mut answer = Vec::new();
  loop {
    slates_rt::futures::yield_now().await;
    let step = with_state(|state| push.answer_step(state, &mut answer))
      .ok_or("no state for a step")?
      .map_err(|failed| format!("a step failed: {failed:?}"))?;
    match step {
      Answering::Answered(received) => return Ok(reasons(&received)),
      Answering::Turned => {
        push.bring_back_waited().await;
        carry_awaited(&mut push).await?;
      }
      #[cfg(unix)]
      step @ Answering::Hook(_) => {
        return Err(format!("no hook runs where no view is shown: {step:?}"));
      }
    }
  }
}

/// A-850's r16 shape (main's ruling of 2026-11-21 22:40): do push a history of [`R16_HISTORY`] commits and a tag on every
/// [`TAG_EVERY`]th into an empty repository in one push, driven a step a poll as an edge drives it
/// ([`pushed_a_step_a_poll`]), then turn its derivation and its encoding to idle, a turn a poll. Expect every command
/// `ok`, each object brought once, the search back meeting at most the history's commits, and a clone holding every
/// object pushed, each once.
#[test]
fn t_a850_r16_a_history_and_its_tags_pushed_whole_into_an_empty_repository_bring_each_object_once()
{
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  // Kind (3) (main's rule of 2026-11-27 10:33): its fetches are answered in one synchronous step, which cannot await a
  // bring-back, and its point is each object brought once; the fetch over let-go windows:
  // `vcs_http::daemon_edge::tests::a_clone_of_a_pushed_pack_let_go_is_whole_holding_at_most_a_turns_windows`.
  crate::test_store::keep_landed(&daemon);
  let (objects, named) = r16_history();
  assert_eq!(
    named.len(),
    R16_HISTORY / TAG_EVERY + 1,
    "main and 506 tags"
  );
  let ids: Vec<String> = named.iter().map(|(id, _)| id.to_string()).collect();
  let commands: Vec<(&str, &str, &[u8])> = named
    .iter()
    .zip(&ids)
    .map(|((_, name), id)| ("", id.as_str(), name.as_slice()))
    .collect();
  let pushing = request(&commands, CAPABILITIES, &pack_of_objects(&objects));
  // Each step of the push a poll of its own, and each turn of the derivation and of the encoding below one too: the
  // shard steps between them, as a daemon's does.
  let repository = git_repository_on(&daemon, "r16-shape");
  let reasons_pushed = pushed_a_step_a_poll(&daemon, repository, &pushing);
  assert!(
    reasons_pushed.iter().all(|reason| reason == b"ok"),
    "{reasons_pushed:?}"
  );
  turned_to_idle(
    &daemon,
    move |state| crate::vcs_store::git_derive::turn(state, repository),
    crate::vcs_store::git_derive::Turned::Idle,
  );
  let names: Vec<Vec<u8>> = named.iter().map(|(_, name)| name.clone()).collect();
  let (brought, searched) = crate::daemon::observe_first(&daemon, move |state| {
    brought_and_searched(state, repository, &names)
  });
  assert_eq!(
    brought,
    u64::try_from(objects.len()).unwrap(),
    "each object brought once: each tag's first version brings what the tag below it does not reach"
  );
  assert!(
    searched > 0 && searched <= u64::try_from(R16_HISTORY).unwrap(),
    "the search back met {searched} commits"
  );
  let turns = turned_to_idle(
    &daemon,
    move |state| crate::vcs_store::git_encode::turn(state, repository),
    crate::vcs_store::git_encode::Turned::Idle,
  );
  eprintln!("A-850 r16 shape: the encoding ended in {turns} turns");
  let pushed_ids: std::collections::BTreeSet<ObjectId> = objects
    .iter()
    .map(|(kind, bytes)| {
      slates_git::object_name::name_of(ObjectFormat::Sha1, *kind, bytes).unwrap()
    })
    .collect();
  let wants: Vec<ObjectId> = named.iter().map(|(id, _)| *id).collect();
  let fetched =
    crate::daemon::observe_first(&daemon, move |state| fetched_ids(state, repository, &wants));
  daemon.stop();
  let set: std::collections::BTreeSet<ObjectId> = fetched.iter().copied().collect();
  assert_eq!(
    (fetched.len(), &set),
    (pushed_ids.len(), &pushed_ids),
    "the clone holds every object pushed, each once"
  );
}

/// `repository`'s tags as `ls-refs` with `peel` lists them to its owner, a line each.
fn tags_listed_peeled(state: &mut ShardState, repository: RepositoryId) -> Vec<String> {
  use crate::vcs_store::upload::tests::{answered, lines_of, request as upload_request};
  let asking = ["peel".to_owned(), "ref-prefix refs/tags/".to_owned()];
  let listed = answered(
    state,
    (repository, &owner()),
    slates_git::upload::Asked::Request(&upload_request("ls-refs", &asking)),
  );
  assert_eq!(listed.1, None, "ls-refs refused");
  lines_of(&listed.0)
    .iter()
    .map(|line| String::from_utf8_lossy(line).trim_end().to_owned())
    .collect()
}

/// The objects of the pack a fetch of `wants` from `repository` answers its owner.
fn fetched_ids(
  state: &mut ShardState,
  repository: RepositoryId,
  wants: &[ObjectId],
) -> Vec<ObjectId> {
  use crate::vcs_store::upload::tests::{answered, fetch, pack_of};
  let fetched = answered(
    state,
    (repository, &owner()),
    slates_git::upload::Asked::Request(&fetch(wants, &[])),
  );
  assert_eq!(fetched.1, None, "fetch refused");
  let unpacked = slates_git::unpack::read_whole(
    &pack_of(&fetched.0),
    ObjectFormat::Sha1,
    &slates_git::unpack::NoIndex,
    &mut slates_git::Admission::new(u64::MAX),
  )
  .expect("a whole pack");
  unpacked.objects.iter().map(|object| object.id).collect()
}

/// Shape: the files of a flat head in [`t_a752_a_push_over_a_flat_head_builds_its_work_a_unit_at_a_time`], as w-git
/// measured (3,500); fewer in debug, where every unit is slower, to keep the test's time.
const FLAT_FILES: usize = if cfg!(debug_assertions) { 1_500 } else { 3_500 };

/// What a push driven step by step on a daemon's shard answered, and how its steps ran; or why the drive stopped.
type Stepped = Result<(Received, Drive), String>;

/// How a push's steps ran ([`pushed_in_steps`]).
#[derive(Debug, Default, Clone, Copy)]
struct Drive {
  /// Its longest step, nanoseconds: the whole step, its build's turn and whatever else ran in that poll.
  longest_ns: u64,
  /// Its steps that ran units of its work's build and also recorded its entry (A-752: none; a step finishing the build
  /// yields before the verdict and the landing).
  built_and_landed: u64,
}

/// `request` pushed to `repository` by its owner by a task on the daemon's shard, a step at a time, yielding the shard
/// between every two steps as an edge's task does (each step a poll of its own, so the watchdog sees each).
fn pushed_in_steps(daemon: &crate::Daemon, repository: RepositoryId, request: &[u8]) -> Stepped {
  let (sent, got) = std::sync::mpsc::channel();
  let request = request.to_vec();
  crate::daemon::observe_first(daemon, move |_| {
    let task = slates_rt::futures::spawn(async move {
      let _ = sent.send(stepped(repository, &request).await);
    })
    .expect("the push's task");
    slates_rt::futures::detach(task).expect("the task detached");
  });
  got
    .recv_timeout(std::time::Duration::from_secs(600))
    .unwrap_or_else(|_| Err("the push did not answer within the test's bound".to_owned()))
}

/// The push of [`pushed_in_steps`], driven.
async fn stepped(repository: RepositoryId, request: &[u8]) -> Stepped {
  use crate::state::with_state;
  let mut drive = Drive::default();
  let mut timed = |began: std::time::Instant| {
    let took = u64::try_from(began.elapsed().as_nanos()).unwrap_or(u64::MAX);
    drive.longest_ns = drive.longest_ns.max(took);
  };
  let mut push = with_state(|state| {
    ReceivePack::start(
      state,
      (&owner(), repository),
      false,
      &mut Vec::new(),
      Unpresented,
    )
  })
  .ok_or("no state to start")?
  .map_err(|failed| format!("not started: {failed:?}"))?;
  for piece in request.chunks(4096) {
    let began = std::time::Instant::now();
    with_state(|state| push.input(state, piece))
      .ok_or("no state for the request")?
      .map_err(|failed| format!("not taken: {failed:?}"))?;
    timed(began);
    slates_rt::futures::yield_now().await;
  }
  with_state(|state| push.end(state))
    .ok_or("no state for the end")?
    .map_err(|failed| format!("not ended: {failed:?}"))?;
  let mut answer = Vec::new();
  let mut mixed = 0u64;
  let received = loop {
    let seen = with_state(|state| step_seen(state, repository)).ok_or("no state to see")?;
    let began = std::time::Instant::now();
    let step = with_state(|state| push.answer_step(state, &mut answer))
      .ok_or("no state for a step")?
      .map_err(|failed| format!("a step failed: {failed:?}"))?;
    timed(began);
    let after = with_state(|state| step_seen(state, repository)).ok_or("no state to see")?;
    mixed = mixed.saturating_add(u64::from(after.0 != seen.0 && after.1 != seen.1));
    match step {
      Answering::Answered(received) => break *received,
      Answering::Turned => {
        slates_rt::futures::yield_now().await;
        carry_awaited(&mut push).await?;
      }
      #[cfg(unix)]
      Answering::Hook(_) => return Err("no hook is configured".to_owned()),
    }
  };
  drive.built_and_landed = mixed;
  Ok((received, drive))
}

/// What a step of [`stepped`] is judged by: the shard's build units so far, and `repository`'s recorded objects (an
/// entry's landing records them).
fn step_seen(state: &ShardState, repository: RepositoryId) -> (u64, usize) {
  let objects = state.db.partition().repositories().object_count(repository);
  (state.push_turns.units, objects)
}

/// A-752 (main's order of 2026-11-20, w-git's measure: one command bringing 3,502 objects over a flat 3,500-file tree
/// built its work in one step, 374 to 642 ms debug, so a monorepo's push would outlast the watchdog), with A-783's rule
/// (a turn yields at its quantum when someone waits). Do: create `main` at a flat tree of [`FLAT_FILES`] files, then push
/// a commit changing every file, answering a step at a time, no one else on the shard; then fetch `main`'s head. Expect:
/// both `ok`; the update's build a unit at a time (a unit a file at least) in more than one turn, its turns going on past
/// their first quantum while no one waited (`more_quanta` moved), none past its ceiling (the watchdog's look) by more
/// than a unit and its opening, and none past its budget (`push.build.past_budget` 0); the fetch holding every object
/// both pushes brought, each once. How many quanta a turn spans is the host's speed over its quantum, not the build's
/// slicing: "a tenth as many turns as quanta" failed 1 in 3 alone at load ~40, "960 turns for 8081 quanta", every turn
/// within its bounds (main 01a20182's order of 2026-11-22 06:13).
#[test]
fn t_a752_a_push_over_a_flat_head_builds_its_work_a_unit_at_a_time() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  crate::test_store::keep_landed(&daemon);
  let repository = git_repository_on(&daemon, "flat");
  let (first, first_objects) = flat_commit(FLAT_FILES, "first", None);
  let create = request(
    &[("", &first.to_string(), b"refs/heads/main")],
    CAPABILITIES,
    &pack_of_objects(&first_objects),
  );
  let created = pushed_in_steps(&daemon, repository, &create);
  let before = crate::daemon::observe_first(&daemon, |state| state.push_turns);
  let (second, objects) = flat_commit(FLAT_FILES, "second", Some(first));
  let update = request(
    &[(&first.to_string(), &second.to_string(), b"refs/heads/main")],
    CAPABILITIES,
    &pack_of_objects(&objects),
  );
  let updated = pushed_in_steps(&daemon, repository, &update);
  let after = crate::daemon::observe_first(&daemon, |state| state.push_turns);
  let fetched = crate::daemon::observe_first(&daemon, move |state| {
    fetched_ids(state, repository, &[second])
  });
  daemon.stop();
  let (created, created_drive) = created.unwrap();
  let (updated, updated_drive) = updated.unwrap();
  eprintln!(
    "A-752 flat {FLAT_FILES}: create's {created_drive:?}, update's {updated_drive:?}; builds before {before:?} after \
     {after:?}"
  );
  assert_eq!(reasons(&created), [b"ok"]);
  assert_eq!(reasons(&updated), [b"ok"]);
  let turns = after.turns - before.turns;
  let quanta = (after.more_quanta - before.more_quanta) + turns;
  // A unit at a time still: a unit a file at least, whatever quantum the shard keeps. (The rule is units, not quanta:
  // how many quanta the units span is the machine's speed over its live quantum, which load and few CPUs raise; "more
  // quanta than files" failed under load, 1 in 2 at load 12.8, with every unit still its own.)
  let units = after.units - before.units;
  assert!(
    units >= FLAT_FILES as u64,
    "the update's work ran {units} units for {FLAT_FILES} files"
  );
  // Sliced: more than one turn. A-783: no one waited, so turns went on past their first quantum.
  assert!(
    turns > 1 && after.more_quanta > before.more_quanta,
    "{turns} turns for {quanta} quanta: the build was not sliced, or its turns did not go on while no one waited"
  );
  let ceiling = crate::daemon::HEARTBEAT_NS;
  assert!(
    after.longest_ns <= ceiling + after.longest_unit_ns + after.longest_opening_ns,
    "a turn of {} ns past its {ceiling} ns ceiling",
    after.longest_ns
  );
  assert_eq!(after.past_budget, 0, "{after:?}");
  a752_steps_within_their_ceiling(updated_drive, &after);
  let brought: std::collections::BTreeSet<ObjectId> = first_objects
    .into_iter()
    .chain(objects)
    .map(|(kind, bytes)| {
      slates_git::object_name::name_of(ObjectFormat::Sha1, kind, &bytes).unwrap()
    })
    .collect();
  let set: std::collections::BTreeSet<ObjectId> = fetched.iter().copied().collect();
  assert_eq!(
    (fetched.len(), &set),
    (brought.len(), &brought),
    "the fetch of main's head holds every object both pushes brought, each once"
  );
}

/// A-752 part 3 (main's ruling of 2026-11-27 23:21): the whole step, not only its build's turn, within the ceiling by a
/// unit and its opening; and no step both building the work's units and landing its entry. The last build turn and the
/// landing ran in one poll before: 80.8 + 42.8 ms, a 124 ms step, while the turn alone kept its bound.
fn a752_steps_within_their_ceiling(drive: Drive, turns: &super::PushTurns) {
  assert_eq!(
    drive.built_and_landed, 0,
    "a step built the work's last units and landed its entry in one poll: {drive:?}"
  );
  let ceiling = crate::daemon::HEARTBEAT_NS;
  let bound = ceiling
    .saturating_add(turns.longest_unit_ns)
    .saturating_add(turns.longest_opening_ns);
  assert!(
    drive.longest_ns <= bound,
    "a step of {} ns past its {ceiling} ns ceiling by more than a unit and its opening",
    drive.longest_ns
  );
}

/// Shape: the files of the flat head [`a752_b1_a_git_update_is_judged_ahead_of_its_landing_step`] pushes over: a few
/// units of build, enough for a work with a verdict to judge.
const AHEAD_FILES: usize = 64;

/// The update counters of a push's landing on `daemon`'s first shard (`repository::push`): the most works one landing
/// step judged itself, the slices of updates judged ahead of a landing step, and the updates judged ahead that a step
/// could not take.
fn landing_counters(daemon: &crate::Daemon) -> (u64, u64, u64) {
  use crate::repository::push::{LANDING_STEP_WORKS, UPDATE_MISSES, UPDATE_SLICES};
  crate::daemon::observe_first(daemon, |state| {
    let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
    (
      count(LANDING_STEP_WORKS),
      count(UPDATE_SLICES),
      count(UPDATE_MISSES),
    )
  })
}

/// A-752 part 3c Unit B, B1 (main's rulings of 2026-11-28 05:15, W1, and 10:14: git judges its updates ahead through the
/// prepared-updates seam Mercurial's landing already uses, one path for both). Do: create `main` at a flat tree of
/// [`AHEAD_FILES`] files, then push a commit changing every file, answering a step at a time, without `atomic` and then
/// with it (a second ref). Expect: every push `ok`; no landing step judging an update's work itself
/// (`repository.push.landing_step_works_most` 0); each update judged ahead of its step (`repository.push.update_slices`
/// moved by one an update) and taken by it (`repository.push.update_misses` 0). Red before: git's landing step judged
/// the work itself (works 1, slices 0).
#[test]
fn a752_b1_a_git_update_is_judged_ahead_of_its_landing_step() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  crate::test_store::keep_landed(&daemon);
  let repository = git_repository_on(&daemon, "ahead");
  let mut outcomes = Vec::new();
  for (branch, capabilities) in [
    (&b"refs/heads/main"[..], CAPABILITIES),
    (&b"refs/heads/atomic"[..], ATOMIC),
  ] {
    let word = String::from_utf8_lossy(branch).replace('/', "-");
    let (first, first_objects) = flat_commit(AHEAD_FILES, &format!("{word} first"), None);
    let create = request(
      &[("", &first.to_string(), branch)],
      capabilities,
      &pack_of_objects(&first_objects),
    );
    outcomes.push(pushed_in_steps(&daemon, repository, &create));
    let (second, objects) = flat_commit(AHEAD_FILES, &format!("{word} second"), Some(first));
    let update = request(
      &[(&first.to_string(), &second.to_string(), branch)],
      capabilities,
      &pack_of_objects(&objects),
    );
    outcomes.push(pushed_in_steps(&daemon, repository, &update));
  }
  let (in_step, slices, misses) = landing_counters(&daemon);
  daemon.stop();
  for outcome in outcomes {
    let (received, _) = outcome.unwrap();
    assert_eq!(reasons(&received), [b"ok"]);
  }
  assert_eq!(
    (in_step, slices, misses),
    (0, 2, 0),
    "(the most works a landing step judged itself, the slices judged ahead, the updates a step could not take)"
  );
}

/// A-724 piece 8c and A-722's record v4 (main's rulings of 2026-11-20: a record names its names and its pack only once
/// they are durable at `f + 1` in the region). Do: with version 4 on for the shard, push stock git's `create` and
/// `update`, driving each answer as an edge does (a turn, a yield, the names and then the pack it asks to home homed in
/// the region, the home publishing itself), then make the store again from the log. Expect: both pushes answered `ok`;
/// each record that names objects version 4, naming its names and its pack by the identities the region homed; and
/// the store made again from those records equal to the live one. Every wait
/// is on its event (an answer, a channel), none on a fixed time: a loaded machine is the norm.
/// A-916 (main 01a20182's ruling (b1) of 2026-11-25, t_a724's replay diff diagnosed by instrument). Do: t_a724's two
/// pushes to `main`, each followed by a fetch's derivation (`git_derive::derive_for_read`), then the store made again
/// from its records compared with the live one (`assert_made_again_whole`). Expect: equal. Red before: the second
/// push's commit kept a reach value (`keep_values`) because the fetch had derived the version before it, a value no
/// code read and the replay, committing with nothing derived between, never made: live [false, true] against rebuilt
/// [false, false].
#[test]
fn a916_a_fetch_derived_between_two_pushes_leaves_the_store_its_records_make_again() {
  let (_store, daemon) = crate::test_store::audit_daemon_of_stored(1);
  crate::test_store::keep_landed(&daemon);
  let (sent, got) = std::sync::mpsc::channel();
  let repository = git_repository_on(&daemon, "derived-between");
  crate::daemon::observe_first(&daemon, move |_| {
    let requests: Vec<Vec<u8>> = chain()
      .into_iter()
      .take(2)
      .map(|(scenario, _)| scenario.request.to_vec())
      .collect();
    let task = slates_rt::futures::spawn(async move {
      let mut answered = true;
      for request in requests {
        answered &= homed_drive(repository, &request).await.is_ok();
        crate::vcs_store::git_derive::derive_for_read(repository).await;
      }
      let _ = sent.send((repository, answered));
    })
    .expect("the pushes' task");
    slates_rt::futures::detach(task).expect("detached");
  });
  let (repository, answered) = got.recv().expect("the pushes answered");
  let (checked, sent) = std::sync::mpsc::channel();
  crate::daemon::observe_first(&daemon, move |state| {
    let main = state
      .db
      .partition()
      .repositories()
      .branch(repository, "main")
      .expect("main");
    crate::vcs_store::tests::assert_made_again_whole(
      state,
      repository,
      &[crate::vcs_store::green_key(main)],
    );
    let _ = checked.send(());
  });
  let made_again = sent.recv().is_ok();
  daemon.stop();
  assert!(answered, "both pushes answered");
  assert!(made_again, "the store made again equal to the live one");
}

#[test]
fn t_a724_a_pushs_record_names_its_names_once_they_are_homed_in_the_region() {
  let (_store, daemon) = crate::test_store::audit_daemon_of_stored(1);
  crate::test_store::keep_landed(&daemon);
  let (sent, got) = std::sync::mpsc::channel();
  let repository = git_repository_on(&daemon, "homed");
  crate::daemon::observe_first(&daemon, move |_| {
    let requests: Vec<Vec<u8>> = chain()
      .into_iter()
      .take(2)
      .map(|(scenario, _)| scenario.request.to_vec())
      .collect();
    let task = slates_rt::futures::spawn(async move {
      let mut outcome = Vec::new();
      for request in requests {
        outcome.push(homed_drive(repository, &request).await);
      }
      let _ = sent.send((repository, outcome));
    })
    .expect("the pushes' task");
    slates_rt::futures::detach(task).expect("detached");
  });
  let (repository, outcome) = got.recv().expect("the pushes answered");
  for received in &outcome {
    let received = received.as_ref().expect("answered");
    assert!(
      reasons(received).iter().all(|reason| reason == b"ok"),
      "{:?}",
      received.outcomes
    );
  }
  let (checked, sent) = std::sync::mpsc::channel();
  crate::daemon::observe_first(&daemon, move |state| {
    let records = crate::vcs_store::tests::records(state, repository);
    let versions: Vec<u32> = records
      .iter()
      .map(|record| u32::from_le_bytes(record[4..8].try_into().unwrap()))
      .collect();
    let main = state
      .db
      .partition()
      .repositories()
      .branch(repository, "main")
      .expect("main");
    crate::vcs_store::tests::assert_made_again_whole(
      state,
      repository,
      &[crate::vcs_store::green_key(main)],
    );
    let _ = checked.send(versions);
  });
  let versions = sent.recv().expect("checked");
  assert!(!versions.is_empty(), "no record");
  assert!(
    versions
      .iter()
      .all(|version| *version == crate::vcs_store::record::VERSION_LANDED),
    "versions {versions:?}"
  );
}

/// A-724 piece 8c and A-767 C5 (a replay reads a record's names locally, else from the node's changeset store; a node
/// whose store lacks the changeset reads them from their region homes). Do: on a store-backed node of four shards, with
/// the homing on, push stock git's `create` on a shard that is not its names' home (pushed again on another where the
/// first was); drop the names from that owner's content store; make the store again from the log, a task on the owner
/// waiting for the rebuild's end. Expect: the rebuild reads the record's changeset back from the node's store before its
/// replay (counted read), and the store made again is the live one. Every wait is on its event, none on a fixed time: a
/// loaded machine is the norm.
#[test]
fn t_a767_c5_a_rebuild_reads_a_records_names_back_from_the_nodes_store() {
  let (_store, daemon) = crate::test_store::audit_daemon_of_stored(4);
  let (first, identity, home) = pushed_v3_at(&daemon, 0, "fetched");
  let (partition, repository) =
    match crate::daemon::observe_at(&daemon, 0, |state| state.shard) == home {
      false => (0, first),
      true => (1, pushed_v3_at(&daemon, 1, "fetched-again").0),
    };
  let (sent, got) = std::sync::mpsc::channel();
  crate::daemon::observe_at(&daemon, partition, move |state| {
    let owner_shard = state.shard;
    crate::vcs_store::release_names(state, &identity);
    let main = state
      .db
      .partition()
      .repositories()
      .branch(repository, "main")
      .expect("main");
    let before = state
      .refusals
      .get(crate::vcs_store::CHANGESET_READ)
      .copied()
      .unwrap_or(0);
    crate::vcs_store::rebuild(state, repository);
    // The rebuild's end, waited for on the owner shard: its event, not a time.
    let task = slates_rt::futures::spawn(async move {
      loop {
        let ended = crate::state::with_state(|state| {
          state.vcs_stores.unrecovered(repository).is_none()
            && !state.vcs_stores.rebuilding(repository)
        });
        if ended != Some(false) {
          break;
        }
        slates_rt::futures::yield_now().await;
      }
      let fetched = crate::state::with_state(|state| {
        state
          .refusals
          .get(crate::vcs_store::CHANGESET_READ)
          .copied()
          .unwrap_or(0)
      })
      .unwrap_or(0);
      let _ = sent.send((owner_shard, fetched > before, main));
    })
    .expect("the rebuild's watch");
    slates_rt::futures::detach(task).expect("detached");
  });
  let (owner_shard, fetched, main) = got.recv().expect("the rebuild ended");
  assert_ne!(
    home, owner_shard,
    "the names' home is the owner shard: the case reads nothing from the region"
  );
  assert!(
    fetched,
    "the names were not read back from the node's store"
  );
  let (whole, compared) = std::sync::mpsc::channel();
  crate::daemon::observe_at(&daemon, partition, move |state| {
    crate::vcs_store::tests::assert_made_again_whole(
      state,
      repository,
      &[crate::vcs_store::green_key(main)],
    );
    let _ = whole.send(());
  });
  compared.recv().expect("compared");
}

/// Stock git's `create` pushed with version 3 on into a new repository `name` on `daemon`'s shard at `partition`, its
/// answer awaited (its event): the repository, its record's names' identity, and the shard that is the names' home.
fn pushed_v3_at(
  daemon: &crate::Daemon,
  partition: usize,
  name: &'static str,
) -> (RepositoryId, slates_vcs::ContentId, u16) {
  let (sent, got) = std::sync::mpsc::channel();
  let repository = crate::test_store::create_on(
    daemon,
    partition,
    &owner(),
    (name, VcsTool::Git, WireFormat::Sha1, "main"),
  )
  .0;
  crate::daemon::observe_at(daemon, partition, move |_| {
    let request = chain()
      .into_iter()
      .next()
      .map(|(scenario, _)| scenario.request.to_vec())
      .expect("create");
    let task = slates_rt::futures::spawn(async move {
      let answered = homed_drive(repository, &request).await;
      let _ = sent.send((repository, answered.map(|_| ())));
    })
    .expect("the push's task");
    slates_rt::futures::detach(task).expect("detached");
  });
  let (repository, answered) = got.recv().expect("the push answered");
  answered.expect("the push answered ok");
  crate::daemon::observe_at(daemon, partition, move |state| {
    let record = crate::vcs_store::tests::records(state, repository)
      .pop()
      .expect("a record");
    let (identity, _) = crate::vcs_store::record::Record::decode(
      &record,
      slates_git::object_name::ObjectFormat::Sha1,
    )
    .expect("decoded")
    .named
    .expect("version 3");
    let home = crate::vcs_store::homes::home_of(&state.shards, &identity).expect("a home");
    (repository, identity, home)
  })
}

/// A-724 piece 8c (the takeover test's fix): a push's records ride its repository's names log. Do: push stock git's
/// `create`, then take the state logs' records the partition handed on. Expect: a names-log record carrying the push's
/// record (`LoggedChange::Objects`), the same bytes the repository's register keeps.
#[test]
fn t_a724_a_pushs_record_rides_its_repositorys_names_log() {
  on_stored_shard_awaited(["shipped"], |[repository]| async move {
    let _ = on_state(|state| state.db.take_state_log_records());
    pushed_from_the_fixtures_awaited(repository, &["create"]).await;
    on_state(|state| {
      let records = state.db.take_state_log_records();
      let carried: Vec<Vec<u8>> = records
        .iter()
        .filter(|record| {
          record.repository == repository && record.log == slates_db::catalog::StateLog::Names
        })
        .flat_map(|record| record.changes.iter())
        .filter_map(|change| match change {
          slates_db::catalog::LoggedChange::Objects { record } => Some(record.clone()),
          _ => None,
        })
        .collect();
      let kept: Vec<Vec<u8>> = crate::vcs_store::tests::records(state, repository);
      assert!(
        !carried.is_empty(),
        "no names record carried the push's record: {records:?}"
      );
      assert_eq!(carried, kept);
    });
  });
}

/// A-724 piece 8c and C5 part 2b piece 2 (a decision never waits for a homing nobody runs, found by the takeover test;
/// and no record names a push's objects inline). Do: push stock git's `create` through a driver that never takes the
/// homing its decision asks for. Expect: the push refused `Unlanded(HomingUntaken)`, the untaken homing counted, and the repository's
/// register holding no record. Red before piece 2: answered `ok`, its record version 2.
#[test]
fn t_a767_c5b_a_push_whose_homing_no_edge_takes_is_refused() {
  on_stored_shard_with(["untaken"], |state, [repository]| {
    let request = chain()
      .into_iter()
      .next()
      .map(|(scenario, _)| scenario.request.to_vec())
      .expect("create");
    let (_, mut push) = started(state, repository);
    for piece in request.chunks(PIECE) {
      push.input(state, piece).expect("taken");
    }
    push.end(state).expect("ended");
    let mut answer = Vec::new();
    let refused = loop {
      match push.answer_step(state, &mut answer) {
        Ok(Answering::Answered(_)) => break None,
        Ok(Answering::Turned) => {}
        #[cfg(unix)]
        Ok(step @ Answering::Hook(_)) => panic!("no hook runs here: {step:?}"),
        Err(failed) => break Some(format!("{failed:?}")),
      }
    };
    assert_eq!(refused.as_deref(), Some("Unlanded(HomingUntaken)"));
    assert_eq!(
      state
        .refusals
        .get(crate::vcs_store::homes::HOMING_UNTAKEN)
        .copied(),
      Some(1)
    );
    assert_eq!(
      records(state, repository),
      0,
      "nothing of the push in the register"
    );
  });
}

/// A pack as stock git's client sends a history: `objects` in order, each whole but the blobs after the first, each a
/// REF_DELTA against the blob before it (`slates_git::store::delta_of`), every entry's data in stored zlib blocks.
fn deltified_pack(objects: &[(slates_git::object_name::Kind, Vec<u8>)]) -> Vec<u8> {
  use slates_git::entry::{self, Header, Representation};
  use slates_git::object_name::Kind;
  let mut pack = Vec::new();
  let count = u32::try_from(objects.len()).unwrap();
  let mut writer = slates_git::pack::Writer::new(ObjectFormat::Sha1, count, &mut pack);
  let mut at = entry::PACK_HEADER_LEN;
  let mut previous: Option<&Vec<u8>> = None;
  for (kind, content) in objects {
    let delta = match (kind, previous) {
      (Kind::Blob, Some(base)) => slates_git::store::delta_of(base, content).map(|delta| {
        let base = slates_git::object_name::name_of(ObjectFormat::Sha1, Kind::Blob, base).unwrap();
        (base, delta)
      }),
      _ => None,
    };
    let (header, data) = match delta {
      Some((base, delta)) => (
        Header {
          representation: Representation::RefDelta { base },
          size: u64::try_from(delta.len()).unwrap(),
        },
        stored_zlib(&delta),
      ),
      None => (
        Header {
          representation: Representation::Whole(*kind),
          size: u64::try_from(content.len()).unwrap(),
        },
        stored_zlib(content),
      ),
    };
    if *kind == Kind::Blob {
      previous = Some(content);
    }
    entry::write(header, at, &mut writer).unwrap();
    slates_git::out::Out::put(&mut writer, &data);
    at += entry::written_len(header, at).unwrap() + u64::try_from(data.len()).unwrap();
  }
  writer.finish().unwrap();
  pack
}

/// Format: what an entry may carry past the pushed one's bytes when it is sent on (A-859): its header written again,
/// at most a type-and-size's varint and an offset's (ten bytes each for a 64-bit value), and a reference delta's base
/// named by its id in place of an offset (twenty bytes, SHA-1).
const REUSED_ENTRY_SLACK: usize = 10 + 10 + 20;

/// A line of [`TAGGED_LINE`] growing commits, each tagged: its objects (every commit's, then every tag's) and its refs
/// in name order (`refs/heads/main` at the last commit, `refs/tags/v<n>` at each commit's tag).
#[allow(clippy::type_complexity)]
fn tagged_line() -> (
  Vec<(slates_git::object_name::Kind, Vec<u8>)>,
  Vec<(ObjectId, Vec<u8>)>,
) {
  use slates_git::object_name::Kind;
  let mut objects = Vec::new();
  let mut commits = Vec::new();
  let mut parent = None;
  for at in 0..TAGGED_LINE {
    let (commit, made) = growing_commit(at, parent);
    objects.extend(made);
    commits.push(commit);
    parent = Some(commit);
  }
  let mut named: Vec<(ObjectId, Vec<u8>)> =
    vec![(*commits.last().unwrap(), b"refs/heads/main".to_vec())];
  for (at, commit) in commits.iter().enumerate() {
    let name = format!("v{at}");
    let (tag, bytes) = tag_object(&name, (*commit, "commit"));
    objects.push((Kind::Tag, bytes));
    named.push((tag, format!("refs/tags/{name}").into_bytes()));
  }
  named.sort_by(|one, other| one.1.cmp(&other.1));
  (objects, named)
}

/// A-859 (main's ruling of 2026-11-22 03:38; found by use: a git/git clone from slates moved 4-5 GiB where stock git's pack
/// is about 300 MB, every object sent whole and uncompressed: 160 of 160 whole at unit scale). Do: push a line of
/// [`TAGGED_LINE`] commits of a growing file and a tag of each, its pack as stock git sends one (each blob after the first
/// a delta against the one before); clone every ref whole before any version is encoded (the stream's loose stage), then
/// encode its versions and clone again (from the kept fragments). Expect: each clone's pack at most the pushed pack's
/// bytes plus [`REUSED_ENTRY_SLACK`] an object (each pushed entry sent on as it lies), printing both; the stream and the
/// encoding each counting entries reused whole and every pushed delta reused, none refused; each clone whole, every
/// object once; and no pushed object encoded afresh by either (main 01a20182's ruling of 2026-11-22 05:38: a stored entry
/// reused whenever one exists). Red before: every object whole and uncompressed, the clone near the objects' raw size;
/// then (main's order of 04:53) the stream reusing 20 of the 39 deltas, a delta whose base's position (by type, then id)
/// came after its own sent fresh, where git's `write_one` writes a delta's base first; then 117 of the pushed commits,
/// trees and tags searched and encoded afresh, their whole entries passed over where the encoder would try a delta.
#[test]
fn t_a859_a_clone_of_a_deltified_push_sends_its_entries_as_they_lie() {
  on_stored_shard_awaited(["reused"], |[repository]| async move {
    let (objects, named) = tagged_line();
    let pack = deltified_pack(&objects);
    let ids: Vec<String> = named.iter().map(|(id, _)| id.to_string()).collect();
    let commands: Vec<(&str, &str, &[u8])> = named
      .iter()
      .zip(&ids)
      .map(|((_, name), id)| ("", id.as_str(), name.as_slice()))
      .collect();
    let received = pushed_awaited(repository, &request(&commands, CAPABILITIES, &pack)).await;
    assert!(
      reasons(&received).iter().all(|reason| reason == b"ok"),
      "{:?}",
      received.outcomes
    );
    on_state(|state| {
      while crate::vcs_store::git_derive::turn(state, repository)
        != crate::vcs_store::git_derive::Turned::Idle
      {}
      let wants: Vec<ObjectId> = named.iter().map(|(id, _)| *id).collect();
      let fetch = crate::vcs_store::upload::tests::fetch(&wants, &[]);
      let bound = pack.len() + objects.len() * REUSED_ENTRY_SLACK;
      // Cloned before any version is encoded: every object from the stream's loose stage.
      let (streamed, counted_streamed) = crate::vcs_store::upload::tests::fetched_with_counters(
        state,
        (repository, &owner()),
        &fetch,
      );
      let streamed = crate::vcs_store::upload::tests::pack_of(&streamed);
      eprintln!(
        "A-859 before encoding: pushed pack {} bytes, clone pack {} bytes; {counted_streamed:?}",
        pack.len(),
        streamed.len()
      );
      assert!(
        streamed.len() <= bound,
        "the streamed clone's pack {} past {bound}",
        streamed.len()
      );
      let deltas = u64::try_from(TAGGED_LINE - 1).unwrap();
      assert_the_stream_sent_every_pushed_entry_as_it_lies(
        &counted_streamed,
        deltas,
        objects.len(),
      );
      assert_whole_clone(&streamed, objects.len());
      while crate::vcs_store::git_encode::turn(state, repository)
        != crate::vcs_store::git_encode::Turned::Idle
      {}
      let (answer, counted) = crate::vcs_store::upload::tests::fetched_with_counters(
        state,
        (repository, &owner()),
        &fetch,
      );
      let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
      let reused = (
        count(crate::vcs_store::git_encode::REUSED_WHOLE),
        count(crate::vcs_store::git_encode::REUSED_DELTAS),
        count(crate::vcs_store::git_encode::REUSE_REFUSED),
      );
      let raw: usize = objects.iter().map(|(_, bytes)| bytes.len()).sum();
      let clone = crate::vcs_store::upload::tests::pack_of(&answer);
      eprintln!(
        "A-859: pushed pack {} bytes, clone pack {} bytes, objects' raw {raw}; reused (whole, deltas, refused) {reused:?}; {counted:?}",
        pack.len(),
        clone.len()
      );
      assert!(
        clone.len() <= bound,
        "the clone's pack {} past {bound}",
        clone.len()
      );
      assert!(
        reused.0 > 0 && reused.1 == deltas && reused.2 == 0,
        "{reused:?}"
      );
      assert_eq!(
        reused.0 + reused.1,
        u64::try_from(objects.len()).unwrap(),
        "every pushed object kept as its entry lies, none encoded: {reused:?}"
      );
      assert_whole_clone(&clone, objects.len());
    });
  });
}

/// The streamed clone's counters in [`t_a859_a_clone_of_a_deltified_push_sends_its_entries_as_they_lie`], `counted`:
/// every one of the push's `deltas` reused and none refused, and every one of its `objects` sent as its entry lies.
fn assert_the_stream_sent_every_pushed_entry_as_it_lies(
  counted: &slates_git::store::UploadCounters,
  deltas: u64,
  objects: usize,
) {
  assert!(
    counted.reused_whole > 0 && counted.reused_deltas == deltas && counted.reuse_refused == 0,
    "every one of the {deltas} pushed deltas reused: {counted:?}"
  );
  // main 01a20182's ruling of 2026-11-22 05:38: a stored entry is reused whenever one exists, so no pushed object is
  // searched or encoded afresh.
  assert_eq!(
    (
      counted.loose_whole + counted.loose_deltas,
      counted.reused_whole + counted.reused_deltas,
    ),
    (0, u64::try_from(objects).unwrap()),
    "every pushed object sent as its entry lies, none encoded: {counted:?}"
  );
  // A-864: each sent on by its kept CRC32, none rebuilt to be checked; the pack read front to back (piece 1), no
  // pushed entry read before the one read before it.
  assert_eq!(
    (
      counted.reuse_rebuilt,
      counted.reuse_crc_missed,
      counted.backward_reads
    ),
    (0, 0, 0),
    "{counted:?}"
  );
}

/// Shape: the files of [`t_a859_an_encoding_places_a_pushed_deltas_base_before_it`]'s one commit, each a line longer
/// than the one before, so each after the first is pushed as a delta against a smaller one.
const GROWING_FILES: usize = 8;

/// A-859 (main 01a20182's order of 2026-11-22 04:53: write deltas in the stored pack's own order, as git's pack reuse
/// does). Do: push one commit of [`GROWING_FILES`] files, each a line longer than the one before, its pack as stock git
/// sends one (each blob after the first a delta against the one before, a smaller one); encode its version, then clone
/// it from the kept fragments. Expect: every pushed delta reused by the encoding, none refused, though the encoding
/// orders the larger first, so each delta's base is placed before it (git's `write_one`); the clone whole. Red before:
/// no delta reused, each one's base still in the encoding's order behind it.
#[test]
fn t_a859_an_encoding_places_a_pushed_deltas_base_before_it() {
  use slates_git::object_name::{Kind, name_of};
  on_stored_shard_awaited(["based"], |[repository]| async move {
    let blobs: Vec<Vec<u8>> = (0..GROWING_FILES)
      .map(|file| {
        (0..=file + 20)
          .flat_map(|line| {
            format!("line {line:04} of a file that grows a line a file, long enough to delta\n")
              .into_bytes()
          })
          .collect()
      })
      .collect();
    let mut tree = Vec::new();
    for (file, blob) in blobs.iter().enumerate() {
      tree.extend_from_slice(format!("100644 file{file:02}\0").as_bytes());
      tree.extend_from_slice(
        name_of(ObjectFormat::Sha1, Kind::Blob, blob)
          .unwrap()
          .as_bytes(),
      );
    }
    let tree_id = name_of(ObjectFormat::Sha1, Kind::Tree, &tree).unwrap();
    let commit = format!(
      "tree {tree_id}\nauthor A <a@example.com> 1700000000 +0000\n\
       committer A <a@example.com> 1700000000 +0000\n\ngrowing files\n"
    )
    .into_bytes();
    let commit_id = name_of(ObjectFormat::Sha1, Kind::Commit, &commit).unwrap();
    let mut objects = vec![(Kind::Commit, commit), (Kind::Tree, tree)];
    objects.extend(blobs.into_iter().map(|blob| (Kind::Blob, blob)));
    let pack = deltified_pack(&objects);
    let id = commit_id.to_string();
    let commands: Vec<(&str, &str, &[u8])> = vec![("", id.as_str(), b"refs/heads/main")];
    let received = pushed_awaited(repository, &request(&commands, CAPABILITIES, &pack)).await;
    assert!(
      reasons(&received).iter().all(|reason| reason == b"ok"),
      "{:?}",
      received.outcomes
    );
    on_state(|state| {
      while crate::vcs_store::git_derive::turn(state, repository)
        != crate::vcs_store::git_derive::Turned::Idle
      {}
      while crate::vcs_store::git_encode::turn(state, repository)
        != crate::vcs_store::git_encode::Turned::Idle
      {}
      let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
      let reused = (
        count(crate::vcs_store::git_encode::REUSED_DELTAS),
        count(crate::vcs_store::git_encode::REUSE_REFUSED),
      );
      assert_eq!(
        reused,
        (u64::try_from(GROWING_FILES - 1).unwrap(), 0),
        "every pushed delta reused, none refused"
      );
      let fetch = crate::vcs_store::upload::tests::fetch(&[commit_id], &[]);
      let (answer, _) = crate::vcs_store::upload::tests::fetched_with_counters(
        state,
        (repository, &owner()),
        &fetch,
      );
      assert_whole_clone(
        &crate::vcs_store::upload::tests::pack_of(&answer),
        objects.len(),
      );
    });
  });
}

/// `pack` is a whole pack of `objects` objects, each once, every delta resolved to its object (read as `index-pack`
/// reads one).
fn assert_whole_clone(pack: &[u8], objects: usize) {
  let unpacked = slates_git::unpack::read_whole(
    pack,
    ObjectFormat::Sha1,
    &slates_git::unpack::NoIndex,
    &mut slates_git::Admission::new(u64::MAX),
  )
  .expect("a whole pack");
  let fetched: std::collections::BTreeSet<ObjectId> =
    unpacked.objects.iter().map(|object| object.id).collect();
  assert_eq!((unpacked.objects.len(), fetched.len()), (objects, objects));
}

/// [`short_homing_drive`] whose names' homing is carried as an edge carries it and only the pack's is handed back fallen
/// short (A-727 (d1a)): the push refused after a homing kept its names in the region.
async fn half_homed_drive(repository: RepositoryId, request: &[u8]) -> Result<Vec<u8>, String> {
  use crate::state::with_state;
  let mut push = with_state(|state| {
    ReceivePack::start(
      state,
      (&owner(), repository),
      false,
      &mut Vec::new(),
      Unpresented,
    )
  })
  .ok_or("no state")?
  .map_err(|failed| format!("{failed:?}"))?;
  with_state(|state| push.input(state, request))
    .ok_or("no state")?
    .map_err(|failed| format!("{failed:?}"))?;
  with_state(|state| push.end(state))
    .ok_or("no state")?
    .map_err(|failed| format!("{failed:?}"))?;
  let mut answer = Vec::new();
  let mut homings = 0usize;
  loop {
    let step = with_state(|state| push.answer_step(state, &mut answer))
      .ok_or("no state")?
      .map_err(|failed| format!("{failed:?}"))?;
    match step {
      Answering::Answered(_) => return Ok(answer),
      Answering::Turned => {
        slates_rt::futures::yield_now().await;
        let Some(asked) = push.take_homing() else {
          continue;
        };
        homings += 1;
        let carried = carry_half_homed(asked, homings).await?;
        with_state(|state| push.homed(state, carried)).ok_or("no state")?;
      }
      #[cfg(unix)]
      step @ Answering::Hook(_) => return Err(format!("no hook runs here: {step:?}")),
    }
  }
}

/// Runs `asked` while failing the pack half of `HomePair` (or the second `Carry::Home`): used by
/// [`half_homed_drive`].
async fn carry_half_homed(
  asked: crate::git_push::Carry,
  homings: usize,
) -> Result<crate::git_push::Carried, String> {
  use crate::state::with_state;
  match asked {
    crate::git_push::Carry::Home(source, _) if homings > 1 => Ok(crate::git_push::Carried::Homed(
      crate::vcs_store::homes::Homed {
        outcome: Err(crate::vcs_store::homes::HomeRefused::Unanswered),
        bytes: source.into_given_back(),
      },
    )),
    crate::git_push::Carry::HomePair { names, pack, owner } => {
      let (origin, shards) =
        with_state(|state| (state.shard, state.shards.clone())).ok_or("no state")?;
      let budget = crate::fleet::homing_budget();
      let homed_names =
        crate::vcs_store::homes::home_in_region(origin, &shards, (names, owner), budget).await;
      Ok(crate::git_push::Carried::HomedPair {
        names: homed_names,
        pack: crate::vcs_store::homes::Homed {
          outcome: Err(crate::vcs_store::homes::HomeRefused::Unanswered),
          bytes: pack.into_given_back(),
        },
        tickets: crate::git_push::PairTickets::default(),
      })
    }
    asked => {
      let (origin, shards) =
        with_state(|state| (state.shard, state.shards.clone())).ok_or("no state")?;
      Ok(crate::git_push::carry(origin, &shards, asked).await)
    }
  }
}

/// Shape: the turns a test waits for the shard's settle task (A-727 (d1a)) to settle what a push's end owed: a turn a
/// settle, a handful owed, room to spare.
const SETTLE_TURNS: usize = 1_000;

/// Waits a turn at a time, at most [`SETTLE_TURNS`], until the shard's settle task has settled `settles` (counted either
/// way): whether it had.
async fn settled(settles: u64) -> bool {
  for _ in 0..SETTLE_TURNS {
    let done = crate::state::with_state(|state| {
      let counted = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
      counted(crate::vcs_store::homes::SETTLED)
        + counted(crate::vcs_store::homes::SETTLE_UNANSWERED)
    })
    .unwrap_or(0);
    if done >= settles {
      return true;
    }
    slates_rt::futures::yield_now().await;
  }
  false
}

/// A-727 (d1a) (main 01a20182's rulings of 2026-11-23: a region hold names its owner, and a refused attempt releases its
/// own). Do: on a store-backed shard, push stock git's `create`, its names homed in the region and its pack's homing
/// handed back fallen short. Expect: the push refused `Unlanded(HomedShort)`, its attempt's release settled, and nothing held for the
/// region. Failing first: the names' region hold stayed, no record naming them, for the life of the home.
#[test]
fn t_a727_d1a_a_push_refused_after_its_names_were_homed_leaves_no_hold_in_the_region() {
  let (_store, daemon) = crate::test_store::audit_daemon_of_stored(1);
  let (sent, got) = std::sync::mpsc::channel();
  let repository = git_repository_on(&daemon, "half-homed");
  crate::daemon::observe_first(&daemon, move |_| {
    let request = chain()
      .into_iter()
      .next()
      .map(|(scenario, _)| scenario.request.to_vec())
      .expect("create");
    let task = slates_rt::futures::spawn(async move {
      let outcome = half_homed_drive(repository, &request).await;
      // One settle, its release of the names (homed) and the pack (its homing fallen) together.
      let settled = settled(1).await;
      let held = crate::vcs_store::homes::region_held_here();
      let unanswered = crate::state::with_state(|state| {
        state
          .refusals
          .get(crate::vcs_store::homes::SETTLE_UNANSWERED)
          .copied()
          .unwrap_or(0)
      });
      let _ = sent.send((outcome, settled, held, unanswered));
    })
    .expect("the push's task");
    slates_rt::futures::detach(task).expect("detached");
  });
  let (outcome, settled, held, unanswered) = got.recv().expect("the push ended");
  assert_eq!(outcome, Err("Unlanded(HomedShort)".to_owned()));
  assert!(settled, "the attempt's release settled");
  assert_eq!(unanswered, Some(0), "every home answered it");
  assert!(held.is_empty(), "nothing held for the region: {held:?}");
}

/// A-727 (d1a), two repositories on one identity (main's ruling: a refused attempt's release leaves another repository's
/// hold of the same object untouched). Do: on a store-backed shard, push stock git's `create` to repository `a` whole,
/// its holds settled to its records; then the same push to repository `b`, its names homed (the same object as `a`'s)
/// and its pack's homing fallen short. Expect: `a`'s push answered, `b`'s refused `Unlanded(HomedShort)`; afterwards every object
/// held for the region held for `a`'s records alone, as many as after `a`'s push: `b`'s release took nothing of `a`'s.
#[test]
fn t_a727_d1a_a_refused_push_leaves_another_repositorys_hold_of_the_same_object() {
  let (_store, daemon) = crate::test_store::audit_daemon_of_stored(1);
  let (sent, got) = std::sync::mpsc::channel();
  let first = git_repository_on(&daemon, "a");
  let second = git_repository_on(&daemon, "b");
  crate::daemon::observe_first(&daemon, move |_| {
    let request = chain()
      .into_iter()
      .next()
      .map(|(scenario, _)| scenario.request.to_vec())
      .expect("create");
    let task = slates_rt::futures::spawn(async move {
      let answered = homed_drive(first, &request).await.is_ok();
      // One settle moving the names and the pack; then b's one releasing its two.
      let moved = settled(1).await;
      let after_first = crate::vcs_store::homes::region_held_here();
      let refused = half_homed_drive(second, &request).await;
      let released = settled(2).await;
      let held = crate::vcs_store::homes::region_held_here();
      let owners: Vec<Vec<slates_cluster::homes::HomeOwner>> = held
        .iter()
        .map(crate::vcs_store::homes::region_owners)
        .collect();
      let _ = sent.send((
        (answered, moved, after_first.len()),
        (refused, released, held.len(), owners),
        first,
      ));
    })
    .expect("the pushes' task");
    slates_rt::futures::detach(task).expect("detached");
  });
  let ((answered, moved, before), (refused, released, after, owners), first) =
    got.recv().expect("the pushes ended");
  assert!(
    answered && moved,
    "a's push answered, its holds moved to its records"
  );
  assert!(before > 0, "a's push held something for the region");
  assert_eq!(refused, Err("Unlanded(HomedShort)".to_owned()));
  assert!(released, "b's release settled");
  assert_eq!(after, before, "nothing of a's let go");
  let records = slates_cluster::homes::HomeOwner::Record {
    repository: first.bytes,
  };
  assert!(
    owners.iter().all(|owners| owners == &vec![records]),
    "every hold a's records' alone: {owners:?}"
  );
}

/// Builds a commit adding `file_index` to `prior_entries` (sorted tree entries `(name, blob_id)`),
/// keeping the commit message fixed-width so consecutive commits occupy identical byte lengths.
/// Returns `(commit_id, commit_bytes, tree_id, tree_bytes, blob_id, blob_bytes)`.
fn storm_commit(
  step: usize,
  parent: Option<ObjectId>,
  entries: &mut Vec<(String, ObjectId)>,
) -> (ObjectId, Vec<u8>, ObjectId, Vec<u8>, ObjectId, Vec<u8>) {
  use slates_git::object_name::{Kind, name_of};
  let blob = format!("storm-payload-{step:02}\n").into_bytes();
  let blob_id = name_of(ObjectFormat::Sha1, Kind::Blob, &blob).unwrap();
  entries.push((format!("f{step:02}.txt"), blob_id));
  entries.sort_by(|left, right| left.0.cmp(&right.0));
  let mut tree = Vec::new();
  for (name, id) in entries.iter() {
    tree.extend_from_slice(format!("100644 {name}\0").as_bytes());
    tree.extend_from_slice(id.as_bytes());
  }
  let tree_id = name_of(ObjectFormat::Sha1, Kind::Tree, &tree).unwrap();
  let parent_line = parent
    .map(|id| format!("parent {id}\n"))
    .unwrap_or_default();
  let commit = format!(
    "tree {tree_id}\n{parent_line}author Storm <storm@example.com> 1700000000 +0000\n\
     committer Storm <storm@example.com> 1700000000 +0000\n\nstorm step {step:02}\n"
  )
  .into_bytes();
  let commit_id = name_of(ObjectFormat::Sha1, Kind::Commit, &commit).unwrap();
  (commit_id, commit, tree_id, tree, blob_id, blob)
}

/// Builds a thin pack containing `commit` whole, `tree` as a `REF_DELTA` against `(base_tree_id,
/// base_tree_bytes)`, and `blob` whole (matching the 3-object thin pack stock `git push` sends on
/// every concurrent storm round). Returns `(pack_bytes, tree_entry_offset)`.
fn thin_storm_pack(
  commit: &[u8],
  (base_tree_id, base_tree): (ObjectId, &[u8]),
  tree: &[u8],
  blob: &[u8],
) -> (Vec<u8>, u64) {
  use slates_git::entry::{self, Header, Representation};
  use slates_git::object_name::Kind;
  let delta = slates_git::store::delta_of(base_tree, tree).expect("tree delta");
  let mut pack = Vec::new();
  let mut writer = slates_git::pack::Writer::new(ObjectFormat::Sha1, 3, &mut pack);
  let mut at = entry::PACK_HEADER_LEN;

  let commit_header = Header {
    representation: Representation::Whole(Kind::Commit),
    size: u64::try_from(commit.len()).unwrap(),
  };
  let commit_zlib = stored_zlib(commit);
  entry::write(commit_header, at, &mut writer).unwrap();
  slates_git::out::Out::put(&mut writer, &commit_zlib);
  at += entry::written_len(commit_header, at).unwrap() + u64::try_from(commit_zlib.len()).unwrap();

  let tree_offset = at;
  let tree_header = Header {
    representation: Representation::RefDelta { base: base_tree_id },
    size: u64::try_from(delta.len()).unwrap(),
  };
  let tree_zlib = stored_zlib(&delta);
  entry::write(tree_header, at, &mut writer).unwrap();
  slates_git::out::Out::put(&mut writer, &tree_zlib);
  at += entry::written_len(tree_header, at).unwrap() + u64::try_from(tree_zlib.len()).unwrap();

  let blob_header = Header {
    representation: Representation::Whole(Kind::Blob),
    size: u64::try_from(blob.len()).unwrap(),
  };
  let blob_zlib = stored_zlib(blob);
  entry::write(blob_header, at, &mut writer).unwrap();
  slates_git::out::Out::put(&mut writer, &blob_zlib);
  writer.finish().unwrap();
  (pack, tree_offset)
}

/// Drives a push over `daemon`'s first shard using the pipelined HTTP receive path
/// (`input_pipelined` + `end_pipelined` + `resolve_step_pipelined` + `answer_step` +
/// `bring_back_waited`), returning `(answer_bytes, received)`.
fn pushed_pipelined_in_steps(
  daemon: &crate::Daemon,
  repository: RepositoryId,
  request: &[u8],
) -> Result<(Vec<u8>, Received), String> {
  let (sent, got) = std::sync::mpsc::channel();
  let request = request.to_vec();
  crate::daemon::observe_first(daemon, move |_| {
    let task = slates_rt::futures::spawn(async move {
      let _ = sent.send(pipelined_drive(repository, &request).await);
    })
    .expect("the push's task");
    slates_rt::futures::detach(task).expect("detached");
  });
  got
    .recv_timeout(std::time::Duration::from_secs(60))
    .unwrap_or_else(|_| Err("pipelined push timed out".to_owned()))
}

/// Async body of [`pushed_pipelined_in_steps`].
async fn pipelined_drive(
  repository: RepositoryId,
  request: &[u8],
) -> Result<(Vec<u8>, Received), String> {
  use crate::state::with_state;
  let mut lender = crate::vcs_http::git::ThisShard;
  let mut push = with_state(|state| {
    ReceivePack::start(
      state,
      (&owner(), repository),
      false,
      &mut Vec::new(),
      Unpresented,
    )
  })
  .ok_or("no state to start")?
  .map_err(|failed| format!("not started: {failed:?}"))?;
  for piece in request.chunks(4096) {
    push
      .input_pipelined(&mut lender, piece)
      .await
      .ok_or("no state for input_pipelined")?
      .map_err(|failed| format!("input_pipelined failed: {failed:?}"))?;
  }
  push
    .end_pipelined(&mut lender)
    .await
    .ok_or("no state for end_pipelined")?
    .map_err(|failed| format!("end_pipelined failed: {failed:?}"))?;
  while push.is_resolving() {
    push
      .resolve_step_pipelined(&mut lender)
      .await
      .ok_or("no state for resolve_step_pipelined")?
      .map_err(|failed| format!("resolve_step_pipelined failed: {failed:?}"))?;
  }
  let mut answer = Vec::new();
  loop {
    let step = with_state(|state| push.answer_step(state, &mut answer))
      .ok_or("no state for answer_step")?
      .map_err(|failed| format!("answer_step failed: {failed:?}"))?;
    match step {
      Answering::Answered(received) => return Ok((answer, *received)),
      Answering::Turned => {
        push.bring_back_waited().await;
        carry_awaited(&mut push).await?;
        slates_rt::futures::yield_now().await;
      }
      #[cfg(unix)]
      Answering::Hook(_) => return Err("no hook configured".to_owned()),
    }
  }
}

/// Drives a push over `daemon`'s first shard using the non-pipelined receive path
/// (`input` + `end` + `answer_step` + `bring_back_waited`), returning `(answer_bytes, received)`.
fn pushed_sync_path_in_steps(
  daemon: &crate::Daemon,
  repository: RepositoryId,
  request: &[u8],
) -> Result<(Vec<u8>, Received), String> {
  let (sent, got) = std::sync::mpsc::channel();
  let request = request.to_vec();
  crate::daemon::observe_first(daemon, move |_| {
    let task = slates_rt::futures::spawn(async move {
      let _ = sent.send(sync_path_drive(repository, &request).await);
    })
    .expect("the push's task");
    slates_rt::futures::detach(task).expect("detached");
  });
  got
    .recv_timeout(std::time::Duration::from_secs(60))
    .unwrap_or_else(|_| Err("non-pipelined push timed out".to_owned()))
}

/// Async body of [`pushed_sync_path_in_steps`].
async fn sync_path_drive(
  repository: RepositoryId,
  request: &[u8],
) -> Result<(Vec<u8>, Received), String> {
  use crate::state::with_state;
  let mut push = with_state(|state| {
    ReceivePack::start(
      state,
      (&owner(), repository),
      false,
      &mut Vec::new(),
      Unpresented,
    )
  })
  .ok_or("no state to start")?
  .map_err(|failed| format!("not started: {failed:?}"))?;
  for piece in request.chunks(4096) {
    with_state(|state| push.input(state, piece))
      .ok_or("no state for input")?
      .map_err(|failed| format!("input failed: {failed:?}"))?;
    slates_rt::futures::yield_now().await;
  }
  with_state(|state| push.end(state))
    .ok_or("no state for end")?
    .map_err(|failed| format!("end failed: {failed:?}"))?;
  let mut answer = Vec::new();
  loop {
    let step = with_state(|state| push.answer_step(state, &mut answer))
      .ok_or("no state for answer_step")?
      .map_err(|failed| format!("answer_step failed: {failed:?}"))?;
    match step {
      Answering::Answered(received) => return Ok((answer, *received)),
      Answering::Turned => {
        push.bring_back_waited().await;
        carry_awaited(&mut push).await?;
        slates_rt::futures::yield_now().await;
      }
      #[cfg(unix)]
      Answering::Hook(_) => return Err("no hook configured".to_owned()),
    }
  }
}

/// Counts how many landed pack windows in `packs` are currently let go (`away`) in the shard's
/// `ContentStore`.
fn count_away_pack_windows(daemon: &crate::Daemon, packs: Vec<Vec<u8>>) -> usize {
  crate::daemon::observe_first(daemon, move |state| {
    let Some(content) = state.vcs_stores.content() else {
      return 0;
    };
    let window = content.window();
    packs
      .iter()
      .flat_map(|pack| pack.chunks(window))
      .map(slates_vcs::ContentId::of)
      .filter(|id| content.is_away(id))
      .count()
  })
}

/// Seeded 3-pack colliding-offset storm chain (`step 00` base pack plus `step 01` and `step 02`
/// thin packs placing their `REF_DELTA` trees at the identical byte offset `tree_offset`).
struct SeededStormChain {
  entries: Vec<(String, ObjectId)>,
  tip: ObjectId,
  tree_id: ObjectId,
  tree_bytes: Vec<u8>,
  tree_offset: u64,
  packs: Vec<Vec<u8>>,
}

/// Pushes `step 00` (base pack) and `step 01`/`step 02` (thin packs) onto `refs/heads/storm`,
/// asserting all three pushes succeed and `pack1`/`pack2` place their `REF_DELTA` trees at the
/// exact same byte offset.
fn seed_colliding_storm_chain(
  daemon: &crate::Daemon,
  repository: RepositoryId,
) -> SeededStormChain {
  use slates_git::object_name::Kind;
  let mut entries = Vec::new();
  let (c0, c0_bytes, t0, t0_bytes, _, b0_bytes) = storm_commit(0, None, &mut entries);
  let pack0 = pack_of_objects(&[
    (Kind::Commit, c0_bytes),
    (Kind::Tree, t0_bytes.clone()),
    (Kind::Blob, b0_bytes),
  ]);
  let req0 = request(
    &[("", &c0.to_string(), b"refs/heads/storm")],
    CAPABILITIES,
    &pack0,
  );
  let (_, rec0) = pushed_pipelined_in_steps(daemon, repository, &req0).expect("push 0");
  assert_eq!(
    reasons(&rec0),
    [b"ok"],
    "push 0 failed: {:?}",
    rec0.unpacked
  );

  let (c1, c1_bytes, t1, t1_bytes, _, b1_bytes) = storm_commit(1, Some(c0), &mut entries);
  let (pack1, offset1) = thin_storm_pack(&c1_bytes, (t0, &t0_bytes), &t1_bytes, &b1_bytes);
  let req1 = request(
    &[(&c0.to_string(), &c1.to_string(), b"refs/heads/storm")],
    CAPABILITIES,
    &pack1,
  );
  let (_, rec1) = pushed_pipelined_in_steps(daemon, repository, &req1).expect("push 1");
  assert_eq!(
    reasons(&rec1),
    [b"ok"],
    "push 1 failed: {:?}",
    rec1.unpacked
  );

  let (c2, c2_bytes, t2, t2_bytes, _, b2_bytes) = storm_commit(2, Some(c1), &mut entries);
  let (pack2, offset2) = thin_storm_pack(&c2_bytes, (t1, &t1_bytes), &t2_bytes, &b2_bytes);
  assert_eq!(
    offset1, offset2,
    "precondition: pack1 and pack2 must place their REF_DELTA trees at the exact same byte offset"
  );
  let req2 = request(
    &[(&c1.to_string(), &c2.to_string(), b"refs/heads/storm")],
    CAPABILITIES,
    &pack2,
  );
  let (_, rec2) = pushed_pipelined_in_steps(daemon, repository, &req2).expect("push 2");
  assert_eq!(
    reasons(&rec2),
    [b"ok"],
    "push 2 failed: {:?}",
    rec2.unpacked
  );

  SeededStormChain {
    entries,
    tip: c2,
    tree_id: t2,
    tree_bytes: t2_bytes,
    tree_offset: offset2,
    packs: vec![pack0, pack1, pack2],
  }
}

/// Waits for `repository`'s background derivation and sliced let-go tasks spawned by push 2's drop
/// to finish, asserting that all landed packs in `packs` have their windows let go (`away`).
fn await_pack_windows_away(daemon: &crate::Daemon, repository: RepositoryId, packs: &[Vec<u8>]) {
  assert!(
    derivation_ended(daemon, repository),
    "push 2's derivation ended"
  );
  let needed = packs.len();
  let let_go_began = std::time::Instant::now();
  let mut away_before = count_away_pack_windows(daemon, packs.to_vec());
  while away_before < needed && let_go_began.elapsed() <= HISTORY_PATIENCE {
    std::thread::yield_now();
    away_before = count_away_pack_windows(daemon, packs.to_vec());
  }
  assert!(
    away_before >= needed,
    "expected all {needed} landed packs' windows to be let go (away), got {away_before}"
  );
}

/// Red-team regression (`rt-git-storm`, `storm_push_stuck.py`): multi-pack thin `REF_DELTA` chains
/// across distinct let-go landed packs whose entries sit at the exact same byte offset.
///
/// Do: push a base commit (`step 00`) creating `refs/heads/storm`, then push two consecutive thin
/// packs (`step 01`, `step 02`) whose `REF_DELTA` tree entries lie at the identical pack byte
/// offset `O` in two distinct landed packs, letting every pack's windows go to the node store when
/// each push drops; then push `step 03` (pipelined HTTP path) and a new branch `refs/heads/retry`
/// (non-pipelined path) as thin packs whose `REF_DELTA` chains walk `pack 2 @ O -> pack 1 @ O ->
/// pack 0`.
///
/// Expect: every landed pack window is away before `step 03`; both `step 03` and `refs/heads/retry`
/// succeed (`ok`), and `storm` holds all 4 files byte-for-byte. Failing before the fix:
/// `Intake::away()` / `IndexedObjects::away()` returned `waited.offset` without `waited.pack`, so
/// walking `pack 2 @ O -> pack 1 @ O` collided on `resolving.stopped == Some((Outside, row, O))`
/// and falsely returned `DeltaBaseMissing` (`unpacker error`) permanently on every subsequent push.
#[test]
fn t_rt_git_storm_thin_pack_delta_chain_across_let_go_packs_at_same_offset_resolves() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let repository = git_repository_on(&daemon, "storm");
  let mut chain = seed_colliding_storm_chain(&daemon, repository);
  // Non-vacuity: all three landed packs' windows must actually be away before pushing step 3.
  await_pack_windows_away(&daemon, repository, &chain.packs);

  // Push 3 via pipelined HTTP path: resolves pack 2 @ offset -> pack 1 @ offset -> pack 0.
  let (c3, c3_bytes, t3, t3_bytes, _, b3_bytes) =
    storm_commit(3, Some(chain.tip), &mut chain.entries);
  let (pack3, offset3) = thin_storm_pack(
    &c3_bytes,
    (chain.tree_id, &chain.tree_bytes),
    &t3_bytes,
    &b3_bytes,
  );
  assert_eq!(
    offset3, chain.tree_offset,
    "pack3 shares the same tree delta offset"
  );
  let req3 = request(
    &[(&chain.tip.to_string(), &c3.to_string(), b"refs/heads/storm")],
    CAPABILITIES,
    &pack3,
  );
  let (_, rec3) = pushed_pipelined_in_steps(&daemon, repository, &req3).expect("push 3");
  assert_eq!(
    reasons(&rec3),
    [b"ok"],
    "pipelined push 3 across colliding let-go pack offsets refused: {:?}",
    rec3.unpacked
  );

  // Push 4 to a brand-new branch via non-pipelined path (`resolve_turn_into`), walking the same
  // multi-pack colliding-offset chain after push 3 dropped and let all packs go again.
  let mut branch_entries = chain.entries;
  let (c4, c4_bytes, _, t4_bytes, _, b4_bytes) = storm_commit(4, Some(c3), &mut branch_entries);
  let (pack4, _) = thin_storm_pack(&c4_bytes, (t3, &t3_bytes), &t4_bytes, &b4_bytes);
  let req4 = request(
    &[("", &c4.to_string(), b"refs/heads/retry")],
    CAPABILITIES,
    &pack4,
  );
  let (_, rec4) = pushed_sync_path_in_steps(&daemon, repository, &req4).expect("push 4");
  assert_eq!(
    reasons(&rec4),
    [b"ok"],
    "non-pipelined new-branch push across colliding let-go pack offsets refused: {:?}",
    rec4.unpacked
  );

  let storm_files =
    crate::daemon::observe_first(&daemon, move |state| files(state, repository, "storm"));
  daemon.stop();
  let expected: Vec<(String, Vec<u8>)> = (0..4)
    .map(|step| {
      (
        format!("f{step:02}.txt"),
        format!("storm-payload-{step:02}\n").into_bytes(),
      )
    })
    .collect();
  assert_eq!(storm_files, expected);
}

/// Red-team diagnostic check (`rt-git-storm` Requirement 2): when pack intake genuinely refuses a
/// push (here, a `REF_DELTA` referencing a nonexistent base OID), emit a concise typed
/// `error: <reason>\n` line on side-band 2 when `side-band-64k` is active, while keeping the
/// band-1 protocol status lines (`unpack unpack-objects abnormal exit` / `ng <ref> unpacker error`)
/// and non-side-band wire framing exact.
#[test]
fn t_rt_git_storm_typed_unpack_refusal_is_emitted_on_sideband_two_preserving_status_lines() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let repository = git_repository_on(&daemon, "unpack-diag");
  let missing_base = named("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef");
  let mut entries = Vec::new();
  let (c0, _, _, t0_bytes, _, _) = storm_commit(0, None, &mut entries);
  let (c1, c1_bytes, _, t1_bytes, _, b1_bytes) = storm_commit(1, Some(c0), &mut entries);
  let (bad_pack, tree_offset) =
    thin_storm_pack(&c1_bytes, (missing_base, &t0_bytes), &t1_bytes, &b1_bytes);

  // 1. With side-band-64k: band 2 carries the typed reason; band 1 keeps exact git status lines.
  let req_sb = request(
    &[("", &c1.to_string(), b"refs/heads/main")],
    CAPABILITIES,
    &bad_pack,
  );
  let (answer_sb, received_sb) =
    pushed_pipelined_in_steps(&daemon, repository, &req_sb).expect("sideband push answered");
  assert_eq!(reasons(&received_sb), [b"unpacker error"]);
  let sb2 = band_two(&answer_sb);
  let expected_diag = format!("error: delta at offset {tree_offset} missing base {missing_base}\n");
  assert_eq!(
    sb2, expected_diag,
    "band 2 should carry concise typed unpack refusal, got: {sb2:?}"
  );
  let sb1: Vec<u8> = bands(&answer_sb)
    .into_iter()
    .filter(|(band, _)| *band == 1)
    .flat_map(|(_, payload)| payload)
    .collect();
  let mut expected_status = Vec::new();
  pktline::write(
    Packet::Data(b"unpack unpack-objects abnormal exit\n"),
    &mut expected_status,
  )
  .unwrap();
  pktline::write(
    Packet::Data(b"ng refs/heads/main unpacker error\n"),
    &mut expected_status,
  )
  .unwrap();
  pktline::write(Packet::Flush, &mut expected_status).unwrap();
  assert_eq!(
    sb1, expected_status,
    "band 1 status lines must remain byte-exact"
  );

  // 2. Without side-band-64k: plain status lines only, byte-exact.
  let req_plain = request(
    &[("", &c1.to_string(), b"refs/heads/main")],
    b"report-status",
    &bad_pack,
  );
  let (answer_plain, received_plain) =
    pushed_pipelined_in_steps(&daemon, repository, &req_plain).expect("plain push answered");
  assert_eq!(reasons(&received_plain), [b"unpacker error"]);
  assert_eq!(
    answer_plain, expected_status,
    "non-side-band answer must stay byte-exact without band-2 packets"
  );

  let committed = crate::daemon::observe_first(&daemon, move |state| records(state, repository));
  daemon.stop();
  assert_eq!(committed, 0, "refused pack must commit nothing");
}

// ---------------------------------------------------------------------------------------------------------------------
// Red-team regression (`rt-git-df`): cross-push ref D/F namespace conflict enforcement.

/// Asserts `received` refused its single command with `expected_reason` and stock Git 2.56.1's
/// generic band-2 conflict line (`cannot lock ref '<target>': refname conflict`) while never
/// disclosing `hidden` anywhere in the refusal reason or band-2 sideband output.
fn assert_hidden_df_refused(
  received: &Received,
  expected_reason: &[u8],
  target: &[u8],
  hidden: &[u8],
) {
  assert_eq!(reasons(received), [expected_reason]);
  let expected_line = [
    b"error: cannot lock ref '",
    target,
    b"': refname conflict\n",
  ]
  .concat();
  assert_first_line_names(received, &expected_line);
  let mut sideband = Vec::new();
  slates_git::receive::write_report(received, &mut sideband).unwrap();
  assert!(
    !sideband
      .windows(hidden.len())
      .any(|window| window == hidden),
    "hidden ref {:?} leaked in push report: {:?}",
    String::from_utf8_lossy(hidden),
    String::from_utf8_lossy(&sideband),
  );
  assert!(
    !sideband
      .windows(b"exists; cannot create".len())
      .any(|window| window == b"exists; cannot create"),
    "hidden ref conflict used visible wording: {:?}",
    String::from_utf8_lossy(&sideband),
  );
}

/// Asserts `received` refused its single non-atomic command with `REFNAME_CONFLICT` and stock Git
/// 2.56.1's `cannot lock ref '<n>': '<existing>' exists; cannot create '<n>'` band-2 line.
fn assert_df_refused(received: &Received, existing: &[u8]) {
  assert_eq!(reasons(received), [REFNAME_CONFLICT]);
  assert_first_line_names(received, b"cannot lock ref '");
  assert_first_line_names(received, existing);
  assert_first_line_names(received, b"exists; cannot create");
}

/// Asserts `received` refused an atomic two-command push with `[ATOMIC_TRANSACTION_FAILED,
/// ATOMIC_TRANSACTION_FAILED]` and stock Git 2.56.1's band-2 line naming `existing` emitted once
/// on command 0.
fn assert_atomic_df_refused(received: &Received, existing: &[u8]) {
  assert_eq!(
    reasons(received),
    [ATOMIC_TRANSACTION_FAILED, ATOMIC_TRANSACTION_FAILED]
  );
  assert_first_line_names(received, b"cannot lock ref '");
  assert_first_line_names(received, existing);
  assert_first_line_names(received, b"exists; cannot create");
  assert!(
    matches!(
      &received.outcomes[1],
      Outcome::Ng(Declined { message: None, .. })
    ),
    "atomic D/F band-2 line must be emitted once: {:?}",
    received.outcomes
  );
}

/// Pushes `commands` with `capabilities` and `empty_pack()` on a stored shard and asserts every
/// command succeeded.
async fn push_empty_ok(
  repository: RepositoryId,
  commands: &[(&str, &str, &[u8])],
  capabilities: &[u8],
) {
  let received = pushed_awaited(repository, &request(commands, capabilities, empty_pack())).await;
  assert!(
    reasons(&received).iter().all(|reason| reason == b"ok"),
    "expected ok, got {:?}",
    received.outcomes
  );
}

/// Seeds `repository` with the `create` and `update` fixtures so `SECOND` is resident and ready
/// for empty-pack ref creation pushes.
async fn seed_df_repo(repository: RepositoryId) {
  pushed_from_the_fixtures_awaited(repository, &["create", "update"]).await;
}

/// Red-team regression (`rt-git-df`, §4.17.2): Push 1 creates `refs/heads/topic`; Push 2
/// (`--atomic`) pushes `[refs/heads/companion, refs/heads/topic/docs]`. Expect: Push 2 is refused
/// atomically (`[ATOMIC_TRANSACTION_FAILED, ATOMIC_TRANSACTION_FAILED]`), neither `companion` nor
/// `topic/docs` lands, `refs/heads/topic` remains bound, and no register record is appended.
#[test]
fn t_rt_git_df_cross_push_ancestor_blocks_atomic_descendant_push() {
  on_stored_shard_awaited(["df-anc-atomic"], |[repository]| async move {
    seed_df_repo(repository).await;
    push_empty_ok(
      repository,
      &[("", SECOND, b"refs/heads/topic")],
      CAPABILITIES,
    )
    .await;
    let held = on_state(|state| records(state, repository));
    let commands = [
      ("", SECOND, b"refs/heads/companion".as_slice()),
      ("", SECOND, b"refs/heads/topic/docs".as_slice()),
    ];
    let received = pushed_awaited(repository, &request(&commands, ATOMIC, empty_pack())).await;
    assert_atomic_df_refused(&received, b"refs/heads/topic");
    assert_eq!(
      on_state(|state| (
        bound(state, repository, "topic"),
        bound(state, repository, "companion"),
        bound(state, repository, "topic/docs"),
        records(state, repository),
      )),
      (true, false, false, held)
    );
  });
}

/// Red-team regression (`rt-git-df`, §4.17.2): Push 1 creates `refs/heads/topic/docs`; Push 2
/// pushes `refs/heads/topic` (both non-atomic and `--atomic` with a sibling). Expect: non-atomic
/// is refused `REFNAME_CONFLICT` and `--atomic` is refused `ATOMIC_TRANSACTION_FAILED` (both
/// naming `refs/heads/topic/docs`), `refs/heads/topic` and `refs/heads/companion` never land, and
/// `refs/heads/topic/docs` stays intact.
#[test]
fn t_rt_git_df_cross_push_descendant_blocks_ancestor_push() {
  on_stored_shard_awaited(["df-desc-anc"], |[repository]| async move {
    seed_df_repo(repository).await;
    push_empty_ok(
      repository,
      &[("", SECOND, b"refs/heads/topic/docs")],
      CAPABILITIES,
    )
    .await;
    let held = on_state(|state| records(state, repository));
    let non_atomic = pushed_awaited(
      repository,
      &request(
        &[("", SECOND, b"refs/heads/topic")],
        CAPABILITIES,
        empty_pack(),
      ),
    )
    .await;
    assert_df_refused(&non_atomic, b"refs/heads/topic/docs");
    let atomic_cmds = [
      ("", SECOND, b"refs/heads/companion".as_slice()),
      ("", SECOND, b"refs/heads/topic".as_slice()),
    ];
    let atomic = pushed_awaited(repository, &request(&atomic_cmds, ATOMIC, empty_pack())).await;
    assert_atomic_df_refused(&atomic, b"refs/heads/topic/docs");
    assert_eq!(
      on_state(|state| (
        bound(state, repository, "topic/docs"),
        bound(state, repository, "topic"),
        bound(state, repository, "companion"),
        records(state, repository),
      )),
      (true, false, false, held)
    );
  });
}

/// Red-team regression (`rt-git-df`, §4.17.2): same-batch delete+create D/F replacement is
/// refused under `--atomic` (preserving the original ref, matching stock Git 2.56.1 across
/// `files-loose`, `files-packed`, and `reftable`) and succeeds without `--atomic` in both
/// directions.
#[test]
fn t_rt_git_df_same_batch_delete_and_replace_succeeds() {
  on_stored_shard_awaited(["df-replace"], |[repository]| async move {
    seed_df_repo(repository).await;
    push_empty_ok(
      repository,
      &[("", SECOND, b"refs/heads/topic")],
      CAPABILITIES,
    )
    .await;
    let to_desc = [
      (SECOND, "", b"refs/heads/topic".as_slice()),
      ("", SECOND, b"refs/heads/topic/docs/deep".as_slice()),
    ];
    let atomic_desc = pushed_awaited(repository, &request(&to_desc, ATOMIC, empty_pack())).await;
    assert_atomic_df_refused(&atomic_desc, b"refs/heads/topic");
    assert_eq!(
      on_state(|state| (
        bound(state, repository, "topic"),
        bound(state, repository, "topic/docs/deep"),
      )),
      (true, false)
    );
    push_empty_ok(repository, &to_desc, CAPABILITIES).await;
    assert_eq!(
      on_state(|state| (
        bound(state, repository, "topic"),
        bound(state, repository, "topic/docs/deep"),
      )),
      (false, true)
    );
    let to_anc = [
      (SECOND, "", b"refs/heads/topic/docs/deep".as_slice()),
      ("", SECOND, b"refs/heads/topic".as_slice()),
    ];
    let atomic_anc = pushed_awaited(repository, &request(&to_anc, ATOMIC, empty_pack())).await;
    assert_atomic_df_refused(&atomic_anc, b"refs/heads/topic/docs/deep");
    assert_eq!(
      on_state(|state| (
        bound(state, repository, "topic"),
        bound(state, repository, "topic/docs/deep"),
      )),
      (false, true)
    );
    push_empty_ok(repository, &to_anc, CAPABILITIES).await;
    assert_eq!(
      on_state(|state| (
        bound(state, repository, "topic"),
        bound(state, repository, "topic/docs/deep"),
      )),
      (true, false)
    );
  });
}

/// Verifies cross-push tag D/F conflicts in both directions (`refs/tags/rel` vs `refs/tags/rel/1`
/// and `refs/tags/deep/1` vs `refs/tags/deep`).
async fn assert_tag_df_conflicts(repository: RepositoryId) {
  let rel_child = pushed_awaited(
    repository,
    &request(
      &[("", SECOND, b"refs/tags/rel/1")],
      CAPABILITIES,
      empty_pack(),
    ),
  )
  .await;
  assert_df_refused(&rel_child, b"refs/tags/rel");
  let deep_parent = pushed_awaited(
    repository,
    &request(
      &[("", SECOND, b"refs/tags/deep")],
      CAPABILITIES,
      empty_pack(),
    ),
  )
  .await;
  assert_df_refused(&deep_parent, b"refs/tags/deep/1");
  assert_eq!(
    on_state(|state| (
      bound(state, repository, "refs/tags/rel/1"),
      bound(state, repository, "refs/tags/deep"),
    )),
    (false, false)
  );
}

/// Verifies that a policy-hidden descendant ref (`refs/heads/secret/child`) still blocks D/F
/// parent creation (`refs/heads/secret`) without disclosing `refs/heads/secret/child` in the
/// refusal or sideband-2 output, while creating `refs/heads/refs` succeeds alongside
/// `refs/tags/rel` (no false positive on `"refs/"`).
async fn assert_hidden_and_refs_branch_df(repository: RepositoryId) {
  let secret_parent = pushed_awaited(
    repository,
    &request(
      &[("", SECOND, b"refs/heads/secret")],
      CAPABILITIES,
      empty_pack(),
    ),
  )
  .await;
  assert_hidden_df_refused(
    &secret_parent,
    REFNAME_CONFLICT,
    b"refs/heads/secret",
    b"refs/heads/secret/child",
  );
  push_empty_ok(
    repository,
    &[("", SECOND, b"refs/heads/refs")],
    CAPABILITIES,
  )
  .await;
  assert_eq!(
    on_state(|state| (
      bound(state, repository, "secret"),
      bound(state, repository, "refs"),
    )),
    (false, true)
  );
}

/// Red-team regression (`rt-git-df`, §4.17.2): cross-push D/F enforcement spans `refs/tags/*`
/// namespaces and policy-hidden refs while permitting `refs/heads/refs` alongside `refs/tags/*`.
#[test]
fn t_rt_git_df_cross_push_tags_hidden_and_refs_branch_namespace() {
  on_stored_shard_awaited(["df-tags-hidden"], |[repository]| async move {
    seed_df_repo(repository).await;
    let seed = [
      ("", SECOND, b"refs/tags/rel".as_slice()),
      ("", SECOND, b"refs/tags/deep/1".as_slice()),
      ("", SECOND, b"refs/heads/secret/child".as_slice()),
    ];
    push_empty_ok(repository, &seed, CAPABILITIES).await;
    on_state(|state| {
      set_policy(
        state,
        "df-tags-hidden",
        0,
        (
          vec![deny(PolicyRight::Read, "refs/heads/secret/child")],
          Vec::new(),
        ),
      );
    });
    assert_tag_df_conflicts(repository).await;
    assert_hidden_and_refs_branch_df(repository).await;
  });
}

/// Shape: in-memory content store budget for [`DfRepoFixture`].
const DF_TEST_BUDGET: u64 = 1 << 24;

/// Shape: in-memory content store window size for [`DfRepoFixture`].
const DF_TEST_WINDOW: usize = 1 << 16;

/// Pure in-memory repository fixture combining real `slates_db::repository::Repositories` and
/// `slates_git::store::Repository` with `slates_git::receive` (no `TestStore` or `Daemon` needed)
/// so cross-push D/F lookup logic is verified directly against real B-tree and store state.
struct DfRepoFixture {
  repositories: slates_db::repository::Repositories,
  content: slates_vcs::ContentStore,
  git: slates_git::store::Repository,
  repo_id: RepositoryId,
  commit_id: ObjectId,
  commit_hex: String,
  next_green: u64,
}

impl DfRepoFixture {
  /// Builds an in-memory Git repository seeded with one root commit on `refs/heads/main`.
  fn new() -> Self {
    let repo_id = RepositoryId { bytes: [1; 16] };
    let mut repositories = slates_db::repository::Repositories::new();
    let record = slates_db::catalog::RepositoryRecord {
      id: repo_id,
      name: "df-in-mem".to_owned(),
      tool: slates_db::catalog::VcsTool::Git,
      format: slates_db::catalog::ObjectFormat::Sha1,
      default_branch: Some("main".to_owned()),
      owner: owner(),
      policy: slates_db::catalog::RepositoryPolicy::default(),
      index_bits: 0,
    };
    repositories
      .apply(&slates_db::Op::RepositoryCreated { record })
      .unwrap();
    let content = slates_vcs::ContentStore::new(DF_TEST_BUDGET, DF_TEST_WINDOW).unwrap();
    let git = slates_git::store::Repository::new(ObjectFormat::Sha1);
    let (commit_id, objects) = flat_commit(1, "df-base", None);
    let mut fixture = Self {
      repositories,
      content,
      git,
      repo_id,
      commit_id,
      commit_hex: commit_id.to_string(),
      next_green: 0,
    };
    fixture.seed_objects(&objects);
    fixture
  }

  /// Mints a distinct `VolumeId` whose `serial()` equals `self.next_green`.
  fn mint_green(&mut self) -> slates_db::catalog::VolumeId {
    self.next_green += 1;
    let mut bytes = [0u8; 16];
    bytes[8..16].copy_from_slice(&self.next_green.to_be_bytes());
    slates_db::catalog::VolumeId { bytes }
  }

  /// Admits `objects` into `self.git` and commits `refs/heads/main` at `self.commit_id`.
  fn seed_objects(&mut self, objects: &[(slates_git::object_name::Kind, Vec<u8>)]) {
    let green = self.mint_green();
    self.bind_branch("main", green);
    let naming = slates_git::store::GitNaming {
      format: ObjectFormat::Sha1,
    };
    let mut push = slates_git::store::Push::new(ObjectFormat::Sha1);
    for (kind, bytes) in objects {
      let incoming = slates_git::store::Incoming {
        kind: *kind,
        content: bytes,
        claimed: None,
        depth: 0,
      };
      push
        .admit::<_, core::convert::Infallible>(&mut self.content, &naming, incoming)
        .unwrap();
    }
    self.git.seal(&self.content, &mut push).unwrap();
    let mv = self
      .git
      .admit(
        &self.content,
        &push,
        crate::vcs_store::green_key(green),
        Some(self.commit_id),
      )
      .unwrap();
    self
      .git
      .commit(&mut self.content, &mut push, &[mv])
      .unwrap();
    push.abandon(&mut self.content).unwrap();
  }

  /// Binds `namespace` to `green` in `self.repositories`.
  fn bind_branch(&mut self, namespace: &str, green: slates_db::catalog::VolumeId) {
    let record = slates_db::catalog::BranchRecord {
      repository: self.repo_id,
      name: namespace.to_owned(),
      green,
    };
    self
      .repositories
      .apply(&slates_db::Op::RepositoryBranchAdded { record })
      .unwrap();
  }

  /// Commits a live Git head at `self.commit_id` for `ref_name` in both `repositories` and `git`.
  fn add_live_ref(&mut self, ref_name: &[u8]) {
    let namespace = super::namespace_of(ref_name).unwrap().to_owned();
    let green = self.mint_green();
    self.bind_branch(&namespace, green);
    let mut push = slates_git::store::Push::new(ObjectFormat::Sha1);
    self.git.seal(&self.content, &mut push).unwrap();
    let mv = self
      .git
      .admit(
        &self.content,
        &push,
        crate::vcs_store::green_key(green),
        Some(self.commit_id),
      )
      .unwrap();
    self
      .git
      .commit(&mut self.content, &mut push, &[mv])
      .unwrap();
    push.abandon(&mut self.content).unwrap();
  }

  /// Retires `ref_name` from `repositories` and records a delete version in `git`.
  fn delete_live_ref(&mut self, ref_name: &[u8]) {
    let namespace = super::namespace_of(ref_name).unwrap().to_owned();
    let green = self.repositories.branch(self.repo_id, &namespace).unwrap();
    self
      .repositories
      .apply(&slates_db::Op::RepositoryBranchRetired {
        repository: self.repo_id,
        name: namespace,
      })
      .unwrap();
    let mut push = slates_git::store::Push::new(ObjectFormat::Sha1);
    self.git.seal(&self.content, &mut push).unwrap();
    let mv = self
      .git
      .admit(
        &self.content,
        &push,
        crate::vcs_store::green_key(green),
        None,
      )
      .unwrap();
    self
      .git
      .commit(&mut self.content, &mut push, &[mv])
      .unwrap();
    push.abandon(&mut self.content).unwrap();
  }

  /// Binds an unborn branch `namespace` with zero versions in `self.git`.
  fn add_unborn_branch(&mut self, namespace: &str) {
    let green = self.mint_green();
    self.bind_branch(namespace, green);
  }

  /// Whether `namespace` is currently bound in `self.repositories`.
  fn has_branch(&self, namespace: &str) -> bool {
    self.repositories.branch(self.repo_id, namespace).is_some()
  }

  /// Prepares a checked push and [`slates_git::receive::Deciding`] instance over `commands` using
  /// `hidden` without stepping it yet, so tests can interleave multiple concurrent decisions.
  fn start_deciding<H: slates_git::receive::HiddenRefs>(
    &self,
    commands: &[(&str, &str, &[u8])],
    capabilities: &[u8],
    hidden: &H,
  ) -> (
    slates_git::receive::Deciding<()>,
    slates_git::unpack::Held,
    slates_git::Admission,
  ) {
    let wire = request(commands, capabilities, empty_pack());
    let mut admission = slates_git::Admission::new(u64::MAX);
    let mut reader = slates_git::receive::RequestReader::new(&OURS);
    reader.read(&wire, &mut admission).unwrap();
    let req = reader.request().unwrap();
    let held = slates_git::unpack::Held::default();
    let indexed = slates_git::store::views::IndexedObjects::new(&self.git, &self.content, u64::MAX);
    let checked =
      slates_git::receive::check(req, None, (&indexed, &held), hidden, &mut admission).unwrap();
    let deciding = slates_git::receive::Deciding::new(checked, &mut admission).unwrap();
    (deciding, held, admission)
  }

  /// Drives real `slates_git::receive::{check, decide}` over `commands` using
  /// `super::ref_conflict_in`, `super::append_df_guard`, and `hidden`.
  fn receive_push_with_hidden<H: slates_git::receive::HiddenRefs>(
    &mut self,
    commands: &[(&str, &str, &[u8])],
    capabilities: &[u8],
    hidden: &H,
  ) -> Received {
    let (mut deciding, held, mut admission) = self.start_deciding(commands, capabilities, hidden);
    let mut judge = DfFixtureJudge {
      fixture: self,
      hidden,
      pause_ready_once: false,
    };
    while !deciding
      .step(Some(&held), &mut judge, &mut admission)
      .unwrap()
    {}
    deciding.received()
  }

  /// Drives real `slates_git::receive::{check, decide}` over `commands` with no hidden refs.
  fn receive_push(&mut self, commands: &[(&str, &str, &[u8])], capabilities: &[u8]) -> Received {
    self.receive_push_with_hidden(commands, capabilities, &slates_git::receive::NoneHidden)
  }

  /// Builds a [`super::PolicyHidden`] denying `PolicyRight::Read` on `pattern`.
  fn hidden_policy(&self, pattern: &str) -> super::PolicyHidden {
    let mut record = self.repositories.repository(self.repo_id).unwrap().clone();
    record.policy.rules.push(slates_db::catalog::PolicyRule {
      names: slates_db::catalog::PolicyNames::Refs,
      pattern: pattern.to_owned(),
      right: slates_db::catalog::PolicyRight::Read,
      effect: slates_db::catalog::PolicyEffect::Deny,
      who: slates_db::catalog::PolicyWho::Anyone,
    });
    super::PolicyHidden::of(&record, &owner()).unwrap()
  }
}

/// Test `Judge` wiring `super::ref_conflict_in` and `super::append_df_guard` directly to
/// `DfRepoFixture`.
struct DfFixtureJudge<'a, H: slates_git::receive::HiddenRefs + ?Sized> {
  fixture: &'a mut DfRepoFixture,
  hidden: &'a H,
  /// When true, the next `ready()` call returns `false` once to exercise cooperative yield races.
  pause_ready_once: bool,
}

impl<H: slates_git::receive::HiddenRefs + ?Sized> slates_git::receive::Judge
  for DfFixtureJudge<'_, H>
{
  type Accepted = ();

  fn ready(
    &mut self,
    _command: &slates_git::receive::Command,
    _pushed: &slates_git::receive::Pushed<'_>,
  ) -> bool {
    if self.pause_ready_once {
      self.pause_ready_once = false;
      return false;
    }
    true
  }

  fn ref_conflict(
    &self,
    name: &[u8],
    deleted: &[&[u8]],
  ) -> Option<slates_git::receive::RefConflict> {
    super::ref_conflict_in(
      &self.fixture.repositories,
      (&self.fixture.content, &self.fixture.git),
      self.fixture.repo_id,
      self.hidden,
      name,
      deleted,
    )
  }

  fn namespace_revision(&self) -> u64 {
    self
      .fixture
      .repositories
      .log_position(self.fixture.repo_id, slates_db::catalog::StateLog::Names)
      .unwrap_or(0)
  }

  fn judge(
    &mut self,
    _command: &slates_git::receive::Command,
    _pushed: &slates_git::receive::Pushed<'_>,
  ) -> Result<(), Declined> {
    Ok(())
  }

  fn append(
    &mut self,
    command: &slates_git::receive::Command,
    _accepted: (),
  ) -> Result<Vec<slates_git::receive::Reported>, Declined> {
    super::append_df_guard(
      &self.fixture.repositories,
      (&self.fixture.content, &self.fixture.git),
      self.fixture.repo_id,
      self.hidden,
      command,
      REFNAME_CONFLICT,
    )?;
    if command.is_delete() {
      self.fixture.delete_live_ref(&command.name);
    } else {
      self.fixture.add_live_ref(&command.name);
    }
    Ok(Vec::new())
  }

  fn append_atomic(
    &mut self,
    accepted: Vec<(&slates_git::receive::Command, ())>,
  ) -> Result<Vec<Vec<slates_git::receive::Reported>>, Declined> {
    let count = accepted.len();
    for (command, _) in accepted {
      if command.is_delete() {
        self.fixture.delete_live_ref(&command.name);
      } else {
        self.fixture.add_live_ref(&command.name);
      }
    }
    Ok((0..count).map(|_| Vec::new()).collect())
  }
}

/// Red-team regression (`rt-git-df`, in-memory `Repositories` + `slates_git::store::Repository`):
/// Push 1 creates `refs/heads/topic`; Push 2 (`--atomic`) pushes `[companion, topic/docs]`.
/// Expect: refused atomically (`[ATOMIC_TRANSACTION_FAILED, ATOMIC_TRANSACTION_FAILED]` naming
/// `refs/heads/topic` once), neither `companion` nor `topic/docs` applied, `topic` intact.
#[test]
fn t_rt_git_df_in_memory_cross_push_ancestor_blocks_atomic_descendant() {
  let mut fixture = DfRepoFixture::new();
  let hex = fixture.commit_hex.clone();
  fixture.add_live_ref(b"refs/heads/topic");
  let received = fixture.receive_push(
    &[
      ("", &hex, b"refs/heads/companion"),
      ("", &hex, b"refs/heads/topic/docs"),
    ],
    ATOMIC,
  );
  assert_atomic_df_refused(&received, b"refs/heads/topic");
  assert_eq!(
    (
      fixture.has_branch("topic"),
      fixture.has_branch("companion"),
      fixture.has_branch("topic/docs")
    ),
    (true, false, false)
  );
}

/// Red-team regression (`rt-git-df`, in-memory): existing descendants (`topic/docs`, `topic/notes`)
/// block creating `refs/heads/topic` both standalone and when only one of two descendants is
/// deleted in the same `--atomic` batch.
#[test]
fn t_rt_git_df_in_memory_cross_push_descendant_blocks_ancestor_and_partial_delete() {
  let mut fixture = DfRepoFixture::new();
  let hex = fixture.commit_hex.clone();
  fixture.add_live_ref(b"refs/heads/topic/docs");
  fixture.add_live_ref(b"refs/heads/topic/notes");
  let single = fixture.receive_push(&[("", &hex, b"refs/heads/topic")], CAPABILITIES);
  assert_df_refused(&single, b"refs/heads/topic/docs");
  let partial = fixture.receive_push(
    &[
      (&hex, "", b"refs/heads/topic/docs"),
      ("", &hex, b"refs/heads/topic"),
    ],
    ATOMIC,
  );
  assert_atomic_df_refused(&partial, b"refs/heads/topic/docs");
  assert_eq!(
    (
      fixture.has_branch("topic"),
      fixture.has_branch("topic/docs"),
      fixture.has_branch("topic/notes")
    ),
    (false, true, true)
  );
  let non_atomic_partial = fixture.receive_push(
    &[
      (&hex, "", b"refs/heads/topic/docs"),
      ("", &hex, b"refs/heads/topic"),
    ],
    CAPABILITIES,
  );
  assert_eq!(
    reasons(&non_atomic_partial),
    [b"ok".as_slice(), REFNAME_CONFLICT]
  );
  assert_first_line_names(&non_atomic_partial, b"refs/heads/topic/notes");
  assert_eq!(
    (
      fixture.has_branch("topic"),
      fixture.has_branch("topic/docs"),
      fixture.has_branch("topic/notes")
    ),
    (false, false, true)
  );
}

/// Red-team regression (`rt-git-df`, in-memory): same-batch delete+create D/F replacement is
/// refused under `--atomic` (preserving the original ref, matching stock Git 2.56.1) and succeeds
/// without `--atomic` in both directions.
#[test]
fn t_rt_git_df_in_memory_same_batch_delete_and_replace_succeeds() {
  let mut fixture = DfRepoFixture::new();
  let hex = fixture.commit_hex.clone();
  fixture.add_live_ref(b"refs/heads/topic");
  let atomic_desc = fixture.receive_push(
    &[
      (&hex, "", b"refs/heads/topic"),
      ("", &hex, b"refs/heads/topic/docs/deep"),
    ],
    ATOMIC,
  );
  assert_atomic_df_refused(&atomic_desc, b"refs/heads/topic");
  assert_eq!(
    (
      fixture.has_branch("topic"),
      fixture.has_branch("topic/docs/deep")
    ),
    (true, false)
  );
  let non_atomic_desc = fixture.receive_push(
    &[
      (&hex, "", b"refs/heads/topic"),
      ("", &hex, b"refs/heads/topic/docs/deep"),
    ],
    CAPABILITIES,
  );
  assert_eq!(reasons(&non_atomic_desc), vec![b"ok".to_vec(); 2]);
  assert_eq!(
    (
      fixture.has_branch("topic"),
      fixture.has_branch("topic/docs/deep")
    ),
    (false, true)
  );
  let atomic_anc = fixture.receive_push(
    &[
      (&hex, "", b"refs/heads/topic/docs/deep"),
      ("", &hex, b"refs/heads/topic"),
    ],
    ATOMIC,
  );
  assert_atomic_df_refused(&atomic_anc, b"refs/heads/topic/docs/deep");
  assert_eq!(
    (
      fixture.has_branch("topic"),
      fixture.has_branch("topic/docs/deep")
    ),
    (false, true)
  );
  let non_atomic_anc = fixture.receive_push(
    &[
      (&hex, "", b"refs/heads/topic/docs/deep"),
      ("", &hex, b"refs/heads/topic"),
    ],
    CAPABILITIES,
  );
  assert_eq!(reasons(&non_atomic_anc), vec![b"ok".to_vec(); 2]);
  assert_eq!(
    (
      fixture.has_branch("topic"),
      fixture.has_branch("topic/docs/deep")
    ),
    (true, false)
  );
}

/// Red-team regression (`rt-git-df`, in-memory): tag D/F conflicts and policy-hidden refs are
/// refused (with hidden refs never disclosed in sideband-2 output), while unborn branches,
/// `refs/heads/refs` alongside `refs/tags/*`, and sibling prefixes (`topic2`) are never falsely
/// refused.
#[test]
fn t_rt_git_df_in_memory_tags_unborn_and_refs_branch_boundaries() {
  use slates_git::receive::HiddenRefs as _;
  let mut fixture = DfRepoFixture::new();
  let hex = fixture.commit_hex.clone();
  fixture.add_live_ref(b"refs/tags/rel");
  fixture.add_live_ref(b"refs/tags/deep/1");
  fixture.add_live_ref(b"refs/heads/topic");
  fixture.add_live_ref(b"refs/heads/secret/child");
  fixture.add_unborn_branch("unborn");
  fixture.add_unborn_branch("unborn_dir/leaf");
  let hidden = fixture.hidden_policy("refs/heads/secret/child");
  assert_eq!(
    (
      hidden.is_hidden(b"refs/heads/secret/child"),
      hidden.is_hidden(b"refs/heads/secret")
    ),
    (true, false)
  );
  let tag_child = fixture.receive_push(&[("", &hex, b"refs/tags/rel/1")], CAPABILITIES);
  assert_df_refused(&tag_child, b"refs/tags/rel");
  let tag_parent = fixture.receive_push(&[("", &hex, b"refs/tags/deep")], CAPABILITIES);
  assert_df_refused(&tag_parent, b"refs/tags/deep/1");
  let hidden_parent =
    fixture.receive_push_with_hidden(&[("", &hex, b"refs/heads/secret")], CAPABILITIES, &hidden);
  assert_hidden_df_refused(
    &hidden_parent,
    REFNAME_CONFLICT,
    b"refs/heads/secret",
    b"refs/heads/secret/child",
  );
  assert!(!fixture.has_branch("secret"));
  fixture.add_live_ref(b"refs/heads/vault");
  let hidden_anc = fixture.hidden_policy("refs/heads/vaul?");
  assert_eq!(
    (
      hidden_anc.is_hidden(b"refs/heads/vault"),
      hidden_anc.is_hidden(b"refs/heads/vault/leaf")
    ),
    (true, false)
  );
  let hidden_child =
    fixture.receive_push_with_hidden(&[("", &hex, b"refs/heads/vault/leaf")], ATOMIC, &hidden_anc);
  assert_hidden_df_refused(
    &hidden_child,
    ATOMIC_TRANSACTION_FAILED,
    b"refs/heads/vault/leaf",
    b"'refs/heads/vault' exists",
  );
  assert!(!fixture.has_branch("vault/leaf"));
  let allowed = fixture.receive_push(
    &[
      ("", &hex, b"refs/heads/unborn/child"),
      ("", &hex, b"refs/heads/unborn_dir"),
      ("", &hex, b"refs/heads/refs"),
      ("", &hex, b"refs/heads/topic2"),
    ],
    ATOMIC,
  );
  assert_eq!(reasons(&allowed), vec![b"ok".to_vec(); 4]);
}

/// Red-team regression (`rt-git-df`, in-memory): non-atomic same-batch D/F creates reject the
/// ancestor (`topic`) and publish the descendant (`topic/docs/deep`) plus `companion` in both
/// push orders, and 3-level chains (`a`, `a/b`, `a/b/c`) keep only `a/b/c`.
#[test]
fn t_rt_git_df_in_memory_non_atomic_same_batch_ordering_and_three_level_chain() {
  let mut forward = DfRepoFixture::new();
  let hex = forward.commit_hex.clone();
  let got = forward.receive_push(
    &[
      ("", &hex, b"refs/heads/topic"),
      ("", &hex, b"refs/heads/topic/docs/deep"),
      ("", &hex, b"refs/heads/companion"),
    ],
    CAPABILITIES,
  );
  assert_eq!(
    reasons(&got),
    [REFNAME_CONFLICT, b"ok".as_slice(), b"ok".as_slice()]
  );
  assert_first_line_names(
    &got,
    b"cannot process 'refs/heads/topic' and 'refs/heads/topic/docs/deep' at the same time",
  );
  assert_eq!(
    (
      forward.has_branch("topic"),
      forward.has_branch("topic/docs/deep"),
      forward.has_branch("companion"),
    ),
    (false, true, true)
  );

  let mut reversed = DfRepoFixture::new();
  let hex = reversed.commit_hex.clone();
  let got = reversed.receive_push(
    &[
      ("", &hex, b"refs/heads/topic/docs/deep"),
      ("", &hex, b"refs/heads/topic"),
      ("", &hex, b"refs/heads/companion"),
    ],
    CAPABILITIES,
  );
  assert_eq!(
    reasons(&got),
    [b"ok".as_slice(), REFNAME_CONFLICT, b"ok".as_slice()]
  );
  assert_first_line_names(
    &got,
    b"cannot process 'refs/heads/topic' and 'refs/heads/topic/docs/deep' at the same time",
  );
  assert_eq!(
    (
      reversed.has_branch("topic"),
      reversed.has_branch("topic/docs/deep"),
      reversed.has_branch("companion"),
    ),
    (false, true, true)
  );

  let mut chain = DfRepoFixture::new();
  let hex = chain.commit_hex.clone();
  let got = chain.receive_push(
    &[
      ("", &hex, b"refs/heads/a"),
      ("", &hex, b"refs/heads/a/b"),
      ("", &hex, b"refs/heads/a/b/c"),
    ],
    CAPABILITIES,
  );
  assert_eq!(
    reasons(&got),
    [REFNAME_CONFLICT, REFNAME_CONFLICT, b"ok".as_slice()]
  );
  assert_eq!(
    (
      chain.has_branch("a"),
      chain.has_branch("a/b"),
      chain.has_branch("a/b/c"),
    ),
    (false, false, true)
  );
}

/// Red-team regression (`rt-git-post-codex`, in-memory): `IndexedObjects::kind` and `Intake::kind`
/// answer from the object index without inflating or lending full object bytes.
#[test]
fn t_rt_git_intake_kind_uses_object_index_without_inflating_bytes() {
  use slates_git::object_name::Kind;
  use slates_git::receive::Repository as _;
  let fixture = DfRepoFixture::new();
  let indexed =
    slates_git::store::views::IndexedObjects::new(&fixture.git, &fixture.content, u64::MAX);
  assert_eq!(indexed.kind(&fixture.commit_id), Some(Kind::Commit));
  assert_eq!(indexed.kind(&zero()), None);
  let indexed_counters = indexed.counters();
  assert_eq!(
    (indexed_counters.assembled, indexed_counters.lent_as_kept),
    (0, 0),
    "IndexedObjects::kind must read the object index without inflating object bytes"
  );

  let intake = super::intake::Intake {
    indexed: slates_git::store::views::IndexedObjects::new(
      &fixture.git,
      &fixture.content,
      u64::MAX,
    ),
    quarantined: super::intake::Quarantined::new(None, &fixture.content, (&fixture.git, None)),
    queue: slates_git::unpack::Queued::default(),
  };
  assert_eq!(intake.kind(&fixture.commit_id), Some(Kind::Commit));
  assert_eq!(intake.kind(&zero()), None);
  let intake_counters = intake.indexed.counters();
  assert_eq!(
    (intake_counters.assembled, intake_counters.lent_as_kept),
    (0, 0),
    "Intake::kind must read the object index without inflating object bytes"
  );
}

/// Drives `deciding` one step on `fixture` with `hidden`, optionally pausing `ready()` once.
fn step_deciding<H: slates_git::receive::HiddenRefs>(
  fixture: &mut DfRepoFixture,
  hidden: &H,
  deciding: &mut slates_git::receive::Deciding<()>,
  held: &slates_git::unpack::Held,
  admission: &mut slates_git::Admission,
  pause_ready_once: bool,
) -> bool {
  let mut judge = DfFixtureJudge {
    fixture,
    hidden,
    pause_ready_once,
  };
  deciding.step(Some(held), &mut judge, admission).unwrap()
}

/// Finishes stepping `deciding` to completion on `fixture` with `hidden`.
fn finish_deciding<H: slates_git::receive::HiddenRefs>(
  fixture: &mut DfRepoFixture,
  hidden: &H,
  mut deciding: slates_git::receive::Deciding<()>,
  held: &slates_git::unpack::Held,
  admission: &mut slates_git::Admission,
) -> Received {
  while !step_deciding(fixture, hidden, &mut deciding, held, admission, false) {}
  deciding.received()
}

/// Verifies two interleaved atomic `Deciding` pushes (`refs/heads/x` vs `[refs/heads/z,
/// refs/heads/x/y]`) that both clear `CheckingDf` before either commits cannot both commit.
fn assert_interleaved_atomic_deciding_race() {
  let mut fixture = DfRepoFixture::new();
  let hex = fixture.commit_hex.clone();
  let none = slates_git::receive::NoneHidden;
  let (mut push_a, held_a, mut adm_a) =
    fixture.start_deciding(&[("", &hex, b"refs/heads/x")], ATOMIC, &none);
  let (mut push_b, held_b, mut adm_b) = fixture.start_deciding(
    &[("", &hex, b"refs/heads/z"), ("", &hex, b"refs/heads/x/y")],
    ATOMIC,
    &none,
  );
  // Both pushes clear `CheckingDf` cooperatively while neither ref exists yet.
  assert!(!step_deciding(
    &mut fixture,
    &none,
    &mut push_a,
    &held_a,
    &mut adm_a,
    false
  ));
  assert!(!step_deciding(
    &mut fixture,
    &none,
    &mut push_b,
    &held_b,
    &mut adm_b,
    false
  ));
  assert!(!step_deciding(
    &mut fixture,
    &none,
    &mut push_b,
    &held_b,
    &mut adm_b,
    false
  ));
  // Push A completes first and commits `refs/heads/x`; Push B's append-time guard must roll back.
  let out_a = finish_deciding(&mut fixture, &none, push_a, &held_a, &mut adm_a);
  let out_b = finish_deciding(&mut fixture, &none, push_b, &held_b, &mut adm_b);
  assert_eq!(reasons(&out_a), [b"ok"]);
  assert_atomic_df_refused(&out_b, b"refs/heads/x");
  assert_eq!(
    (
      fixture.has_branch("x"),
      fixture.has_branch("x/y"),
      fixture.has_branch("z"),
    ),
    (true, false, false)
  );
}

/// Verifies a non-atomic push that clears `non_atomic_df_conflict` and yields in `ready()` is
/// refused `REFNAME_CONFLICT` at `append` if a concurrent push commits a conflicting ref first,
/// and that an atomic append-time guard redacts a concurrently created hidden ref.
fn assert_interleaved_non_atomic_and_hidden_race() {
  let mut fixture = DfRepoFixture::new();
  let hex = fixture.commit_hex.clone();
  let none = slates_git::receive::NoneHidden;
  let (mut plain, held_p, mut adm_p) =
    fixture.start_deciding(&[("", &hex, b"refs/heads/p/q")], CAPABILITIES, &none);
  // Step 1 clears `non_atomic_df_conflict` (`df_checked = true`) and yields on `ready() == false`.
  assert!(!step_deciding(
    &mut fixture,
    &none,
    &mut plain,
    &held_p,
    &mut adm_p,
    true
  ));
  // Concurrent push commits `refs/heads/p` during the cooperative yield.
  let winner = fixture.receive_push(&[("", &hex, b"refs/heads/p")], ATOMIC);
  assert_eq!(reasons(&winner), [b"ok"]);
  let loser = finish_deciding(&mut fixture, &none, plain, &held_p, &mut adm_p);
  assert_df_refused(&loser, b"refs/heads/p");
  assert_eq!(
    (fixture.has_branch("p"), fixture.has_branch("p/q")),
    (true, false)
  );

  let hidden = fixture.hidden_policy("refs/heads/secret/child");
  let (mut secret_anc, held_s, mut adm_s) =
    fixture.start_deciding(&[("", &hex, b"refs/heads/secret")], ATOMIC, &hidden);
  assert!(!step_deciding(
    &mut fixture,
    &hidden,
    &mut secret_anc,
    &held_s,
    &mut adm_s,
    false
  ));
  fixture.add_live_ref(b"refs/heads/secret/child");
  let hidden_out = finish_deciding(&mut fixture, &hidden, secret_anc, &held_s, &mut adm_s);
  assert_hidden_df_refused(
    &hidden_out,
    ATOMIC_TRANSACTION_FAILED,
    b"refs/heads/secret",
    b"refs/heads/secret/child",
  );
  assert!(!fixture.has_branch("secret"));
}

/// Red-team regression (`rt-git-post3-claude`, append-time D/F race guard, in-memory):
/// two interleaved `Deciding` instances creating `refs/heads/x` and `refs/heads/x/y` (atomic ×
/// atomic, non-atomic `ready()`-yield × atomic, and hidden-ref race) cannot both commit.
#[test]
fn t_rt_git_df_in_memory_interleaved_deciding_cannot_both_commit() {
  assert_interleaved_atomic_deciding_race();
  assert_interleaved_non_atomic_and_hidden_race();
}

/// Steps one `ReceivePack` once on an awaiting shard task, handling `Answering::Turned` via
/// `carry_awaited`.
async fn step_receive_pack(push: &mut ReceivePack) -> Option<Received> {
  let mut answer = Vec::new();
  match on_state(|state| push.answer_step(state, &mut answer)).expect("stepped") {
    Answering::Answered(received) => Some(*received),
    Answering::Turned => {
      slates_rt::futures::yield_now().await;
      carry_awaited(push).await.expect("carried");
      None
    }
    #[cfg(unix)]
    step @ Answering::Hook(_) => panic!("no hook configured: {step:?}"),
  }
}

/// Asserts exactly one of the two interleaved pushes (`refs/heads/x` vs `[refs/heads/z,
/// refs/heads/x/y]`) committed and the loser rolled back with `ATOMIC_TRANSACTION_FAILED`.
fn assert_interleaved_receive_pack_outcome(
  state: &ShardState,
  repository: RepositoryId,
  held: usize,
  out_a: &Received,
  out_b: &Received,
) {
  let (has_x, has_xy, has_z) = (
    bound(state, repository, "x"),
    bound(state, repository, "x/y"),
    bound(state, repository, "z"),
  );
  assert_eq!(
    (records(state, repository), has_x ^ has_xy),
    (held + 1, true),
    "x={has_x}, x/y={has_xy}"
  );
  if has_x {
    assert_eq!((reasons(out_a), has_z), (vec![b"ok".to_vec()], false));
    assert_atomic_df_refused(out_b, b"refs/heads/x");
    return;
  }
  assert_eq!(
    (reasons(out_b), reasons(out_a), has_z),
    (
      vec![b"ok".to_vec(), b"ok".to_vec()],
      vec![ATOMIC_TRANSACTION_FAILED.to_vec()],
      true,
    )
  );
  assert_first_line_names(out_a, b"refs/heads/x/y");
}

/// Red-team regression (`rt-git-post3-claude`, stored shard): two real `ReceivePack` pushes
/// creating `refs/heads/x` and `[refs/heads/z, refs/heads/x/y]` with `--atomic` interleaved one
/// `answer_step` at a time on the same shard cannot both commit; the winner lands cleanly and the
/// loser rolls back with `ATOMIC_TRANSACTION_FAILED`.
#[test]
fn t_rt_git_df_interleaved_receive_packs_cannot_both_commit() {
  on_stored_shard_awaited(["df-interleave"], |[repository]| async move {
    seed_df_repo(repository).await;
    let held = on_state(|state| records(state, repository));
    let req_a = request(&[("", SECOND, b"refs/heads/x")], ATOMIC, empty_pack());
    let req_b = request(
      &[
        ("", SECOND, b"refs/heads/z"),
        ("", SECOND, b"refs/heads/x/y"),
      ],
      ATOMIC,
      empty_pack(),
    );
    let (mut push_a, mut push_b) = on_state(|state| {
      let (_, mut push_a) = started(state, repository);
      let (_, mut push_b) = started(state, repository);
      push_a.input(state, &req_a).unwrap();
      push_a.end(state).unwrap();
      push_b.input(state, &req_b).unwrap();
      push_b.end(state).unwrap();
      (push_a, push_b)
    });
    let (mut done_a, mut done_b) = (None, None);
    while done_a.is_none() || done_b.is_none() {
      if done_a.is_none() {
        done_a = step_receive_pack(&mut push_a).await;
      }
      if done_b.is_none() {
        done_b = step_receive_pack(&mut push_b).await;
      }
    }
    dropped_in_a_step(push_a);
    dropped_in_a_step(push_b);
    on_state(|state| {
      assert_interleaved_receive_pack_outcome(
        state,
        repository,
        held,
        &done_a.unwrap(),
        &done_b.unwrap(),
      );
    });
  });
}

/// Shape: sibling refs pushed atomically to verify O(1) per-step pacing on `ServerJudge`.
const ATOMIC_PACE_REFS: usize = 8;

/// Drives `push` to completion one `answer_step` at a time, returning `(received, max_df_per_step,
/// final_step_df, total_df)` counted via `super::ref_conflict_in_calls`.
async fn drive_receive_pack_counting_df(push: &mut ReceivePack) -> (Received, usize, usize, usize) {
  let mut max_step = 0usize;
  let mut total = 0usize;
  loop {
    let before = super::ref_conflict_in_calls();
    let done = step_receive_pack(push).await;
    let delta = super::ref_conflict_in_calls().saturating_sub(before);
    max_step = max_step.max(delta);
    total = total.saturating_add(delta);
    if let Some(received) = done {
      return (received, max_step, delta, total);
    }
  }
}

/// Red-team regression (`rt-git-post4`, `atomic-pace.py`, §4.3 & §4.17.2): an N-ref `--atomic`
/// push driven through real `ReceivePack` / `ServerJudge` MUST perform `<= 1` `ref_conflict_in`
/// lookup per step and **0** `ref_conflict_in` lookups in the final `ServerJudge::append_atomic`
/// step (exact total == N across `CheckingDf` alone when uncontended).
#[test]
fn t_rt_git_server_judge_atomic_pacing_zero_lookups_in_append() {
  on_stored_shard_awaited(["atomic-pace"], |[repository]| async move {
    seed_df_repo(repository).await;
    let names: Vec<Vec<u8>> = (0..ATOMIC_PACE_REFS)
      .map(|index| format!("refs/heads/pace-{index:02}").into_bytes())
      .collect();
    let commands: Vec<(&str, &str, &[u8])> = names
      .iter()
      .map(|name| ("", SECOND, name.as_slice()))
      .collect();
    let wire = request(&commands, ATOMIC, empty_pack());
    let mut push = on_state(|state| {
      let (_, mut push) = started(state, repository);
      push.input(state, &wire).unwrap();
      push.end(state).unwrap();
      push
    });
    let (received, max_step, final_step, total) = drive_receive_pack_counting_df(&mut push).await;
    dropped_in_a_step(push);
    assert_eq!(
      (reasons(&received), max_step <= 1, final_step, total),
      (
        vec![b"ok".to_vec(); ATOMIC_PACE_REFS],
        true,
        0,
        ATOMIC_PACE_REFS,
      ),
      "max_step={max_step}, final_step={final_step}, total={total}"
    );
  });
}

/// Thin wrapper over real [`super::ServerJudge`] that returns `false` from `ready()` once so a
/// test can pause a non-atomic `Deciding` right between `non_atomic_df_conflict` (`df_checked =
/// true`) and `ServerJudge::append`, exercising `ServerJudge::check_append_df` directly.
struct PauseReadyOnce<'j> {
  /// Underlying production judge.
  inner: super::ServerJudge<'j>,
  /// Whether the next `ready()` call should yield once.
  pause_once: bool,
}

impl slates_git::receive::Judge for PauseReadyOnce<'_> {
  type Accepted = super::AcceptedEntry;

  fn rank(
    &mut self,
    command: &slates_git::receive::Command,
    pushed: &slates_git::receive::Pushed<'_>,
  ) -> u64 {
    self.inner.rank(command, pushed)
  }

  fn ready(
    &mut self,
    command: &slates_git::receive::Command,
    pushed: &slates_git::receive::Pushed<'_>,
  ) -> bool {
    if self.pause_once {
      self.pause_once = false;
      return false;
    }
    self.inner.ready(command, pushed)
  }

  fn ready_to_append(&mut self) -> bool {
    self.inner.ready_to_append()
  }

  fn judge(
    &mut self,
    command: &slates_git::receive::Command,
    pushed: &slates_git::receive::Pushed<'_>,
  ) -> Result<Self::Accepted, Declined> {
    self.inner.judge(command, pushed)
  }

  fn append(
    &mut self,
    command: &slates_git::receive::Command,
    accepted: Self::Accepted,
  ) -> Result<Vec<slates_git::receive::Reported>, Declined> {
    self.inner.append(command, accepted)
  }

  fn append_atomic(
    &mut self,
    accepted: Vec<(&slates_git::receive::Command, Self::Accepted)>,
  ) -> Result<Vec<Vec<slates_git::receive::Reported>>, Declined> {
    self.inner.append_atomic(accepted)
  }

  fn ref_conflict(
    &self,
    name: &[u8],
    deleted: &[&[u8]],
  ) -> Option<slates_git::receive::RefConflict> {
    self.inner.ref_conflict(name, deleted)
  }

  fn namespace_revision(&self) -> u64 {
    self.inner.namespace_revision()
  }

  fn df_recheck_budget(&self) -> usize {
    self.inner.df_recheck_budget()
  }
}

/// Steps `push` until `target_df_calls` `ref_conflict_in` lookups have run (proving `CheckingDf`
/// completed) without finishing the push, asserting each step performs `<= 1` lookup.
async fn step_until_df_checked(push: &mut ReceivePack, target_df_calls: usize) {
  let mut observed = 0usize;
  while observed < target_df_calls {
    let before = super::ref_conflict_in_calls();
    assert!(
      step_receive_pack(push).await.is_none(),
      "push must still be in flight after {observed}/{target_df_calls} D/F checks"
    );
    let delta = super::ref_conflict_in_calls().saturating_sub(before);
    assert!(delta <= 1, "expected <= 1 lookup per step, got {delta}");
    observed = observed.saturating_add(delta);
  }
}

/// Drives `push` through checking, sealing, and homing without stepping `Deciding` yet, returning
/// the extracted `DecidingPush` poised before step 0 so tests can drive [`super::ServerJudge`]
/// directly on `state`.
fn take_ready_deciding(state: &mut ShardState, push: &mut ReceivePack) -> Box<super::DecidingPush> {
  let quantum = state.config.step_quantum_ns();
  while !push.check_turn(state, quantum).unwrap() {}
  let mut sink = Vec::new();
  let super::Begun::Sealing(mut sealing) = push.begin(state, false, &mut sink).unwrap() else {
    panic!("expected Sealing from begin");
  };
  loop {
    match push.seal_turn(state, *sealing, quantum).unwrap() {
      super::Sealed::Turned => {
        let super::AnswerState::Sealing(next) =
          core::mem::replace(&mut push.answer, super::AnswerState::Done)
        else {
          panic!("expected Sealing after Turned");
        };
        sealing = next;
      }
      super::Sealed::Deciding(mut decision) => {
        assert!(push.homing_turn(state, &mut decision).unwrap());
        return decision;
      }
      other => panic!(
        "unexpected seal outcome: {:?}",
        core::mem::discriminant(&other)
      ),
    }
  }
}

/// Runs one `Deciding::step` over `decision` using a real [`super::ServerJudge`], optionally
/// pausing once in `ready()`.
fn step_direct_server_judge(
  state: &mut ShardState,
  push: &mut ReceivePack,
  decision: &mut super::DecidingPush,
  pause_ready_once: bool,
) -> bool {
  let super::DecidingPush {
    record,
    sealed,
    name,
    verdicts,
    deciding,
    admitting,
    restaging,
    preparing,
    peel_away,
    policy_away,
    making_room,
    door,
    ahead,
    non_atomic_batch,
    policy_checked,
    create_prepared,
    ..
  } = decision;
  let batch_admission_cap = push
    .admission
    .left()
    .saturating_add(non_atomic_batch.active_buffer_bytes());
  let inner = super::ServerJudge {
    state,
    push: sealed,
    record,
    principal: &push.principal,
    hidden: push.session.hidden(),
    name: *name,
    hooks: verdicts,
    admitting,
    restaging,
    preparing,
    peel_away,
    policy_away,
    making_room,
    door,
    ahead,
    non_atomic_batch,
    batch_admission_cap,
    policy_checked,
    create_prepared,
    last_df_clean: core::cell::RefCell::new(None),
    waits: &push.waits,
  };
  let mut judge = PauseReadyOnce {
    inner,
    pause_once: pause_ready_once,
  };
  deciding
    .step(None, &mut judge, &mut push.admission)
    .unwrap()
}

/// Verifies atomic interleaved D/F race on real `ServerJudge`: session 2 completes `CheckingDf`
/// for `[keep, topic/sub]`, session 1 commits `topic`, and session 2 catches `topic` during
/// `RecheckingDf` with `<= 1` lookup/step and rolls back atomically.
async fn assert_server_judge_interleaved_atomic_df_race(repository: RepositoryId) {
  seed_df_repo(repository).await;
  let req_b = request(
    &[
      ("", SECOND, b"refs/heads/keep"),
      ("", SECOND, b"refs/heads/topic/sub"),
    ],
    ATOMIC,
    empty_pack(),
  );
  let mut push_b = on_state(|state| {
    let (_, mut push_b) = started(state, repository);
    push_b.input(state, &req_b).unwrap();
    push_b.end(state).unwrap();
    push_b
  });
  step_until_df_checked(&mut push_b, 2).await;

  push_empty_ok(
    repository,
    &[("", SECOND, b"refs/heads/topic")],
    CAPABILITIES,
  )
  .await;
  let (received, max_step, _, recheck_calls) = drive_receive_pack_counting_df(&mut push_b).await;
  dropped_in_a_step(push_b);
  assert_atomic_df_refused(&received, b"refs/heads/topic");
  assert_eq!(
    on_state(|state| (
      max_step <= 1,
      recheck_calls >= 1,
      bound(state, repository, "topic"),
      bound(state, repository, "keep"),
      bound(state, repository, "topic/sub"),
    )),
    (true, true, true, false, false)
  );
}

/// Verifies non-atomic mid-decision D/F race directly against real `ServerJudge`: session 2 passes
/// `non_atomic_df_conflict` (`df_checked = true`) and yields once in `ready()`, session 1 commits
/// `refs/heads/topic`, and session 2's `ServerJudge::append` -> `check_append_df` refuses
/// `refs/heads/topic/sub` with `REFNAME_CONFLICT`.
async fn assert_server_judge_direct_non_atomic_df_race(repository: RepositoryId) {
  seed_df_repo(repository).await;
  let req_b = request(
    &[("", SECOND, b"refs/heads/topic/sub")],
    CAPABILITIES,
    empty_pack(),
  );
  let (mut push_b, mut decision, step1_done, step1_df) = on_state(|state| {
    let (_, mut push_b) = started(state, repository);
    push_b.input(state, &req_b).unwrap();
    push_b.end(state).unwrap();
    let mut decision = take_ready_deciding(state, &mut push_b);
    let df_before = super::ref_conflict_in_calls();
    let step1_done = step_direct_server_judge(state, &mut push_b, &mut decision, true);
    let step1_df = super::ref_conflict_in_calls().saturating_sub(df_before);
    (push_b, decision, step1_done, step1_df)
  });
  assert_eq!((step1_done, step1_df), (false, 1));

  // Concurrent push commits `refs/heads/topic` while `df_checked == true` on session 2.
  push_empty_ok(
    repository,
    &[("", SECOND, b"refs/heads/topic")],
    CAPABILITIES,
  )
  .await;

  let received = on_state(|state| {
    while !step_direct_server_judge(state, &mut push_b, &mut decision, false) {}
    decision.sealed.abandon(state);
    decision.deciding.received()
  });
  dropped_in_a_step(push_b);
  assert_df_refused(&received, b"refs/heads/topic");
  assert_eq!(
    on_state(|state| (
      bound(state, repository, "topic"),
      bound(state, repository, "topic/sub"),
    )),
    (true, false)
  );
}

/// Verifies real `ServerJudge` fails closed when `vcs_stores.git_ref(id)` returns `None` (store
/// unavailable/rebuilding): `namespace_revision() == 0`, `check_append_df` returns `Err`, and
/// `append_atomic` returns `Err`.
async fn assert_server_judge_fails_closed_without_git_store(repository: RepositoryId) {
  use slates_git::receive::Judge as _;
  seed_df_repo(repository).await;
  on_state(|state| {
    let (_, mut push) = started(state, repository);
    let req = request(
      &[("", SECOND, b"refs/heads/after-free")],
      CAPABILITIES,
      empty_pack(),
    );
    push.input(state, &req).unwrap();
    push.end(state).unwrap();
    let mut decision = take_ready_deciding(state, &mut push);
    crate::vcs_store::free(state, repository);

    let cmd = slates_git::receive::Command {
      old: ObjectId::null(ObjectFormat::Sha1),
      new: ObjectId::from_hex(ObjectFormat::Sha1, SECOND.as_bytes()).unwrap(),
      name: b"refs/heads/after-free".to_vec(),
    };
    let (rev, df_err, atomic_err) = {
      let super::DecidingPush {
        record,
        sealed,
        name,
        verdicts,
        admitting,
        restaging,
        preparing,
        peel_away,
        policy_away,
        making_room,
        door,
        ahead,
        non_atomic_batch,
        policy_checked,
        create_prepared,
        ..
      } = &mut *decision;
      let mut judge = super::ServerJudge {
        state,
        push: sealed,
        record,
        principal: &push.principal,
        hidden: push.session.hidden(),
        name: *name,
        hooks: verdicts,
        admitting,
        restaging,
        preparing,
        peel_away,
        policy_away,
        making_room,
        door,
        ahead,
        non_atomic_batch,
        batch_admission_cap: u64::MAX,
        policy_checked,
        create_prepared,
        last_df_clean: core::cell::RefCell::new(None),
        waits: &push.waits,
      };
      (
        judge.namespace_revision(),
        judge.check_append_df(&cmd, REFNAME_CONFLICT).is_err(),
        judge.append_atomic(Vec::new()).is_err(),
      )
    };
    decision.sealed.abandon(state);
    assert_eq!((rev, df_err, atomic_err), (0, true, true));
  });
}

/// Red-team regression (`rt-git-post4`, direct production `ServerJudge` tests):
/// verifies (a) interleaved atomic and direct non-atomic `Deciding` sessions over real
/// `ServerJudge` refuse concurrent D/F conflicts, and (b) `ServerJudge` fails closed when
/// `git_ref` returns `None`.
#[test]
fn t_rt_git_server_judge_interleaved_atomic_and_non_atomic_df_race() {
  on_stored_shard_awaited(
    ["sj-atomic-df-race", "sj-plain-df-race", "sj-no-store"],
    |[atomic_repo, plain_repo, no_store_repo]| async move {
      assert_server_judge_interleaved_atomic_df_race(atomic_repo).await;
      assert_server_judge_direct_non_atomic_df_race(plain_repo).await;
      assert_server_judge_fails_closed_without_git_store(no_store_repo).await;
    },
  );
}

/// Red-team regression (`rt-git-post4`, real `ServerJudge` non-conflicting recheck):
/// two interleaved non-conflicting `--atomic` pushes (`refs/heads/a` and `[refs/heads/b1,
/// refs/heads/b2]`) where session 2 finishes `CheckingDf`, session 1 commits `refs/heads/a`
/// (moving `namespace_revision`), and session 2 runs `RecheckingDf` (`<= 1` lookup/step, `0`
/// lookups in `append_atomic`) and still commits cleanly.
#[test]
fn t_rt_git_server_judge_interleaved_non_conflicting_atomic_rechecks_and_commits() {
  on_stored_shard_awaited(["sj-recheck-ok"], |[repository]| async move {
    seed_df_repo(repository).await;
    let req_b = request(
      &[
        ("", SECOND, b"refs/heads/b1"),
        ("", SECOND, b"refs/heads/b2"),
      ],
      ATOMIC,
      empty_pack(),
    );
    let mut push_b = on_state(|state| {
      let (_, mut push_b) = started(state, repository);
      push_b.input(state, &req_b).unwrap();
      push_b.end(state).unwrap();
      push_b
    });
    step_until_df_checked(&mut push_b, 2).await;

    push_empty_ok(repository, &[("", SECOND, b"refs/heads/a")], ATOMIC).await;
    let (received, max_step, final_step, recheck_calls) =
      drive_receive_pack_counting_df(&mut push_b).await;
    dropped_in_a_step(push_b);
    assert_eq!(
      on_state(|state| (
        reasons(&received),
        max_step <= 1,
        final_step,
        recheck_calls,
        bound(state, repository, "a"),
        bound(state, repository, "b1"),
        bound(state, repository, "b2"),
      )),
      (
        vec![b"ok".to_vec(), b"ok".to_vec()],
        true,
        0,
        2,
        true,
        true,
        true,
      )
    );
  });
}

/// Shape: files in the unborn-default atomic regression test commit.
const UNBORN_ATOMIC_FILES: usize = 3;

/// Red-team regression (`rt-git-post-claude`, §4.17.2): pushing `--atomic HEAD:refs/heads/main
/// HEAD:refs/heads/y` while `refs/heads/main` (default branch) is still unborn and
/// `refs/heads/other` already exists (both materialized and owing) succeeds without
/// `Unappended::Moved`, and materializing `main` yields the pushed tree intact.
#[test]
fn t_rt_git_atomic_unborn_default_branch_with_existing_other_branch() {
  on_stored_shard_awaited(
    ["unborn-mat", "unborn-owing"],
    |[mat_repo, owing_repo]| async move {
      let (commit, objects) = flat_commit(UNBORN_ATOMIC_FILES, "unborn-atomic", None);
      let hex = commit.to_string();
      let pack = pack_of_objects(&objects);
      for (repository, materialize_other) in [(mat_repo, true), (owing_repo, false)] {
        let first = pushed_awaited(
          repository,
          &request(&[("", &hex, b"refs/heads/other")], CAPABILITIES, &pack),
        )
        .await;
        assert_eq!(reasons(&first), [b"ok"]);
        if materialize_other {
          on_state(|state| {
            let other = state
              .db
              .partition()
              .repositories()
              .branch(repository, "other")
              .unwrap();
            crate::green_ready::made_now(state, other);
          });
        }
        let atomic = pushed_awaited(
          repository,
          &request(
            &[("", &hex, b"refs/heads/main"), ("", &hex, b"refs/heads/y")],
            ATOMIC,
            empty_pack(),
          ),
        )
        .await;
        assert_eq!(reasons(&atomic), [b"ok", b"ok"]);
        assert_eq!(
          on_state(|state| (
            bound(state, repository, "main"),
            bound(state, repository, "y"),
            files(state, repository, "main").len(),
            files(state, repository, "y").len(),
          )),
          (true, true, UNBORN_ATOMIC_FILES, UNBORN_ATOMIC_FILES)
        );
      }
    },
  );
}

/// A-921 part 2 (main 01a20182's ruling of 2026-11-25: the home healer waits the shared owner lookup within its own
/// budget). Do: on a store-backed shard, hold three objects for earlier-process attempts of repositories no shard holds
/// (nobody will claim them), then run one resolution pass within the live budget. Expect the pass over within that
/// budget, the most the lookup's own waits came back late and its longest look, each measured in the lookup
/// (`owner_location::WAIT_LATE_MOST`, `LOOK_MOST`; the lane never held past it), each hold kept, counted, and no hold
/// let go or moved. Before, the shared lookup waited its own horizon for each unclaimed attempt in turn; and then a
/// whole pace past its bound, which the test allowed as one look's pace and the timer's lateness overran (main's sets
/// of 2026-11-26: 10.08 to 10.57 ms past a 1,998 ms budget, 6 times in 4 sets;
/// `owner_location::tests::a921_a_bounded_owner_lookup_ends_within_its_bound_and_its_waits_lateness`).
#[test]
fn a_resolution_pass_over_unclaimed_attempts_ends_within_its_budget() {
  use crate::vcs_store::homes;
  use slates_cluster::homes::HomeOwner;
  let (_store, daemon) = crate::test_store::audit_daemon_of_stored(1);
  let (sent, got) = std::sync::mpsc::channel();
  crate::daemon::observe_first(&daemon, move |state| {
    let (node, process) = (state.fleet.host(), state.member_process_nonce ^ 1);
    let held: Option<Vec<slates_vcs::ContentId>> = (0u8..3)
      .map(|number| {
        let owner = HomeOwner::Attempt {
          repository: [0xE0 | number; 16],
          node,
          process,
          attempt: u64::from(number),
        };
        homes::keep_for_region(state, &[b'u', number], &[owner])
          .ok()
          .map(|(identity, _)| identity)
      })
      .collect();
    let (origin, shards) = (state.shard, state.shards.clone());
    let task = slates_rt::futures::spawn(async move {
      let Some(held) = held else {
        let _ = sent.send(Err("not held".to_owned()));
        return;
      };
      let budget = crate::fleet::live_budget();
      homes::resolve_owed();
      let began = slates_rt::futures::now_ns();
      homes::resolve_ended(origin, &shards, budget).await;
      let took = slates_rt::futures::now_ns().saturating_sub(began);
      let (late, look) = crate::state::with_state(|state| {
        let most = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
        (
          most(crate::owner_location::WAIT_LATE_MOST),
          most(crate::owner_location::LOOK_MOST),
        )
      })
      .unwrap_or_default();
      let seen = crate::state::with_state(|state| {
        let counted = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
        (
          held
            .iter()
            .map(homes::region_holds_here)
            .collect::<Vec<_>>(),
          [
            counted(homes::RESOLVED_RECORD),
            counted(homes::RESOLVED_LET_GO),
            counted(homes::RESOLVE_KEPT),
          ],
        )
      });
      let _ = sent.send(Ok((took, (budget.max_deadline_ns(), late, look), seen)));
    })
    .expect("the task");
    slates_rt::futures::detach(task).expect("detached");
  });
  let (took, (budget_ns, late, look), seen) = got.recv().expect("the pass ended").expect("held");
  let (holds, counts) = seen.expect("the shard's state");
  println!(
    "a919: a resolution pass over three unclaimed attempts took {took} ns of its {budget_ns} ns budget, its waits \
     {late} ns late, a look {look} ns"
  );
  assert!(
    took <= budget_ns.saturating_add(late).saturating_add(look),
    "the pass ended within its budget, its lookup's waits' lateness and its longest look: {took} ns of {budget_ns} \
     ns, {late} ns late, a look {look} ns"
  );
  assert_eq!(holds, vec![1, 1, 1], "every unclaimed hold kept");
  assert_eq!((counts[0], counts[1]), (0, 0), "none moved or let go");
  assert!(counts[2] >= 3, "each kept, counted: {counts:?}");
}

/// A-727 (d1a-3) (main 01a20182's ruling (u) of 2026-11-23: a hold an attempt a crash left is resolved from the homes'
/// side once its process ended, by its repository's current holder, from its records; never on a timer). Do: on a
/// store-backed shard (one node, `f = 0`: the home and the holder are this node), push stock git's `create` whole, its
/// holds settled to its records; then hold one of its objects again, and an object no record names, for an attempt of
/// the repository in an earlier process of this member; hold another object for a live attempt of this process, and one
/// for an earlier process's attempt of a repository no shard here holds; run a resolution pass. Expect: the named
/// object's hold moved to the repository's records (nothing of the attempt left), the unnamed one let go, the live
/// attempt's hold untouched (never asked), the unheld repository's hold kept and counted; each counted by its outcome.
/// Failing first: every crash-left hold stayed for the home's life.
#[test]
fn t_a727_d1a3_a_crash_left_attempts_holds_resolve_by_the_repositorys_records() {
  use crate::vcs_store::homes;
  use slates_cluster::homes::HomeOwner;
  let (_store, daemon) = crate::test_store::audit_daemon_of_stored(1);
  let (sent, got) = std::sync::mpsc::channel();
  let repository = git_repository_on(&daemon, "resolved");
  crate::daemon::observe_first(&daemon, move |_| {
    let request = chain()
      .into_iter()
      .next()
      .map(|(scenario, _)| scenario.request.to_vec())
      .expect("create");
    let task = slates_rt::futures::spawn(async move {
      let pushed = homed_drive(repository, &request).await.is_ok() && settled(1).await;
      let outcome = crate::state::with_state(|state| {
        let (node, process) = (state.fleet.host(), state.member_process_nonce ^ 1);
        let earlier = move |repository: [u8; 16], attempt| HomeOwner::Attempt {
          repository,
          node,
          process,
          attempt,
        };
        let named = homes::region_held_here().first().copied()?;
        homes::join_owner(&named, earlier(repository.bytes, 1));
        let (unnamed, _) = homes::keep_for_region(
          state,
          b"an object no record of the repository names",
          &[earlier(repository.bytes, 2)],
        )
        .ok()?;
        let live = homes::attempt_owner(state, repository.bytes).ok()?;
        let (lived, _) =
          homes::keep_for_region(state, b"an object a live attempt holds", &[live]).ok()?;
        let (orphan, _) = homes::keep_for_region(
          state,
          b"an object of a repository nobody here holds",
          &[earlier([0xEE; 16], 3)],
        )
        .ok()?;
        Some((
          (named, unnamed),
          (lived, live),
          orphan,
          (state.shard, state.shards.clone()),
        ))
      })
      .flatten();
      let Some(((named, unnamed), (lived, live), orphan, (origin, shards))) = outcome else {
        let _ = sent.send(Err("not held".to_owned()));
        return;
      };
      homes::resolve_owed();
      homes::resolve_ended(origin, &shards, crate::fleet::live_budget()).await;
      let seen = crate::state::with_state(|state| {
        let counted = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
        (
          homes::region_owners(&named),
          homes::region_holds_here(&unnamed),
          homes::region_owners(&lived),
          homes::region_holds_here(&orphan),
          [
            counted(homes::RESOLVED_RECORD),
            counted(homes::RESOLVED_LET_GO),
            counted(homes::RESOLVE_KEPT),
          ],
        )
      });
      let _ = sent.send(Ok((pushed, repository, live, seen)));
    })
    .expect("the task");
    slates_rt::futures::detach(task).expect("detached");
  });
  let (pushed, repository, live, seen) = got.recv().expect("the pass ended").expect("held");
  let (named, unnamed, lived, orphan, counts) = seen.expect("the shard's state");
  assert!(pushed, "the push answered, its holds settled");
  assert_eq!(
    named,
    vec![HomeOwner::Record {
      repository: repository.bytes
    }],
    "the named object's hold the records' alone"
  );
  assert_eq!(unnamed, 0, "the unnamed object let go");
  assert_eq!(lived, vec![live], "the live attempt's hold untouched");
  assert_eq!(orphan, 1, "the unheld repository's hold kept");
  assert_eq!(counts, [1, 1, 1], "each counted by its outcome");
}

/// Shape: the new refs one push makes in [`landing_counts_of_a_push_of_new_refs`]: several, so a step making them all is
/// told from one making one.
const NEW_REFS: usize = 5;

/// A push of [`NEW_REFS`] new refs to repository `name` on an audit shard, each a tag at one commit, its first command
/// asking `capabilities`: its reasons, what the landing counted most of the creates one step made itself, one step's
/// time, and intra-batch A-850 base hits.
fn landing_counts_of_a_push_of_new_refs(
  name: &'static str,
  capabilities: &'static [u8],
) -> (Vec<Vec<u8>>, u64, u64, u64) {
  on_stored_shard_awaited([name], move |[repository]| async move {
    let (head, objects) = flat_commit(1, "a tagged commit", None);
    let head = head.to_string();
    let refs: Vec<String> = (0..NEW_REFS).map(|at| format!("refs/tags/v{at}")).collect();
    let commands: Vec<(&str, &str, &[u8])> = refs
      .iter()
      .map(|name| ("", head.as_str(), name.as_bytes()))
      .collect();
    let received = pushed_awaited(
      repository,
      &request(&commands, capabilities, &pack_of_objects(&objects)),
    )
    .await;
    on_state(|state| {
      let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
      (
        reasons(&received),
        count(crate::repository::push::LANDING_STEP_CREATES),
        count(crate::repository::push::LANDING_STEP_NS),
        count(crate::vcs_store::INTRA_BATCH_BASES_HIT),
      )
    })
  })
}

/// Wave 12-C batched non-atomic creates (preserving A-850 via cooperative intra-batch `StagedBase`):
/// all `NEW_REFS` tags at one commit batch together in one `push_sealed` landing step, with the
/// `NEW_REFS - 1` sibling tags resolving their A-850 base to the first staged tag; with `atomic`,
/// all five land in one step too. Do: push five new tags at one commit to a fresh repository
/// without `atomic`, then again to another with `atomic`. Expect: every ref `ok` in both,
/// `NEW_REFS` creates in both landing steps, `INTRA_BATCH_BASES_HIT == NEW_REFS - 1` in the
/// batched non-atomic push, and each step's time counted.
#[test]
fn a_push_of_new_refs_counts_the_creates_its_landing_step_made_and_the_steps_time() {
  let all = u64::try_from(NEW_REFS).unwrap();
  let intra_siblings = u64::try_from(NEW_REFS - 1).unwrap();
  let (said, creates, took, intra_hits) =
    landing_counts_of_a_push_of_new_refs("landing-counts", CAPABILITIES);
  assert_eq!(said, vec![b"ok".to_vec(); NEW_REFS]);
  assert_eq!(
    (creates, took > 0, intra_hits),
    (all, true, intra_siblings),
    "all non-atomic creates batch into one landing step with NEW_REFS - 1 intra-batch A-850 base hits, timed"
  );
  let (said, creates, took, _) = landing_counts_of_a_push_of_new_refs("landing-atomic", ATOMIC);
  assert_eq!(said, vec![b"ok".to_vec(); NEW_REFS]);
  assert_eq!((creates, took > 0), (all, true), "all in one step, timed");
}

/// Main 01a20182's ruling of 2026-11-28 07:38, replacing (b) of 2026-11-25 (a git reader held no pin, so a let-go
/// between its bring-back and its read cost it a second fetch, which git/git v2.0.0's clone met without end): a git
/// reader holds what it brought back until it has read it (`read_through::Reading`). Do: push the same line of
/// [`PACED_HISTORY`] commits to two repositories (one pack, the same windows) and let its windows go by hand; derive
/// the first as a fetch's request does (`git_derive::derive_for_read`), its windows let go again as it ends; then
/// derive the second with the window its first bring-back puts back let go once more before the derivation's next turn
/// reads it (`vcs_share::read_backs::FORCE_LET_GO_AFTER_BRING_BACK`). Expect: each derivation derives its one version;
/// the forced let-go passed over the window pinned for its read, so the second brought back as many windows as the
/// first; and once both end, none of the pack's windows held. Red before, the pin removed: the second brought one
/// window back once more than the first.
#[test]
fn a_derivation_keeps_a_window_it_brought_back_from_a_let_go_until_its_read() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let (plain, forced) = (
    git_repository_on(&daemon, "derive-plain"),
    git_repository_on(&daemon, "derive-forced"),
  );
  paced_line_pushed_on(&daemon, plain);
  let pack = paced_line_pushed_on(&daemon, forced);
  let windows = crate::daemon::observe_first(&daemon, move |state| let_go_by_hand(state, &pack));
  let counts = |daemon: &crate::Daemon| {
    crate::daemon::observe_first(daemon, |state| {
      (brought_back_count(state), derive_counts(state).1)
    })
  };
  let before = counts(&daemon);
  derived_for_read(&daemon, plain);
  let between = counts(&daemon);
  let held_between = crate::daemon::observe_first(&daemon, {
    let windows = windows.clone();
    move |state| held_of(state, &windows)
  });
  crate::daemon::observe_first(&daemon, |_| {
    crate::vcs_share::read_backs::FORCE_LET_GO_AFTER_BRING_BACK.with(|force| force.set(true));
  });
  derived_for_read(&daemon, forced);
  let after = counts(&daemon);
  let held_after = crate::daemon::observe_first(&daemon, move |state| held_of(state, &windows));
  daemon.stop();
  let (plain_brought, forced_brought) = (between.0 - before.0, after.0 - between.0);
  assert_eq!(
    (between.1 - before.1, after.1 - between.1),
    (1, 1),
    "each derivation derived its version"
  );
  assert!(
    plain_brought > 0,
    "the plain derivation brought windows back"
  );
  assert_eq!(
    forced_brought, plain_brought,
    "the forced let-go passed over the window pinned for its read"
  );
  assert_eq!(
    (held_between, held_after),
    (0, 0),
    "the windows let go again"
  );
}

/// `green`'s id in a refusal's words: its bytes in lower-case hex.
fn hex_of(green: slates_db::catalog::VolumeId) -> String {
  green
    .bytes
    .iter()
    .map(|byte| format!("{byte:02x}"))
    .collect()
}

/// Asserts that `received` refused its one command naming `words` on band 2, never "holds files no commit names".
fn assert_refused_naming(received: &Received, words: &str) {
  assert_eq!(reasons(received), [b"failed to update ref".to_vec()]);
  assert_first_line_names(received, words.as_bytes());
  assert!(
    !received.outcomes.iter().any(|outcome| matches!(
      outcome,
      Outcome::Ng(Declined { message: Some(line), .. })
        if line.windows(NO_COMMIT_NAMES.len()).any(|seen| seen == NO_COMMIT_NAMES)
    )),
    "the old false reason"
  );
}

/// The words of the reason A-927 retired for a default green this node could not read.
const NO_COMMIT_NAMES: &[u8] = b"holds files no commit names";

/// A-927 (main's ruling of 2026-11-25; the a894 loop, docs/design/amendments/A-927): a successor that gave a
/// repository's root green up answered the first push's create "the default branch holds files no commit names", which
/// it did not know. Do: make a git repository; record its default green not recovered, as a takeover that gave it up
/// records it; push `main`'s create. Expect: the create refused naming the green and its cause's kind on band 2,
/// never "holds files no commit names" (before, it landed on the green this node had not recovered).
#[test]
fn t_a927_a_create_on_a_default_green_not_recovered_is_refused_naming_it() {
  let asked = ("given-up", VcsTool::Git, WireFormat::Sha1, "main");
  let (received, green) = on_stored_shard_made_awaited(asked, |(repository, green)| async move {
    let cause = slates_ipc::protocol::RecoveryCause::TakeoverIncomplete {
      waited_on: "inputs".to_owned(),
    };
    on_state(|state| state.unrecovered.insert(green, cause));
    (
      pushed_awaited(repository, chain()[0].0.request).await,
      green,
    )
  });
  let words = format!(
    "the default branch's green {} is not recovered here (TakeoverIncomplete)",
    hex_of(green)
  );
  assert_refused_naming(&received, &words);
}

/// A-927: a successor still materializing an adopted repository holds its record before its root green's engine. Do:
/// make a git repository; take its default green's engine out of its lineage; push `main`'s create; put it back.
/// Expect: the create refused naming the green as not made here yet, to retry, on band 2, never "holds files no commit
/// names".
#[test]
fn t_a927_a_create_on_a_default_green_not_made_here_is_refused_to_retry() {
  let asked = ("unmade", VcsTool::Git, WireFormat::Sha1, "main");
  let (received, green) = on_stored_shard_made_awaited(asked, |(repository, green)| async move {
    let engine = on_state(|state| state.greens.take_any(&green).expect("the green was made"));
    let received = pushed_awaited(repository, chain()[0].0.request).await;
    on_state(|state| state.greens.put_back_any(&green, engine));
    (received, green)
  });
  let words = format!(
    "the default branch's green {} is not made here yet; retry",
    hex_of(green)
  );
  assert_refused_naming(&received, &words);
}

/// Builds a two-commit chain `c0 -> c1` (`f00.txt` and `f01.txt`), returning `((c0, pack_0), (c1, pack_1))`.
fn two_commit_packs() -> ((ObjectId, Vec<u8>), (ObjectId, Vec<u8>)) {
  use slates_git::object_name::{Kind, name_of};
  let blob_0 = b"pool room commit zero\n".to_vec();
  let blob_0_id = name_of(ObjectFormat::Sha1, Kind::Blob, &blob_0).unwrap();
  let mut tree_0 = b"100644 f00.txt\0".to_vec();
  tree_0.extend_from_slice(blob_0_id.as_bytes());
  let tree_0_id = name_of(ObjectFormat::Sha1, Kind::Tree, &tree_0).unwrap();
  let commit_0 = format!(
    "tree {tree_0_id}\nauthor A <a@example.com> 1700000000 +0000\n\
     committer A <a@example.com> 1700000000 +0000\n\nc0\n"
  )
  .into_bytes();
  let c0 = name_of(ObjectFormat::Sha1, Kind::Commit, &commit_0).unwrap();
  let pack_0 = pack_of_objects(&[
    (Kind::Commit, commit_0),
    (Kind::Tree, tree_0),
    (Kind::Blob, blob_0),
  ]);

  let blob_1 = b"pool room commit one\n".to_vec();
  let blob_1_id = name_of(ObjectFormat::Sha1, Kind::Blob, &blob_1).unwrap();
  let mut tree_1 = b"100644 f00.txt\0".to_vec();
  tree_1.extend_from_slice(blob_0_id.as_bytes());
  tree_1.extend_from_slice(b"100644 f01.txt\0");
  tree_1.extend_from_slice(blob_1_id.as_bytes());
  let tree_1_id = name_of(ObjectFormat::Sha1, Kind::Tree, &tree_1).unwrap();
  let commit_1 = format!(
    "tree {tree_1_id}\nparent {c0}\nauthor A <a@example.com> 1700000001 +0000\n\
     committer A <a@example.com> 1700000001 +0000\n\nc1\n"
  )
  .into_bytes();
  let c1 = name_of(ObjectFormat::Sha1, Kind::Commit, &commit_1).unwrap();
  let pack_1 = pack_of_objects(&[
    (Kind::Commit, commit_1),
    (Kind::Tree, tree_1),
    (Kind::Blob, blob_1),
  ]);
  ((c0, pack_0), (c1, pack_1))
}

/// A-943 (`rt-git-waiting`, §4.17.2): `ServerJudge::built_turn` and `ServerJudge::verdict` must
/// compute `vcs_store::admittable_room(state)` OUTSIDE `with_room` so claimable shared-pool
/// extents stay visible once the shard's local arena fills. Expect: with local arena budget
/// charged to 0 (`with_room` sees 0 while `admittable_room` > 0), fast-forwarding materialized
/// `main` from `c0` to `c1` succeeds `ok` instead of declining `push past its room`.
#[test]
fn t_rt_git_push_sees_pool_admittable_room_when_local_arena_full() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  crate::test_store::keep_landed(&daemon);
  let repository = git_repository_on(&daemon, "pool-room");
  let ((c0, pack_0), (c1, pack_1)) = two_commit_packs();
  let rec_0 = pushed_on(
    &daemon,
    repository,
    &request(
      &[("", &c0.to_string(), b"refs/heads/main")],
      CAPABILITIES,
      &pack_0,
    ),
  );
  let rec_1 = pushed_on(
    &daemon,
    repository,
    &request(
      &[("", &c1.to_string(), b"refs/heads/staging")],
      CAPABILITIES,
      &pack_1,
    ),
  );
  assert_eq!(
    (reasons(&rec_0), reasons(&rec_1)),
    (vec![b"ok".to_vec()], vec![b"ok".to_vec()])
  );

  crate::daemon::observe_first(&daemon, move |state| {
    let main_green = state
      .db
      .partition()
      .repositories()
      .branch(repository, "main")
      .expect("main green");
    crate::green_ready::made_now(state, main_green);
    let (_, mut ff_push) = started(state, repository);
    let ff_req = request(
      &[(&c0.to_string(), &c1.to_string(), b"refs/heads/main")],
      CAPABILITIES,
      empty_pack(),
    );
    ff_push.input(state, &ff_req).unwrap();
    ff_push.end(state).unwrap();
    let mut decision = take_ready_deciding(state, &mut ff_push);

    let local_room = state.store.budget.admittable();
    state
      .store
      .budget
      .charge_retention(local_room)
      .expect("fill local arena extent");
    let inside_with_room = super::with_room(state, |inner| inner.store.admittable());
    let outside_with_room = crate::vcs_store::admittable_room(state).bytes();
    while !step_direct_server_judge(state, &mut ff_push, &mut decision, false) {}
    decision.flush_non_atomic(
      state,
      (&ff_push.principal, ff_push.session.hidden(), &ff_push.waits),
      &mut ff_push.admission,
    );
    decision.sealed.abandon(state);
    state.store.budget.credit_retention(local_room);
    let received = decision.deciding.received();
    assert_eq!(
      (
        inside_with_room,
        outside_with_room > 0,
        reasons(&received),
        files(state, repository, "main").len(),
      ),
      (0, true, vec![b"ok".to_vec()], 2)
    );
  });
  daemon.stop();
}

/// Evicts every window of `pack_id` (`len` bytes) in `state`'s content store, returning its raw
/// bytes so a test can bring windows back cleanly in pure RAM.
fn evict_stored_pack(
  state: &mut ShardState,
  repository: RepositoryId,
  pack_id: slates_vcs::ContentId,
  len: u64,
) -> Vec<u8> {
  crate::vcs_store::within_budget(state, 0, |stores| {
    let (content, store) = stores.git(repository).expect("git store");
    let bytes = content.object_bytes(&pack_id, len).expect("pack bytes");
    let window_len = content.window();
    for window in bytes.chunks(window_len).map(slates_vcs::ContentId::of) {
      assert!(content.mark_landed(&window));
      content.let_go_landed(&window, None).unwrap();
    }
    store.repository.let_go_recent(content);
    bytes
  })
}

/// Restores `waited`'s window from `bytes` back into `state`'s content store.
fn restore_stored_pack_window(
  state: &mut ShardState,
  bytes: &[u8],
  waited: slates_git::store::packed::Waited,
) {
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

/// A-943 (`rt-git-waiting`, §4.17.2): proves `ServerJudge::admitted` wraps `policy_check` in
/// `Repository::reading_quietly`, so checking a policy against a commit in an away pack window
/// never leaks a wait onto shared `Repository::waiting`.
#[test]
fn t_rt_git_push_admitted_does_not_leak_shared_waiting() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  crate::test_store::keep_landed(&daemon);
  let repository = git_repository_on(&daemon, "admitted-quiet");
  let ((c0, pack_0), _) = two_commit_packs();
  let rec_seed = pushed_on(
    &daemon,
    repository,
    &request(
      &[("", &c0.to_string(), b"refs/heads/staging")],
      CAPABILITIES,
      &pack_0,
    ),
  );
  assert_eq!(reasons(&rec_seed), vec![b"ok".to_vec()]);

  crate::daemon::observe_first(&daemon, move |state| {
    set_policy(
      state,
      "admitted-quiet",
      0,
      (
        vec![deny(PolicyRight::UnsignedCommit, "refs/heads/main")],
        Vec::new(),
      ),
    );
    let (pack_id, pack_len) = state
      .vcs_stores
      .git_ref(repository)
      .and_then(|(_, store)| store.repository.packs().next())
      .expect("seeded pack");
    let _saved = evict_stored_pack(state, repository, pack_id, pack_len);

    let (_, mut push) = started(state, repository);
    let req = request(
      &[("", &c0.to_string(), b"refs/heads/main")],
      CAPABILITIES,
      empty_pack(),
    );
    push.input(state, &req).unwrap();
    push.end(state).unwrap();
    let mut decision = take_ready_deciding(state, &mut push);
    let command = slates_git::receive::Command {
      old: zero(),
      new: c0,
      name: b"refs/heads/main".to_vec(),
    };
    let result = {
      let super::DecidingPush {
        record,
        sealed,
        name,
        verdicts,
        admitting,
        restaging,
        preparing,
        peel_away,
        policy_away,
        making_room,
        door,
        ahead,
        non_atomic_batch,
        policy_checked,
        create_prepared,
        ..
      } = &mut *decision;
      let mut judge = super::ServerJudge {
        state,
        push: sealed,
        record,
        principal: &push.principal,
        hidden: push.session.hidden(),
        name: *name,
        hooks: verdicts,
        admitting,
        restaging,
        preparing,
        peel_away,
        policy_away,
        making_room,
        door,
        ahead,
        non_atomic_batch,
        batch_admission_cap: u64::MAX,
        policy_checked,
        create_prepared,
        last_df_clean: core::cell::RefCell::new(None),
        waits: &push.waits,
      };
      judge.admitted(&command)
    };
    let leaked = state
      .vcs_stores
      .git_ref(repository)
      .and_then(|(_, store)| store.repository.peek_waiting());
    decision.sealed.abandon(state);
    assert!(result.is_err(), "away commit fails policy check");
    assert_eq!(
      leaked, None,
      "ServerJudge::admitted must never leak wait onto shared Repository::waiting"
    );
  });
  daemon.stop();
}

/// Seals `req` into a `DecidingPush` without homing or deciding it yet, then marks its stored
/// pack landed so its windows can be evicted to exercise `SealedPush::restage_turn`.
fn seal_push_for_restage(
  state: &mut ShardState,
  repository: RepositoryId,
  req: &[u8],
) -> (ReceivePack, Box<super::DecidingPush>) {
  let (_, mut push) = started(state, repository);
  push.input(state, req).unwrap();
  push.end(state).unwrap();
  let quantum = state.config.step_quantum_ns();
  while !push.check_turn(state, quantum).unwrap() {}
  let mut sink = Vec::new();
  let super::Begun::Sealing(mut sealing) = push.begin(state, false, &mut sink).unwrap() else {
    panic!("expected Sealing from begin");
  };
  let mut decision = loop {
    match push.seal_turn(state, *sealing, quantum).unwrap() {
      super::Sealed::Turned => {
        let super::AnswerState::Sealing(next) =
          core::mem::replace(&mut push.answer, super::AnswerState::Done)
        else {
          panic!("expected Sealing after Turned");
        };
        sealing = next;
      }
      super::Sealed::Deciding(decision) => break decision,
      other => panic!(
        "unexpected seal outcome: {:?}",
        core::mem::discriminant(&other)
      ),
    }
  };
  decision.sealed.landed_as(state, 1);
  (push, decision)
}

/// A-943 (`rt-git-waiting`, §4.17.2): proves `SealedPush::restage_turn` (1) clears any stale
/// shared `Repository::waiting`, (2) captures a let-go pack window hit into the push's own `waits`
/// slot and returns `false` without stranding shared `Repository::waiting`, (3) stops cleanly
/// (`true`, no wait noted) on a repeated identical let-go via `restage_seen` (`WaitOnce`), and
/// (4) completes restaging once the window is brought back.
#[test]
fn t_rt_git_push_restage_turn_notes_letgo_wait_and_respects_wait_once() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  crate::test_store::keep_landed(&daemon);
  let repository = git_repository_on(&daemon, "restage-wait");
  let (req_0, _c0) = create_of_file(b"restage overtaking push\n".to_vec());
  let (req_1, _c1) = create_of_file(b"restage overtaken push\n".to_vec());

  crate::test_store::run_on_first(
    &daemon,
    move || async move {
      let (push_1, mut decision) =
        on_state(|state| seal_push_for_restage(state, repository, &req_1));
      let rec_0 = pushed_awaited(repository, &req_0).await;
      assert_eq!(reasons(&rec_0), vec![b"ok".to_vec()]);

      on_state(|state| {
        let (pack_id, pack_len) = decision
          .sealed
          .quarantine()
          .stored_pack()
          .expect("push_1 stored pack");
        let needs_before = state
          .vcs_stores
          .git_ref(repository)
          .is_some_and(|(_, store)| store.repository.needs_stage(decision.sealed.quarantine()));
        assert!(
          needs_before,
          "non-vacuity: overtaking push makes push_1 need restaging"
        );
        let saved = evict_stored_pack(state, repository, pack_id, pack_len);
        let stale = slates_git::store::packed::Waited {
          pack: slates_vcs::ContentId::of(b"stale-restage-wait"),
          len: 64,
          offset: 8,
        };
        state
          .vcs_stores
          .git_ref(repository)
          .expect("git store")
          .1
          .repository
          .wait_for(stale);

        let first =
          decision
            .sealed
            .restage_turn(state, (&mut decision.restaging, u64::MAX), &push_1.waits);
        let first_wait = push_1.waits.take();
        let leaked_first = state
          .vcs_stores
          .git_ref(repository)
          .and_then(|(_, store)| store.repository.peek_waiting());

        let second =
          decision
            .sealed
            .restage_turn(state, (&mut decision.restaging, u64::MAX), &push_1.waits);
        let second_wait = push_1.waits.take();
        let leaked_second = state
          .vcs_stores
          .git_ref(repository)
          .and_then(|(_, store)| store.repository.peek_waiting());

        let waited = first_wait.expect("first restage_turn notes away pack wait");
        assert_eq!(waited.pack, pack_id);
        restore_stored_pack_window(state, &saved, waited);
        let recovered =
          decision
            .sealed
            .restage_turn(state, (&mut decision.restaging, u64::MAX), &push_1.waits);
        let needs_after = state
          .vcs_stores
          .git_ref(repository)
          .is_some_and(|(_, store)| store.repository.needs_stage(decision.sealed.quarantine()));
        let leaked_third = state
          .vcs_stores
          .git_ref(repository)
          .and_then(|(_, store)| store.repository.peek_waiting());
        decision.sealed.abandon(state);

        assert_eq!(
          (
            first,
            leaked_first,
            second,
            second_wait,
            leaked_second,
            recovered,
            needs_after,
            leaked_third,
          ),
          (false, None, true, None, None, true, false, None)
        );
      });
      dropped_in_a_step(push_1);
    },
    HISTORY_PATIENCE,
  );
  daemon.stop();
}

/// Shape: shard count for multi-shard S5 overlapped-homing and partial-failure tests.
const S5_TEST_SHARDS: u16 = 4;

/// Sums counter `name` across all `shards` partitions of `daemon`.
fn sum_daemon_counter(daemon: &crate::Daemon, shards: u16, name: &'static str) -> u64 {
  let mut total = 0u64;
  for shard in 0..usize::from(shards) {
    total += crate::daemon::observe_at(daemon, shard, move |state| {
      state.refusals.get(name).copied().unwrap_or(0)
    });
  }
  total
}

/// Sums `ContentStore::counters().prehashed_object_puts` across all `shards` partitions of `daemon`.
fn sum_daemon_prehashed_puts(daemon: &crate::Daemon, shards: u16) -> u64 {
  let mut total = 0u64;
  for shard in 0..usize::from(shards) {
    total += crate::daemon::observe_at(daemon, shard, |state| {
      state
        .vcs_stores
        .content()
        .map_or(0, |content| content.counters().prehashed_object_puts)
    });
  }
  total
}

/// Counts all region-held identities across all `shards` partitions of `daemon`.
fn total_region_held(daemon: &crate::Daemon, shards: u16) -> usize {
  let mut total = 0usize;
  for shard in 0..usize::from(shards) {
    total += crate::daemon::observe_at(daemon, shard, |_| {
      crate::vcs_store::homes::region_held_here().len()
    });
  }
  total
}

/// Carries one `Carry` while injecting a partial failure into `Carry::HomePair` (`fail_names`: fail
/// `Names` and home `Pack`; `!fail_names`: home `Names` and fail `Pack`) and counting any `Land`
/// requests.
async fn partial_pair_carry(
  asked: crate::git_push::Carry,
  fail_names: bool,
  land_asks: &mut u64,
) -> Result<crate::git_push::Carried, String> {
  use crate::state::with_state;
  match asked {
    crate::git_push::Carry::Land(_) => {
      *land_asks += 1;
      Err("Land must never run after partial homing failure".to_owned())
    }
    crate::git_push::Carry::HomePair { names, pack, owner } => {
      let (origin, shards) =
        with_state(|state| (state.shard, state.shards.clone())).ok_or("no state")?;
      let budget = crate::fleet::homing_budget();
      let failed = |source: crate::vcs_store::homes::HomeSource| crate::vcs_store::homes::Homed {
        outcome: Err(crate::vcs_store::homes::HomeRefused::Unanswered),
        bytes: source.into_given_back(),
      };
      let (homed_names, homed_pack) = if fail_names {
        let ok_pack =
          crate::vcs_store::homes::home_in_region(origin, &shards, (pack, owner), budget).await;
        (failed(names), ok_pack)
      } else {
        let ok_names =
          crate::vcs_store::homes::home_in_region(origin, &shards, (names, owner), budget).await;
        (ok_names, failed(pack))
      };
      Ok(crate::git_push::Carried::HomedPair {
        names: homed_names,
        pack: homed_pack,
        tickets: crate::git_push::PairTickets::default(),
      })
    }
    other => {
      let (origin, shards) =
        with_state(|state| (state.shard, state.shards.clone())).ok_or("no state")?;
      Ok(crate::git_push::carry(origin, &shards, other).await)
    }
  }
}

/// Drives a git push with a partial homing failure injected into `Carry::HomePair`; returns
/// `(push_outcome, land_asks)`.
async fn partial_pair_drive(
  repository: RepositoryId,
  request: &[u8],
  fail_names: bool,
) -> (Result<Vec<u8>, String>, u64) {
  use crate::state::with_state;
  let mut land_asks = 0u64;
  let started = with_state(|state| {
    ReceivePack::start(
      state,
      (&owner(), repository),
      false,
      &mut Vec::new(),
      Unpresented,
    )
  });
  let mut push = match started {
    Some(Ok(push)) => push,
    Some(Err(failed)) => return (Err(format!("{failed:?}")), land_asks),
    None => return (Err("no state".to_owned()), land_asks),
  };
  if let Some(Err(failed)) = with_state(|state| push.input(state, request)) {
    return (Err(format!("{failed:?}")), land_asks);
  }
  if let Some(Err(failed)) = with_state(|state| push.end(state)) {
    return (Err(format!("{failed:?}")), land_asks);
  }
  let mut answer = Vec::new();
  loop {
    let step = match with_state(|state| push.answer_step(state, &mut answer)) {
      Some(Ok(step)) => step,
      Some(Err(failed)) => return (Err(format!("{failed:?}")), land_asks),
      None => return (Err("no state".to_owned()), land_asks),
    };
    match step {
      Answering::Answered(_) => return (Ok(answer), land_asks),
      Answering::Turned => {
        slates_rt::futures::yield_now().await;
        let Some(asked) = push.take_homing() else {
          continue;
        };
        let carried = match partial_pair_carry(asked, fail_names, &mut land_asks).await {
          Ok(carried) => carried,
          Err(err) => return (Err(err), land_asks),
        };
        let _ = with_state(|state| push.homed(state, carried));
      }
      #[cfg(unix)]
      step @ Answering::Hook(_) => return (Err(format!("unexpected hook: {step:?}")), land_asks),
    }
  }
}

/// Observable results of one S5d partial-failure scenario.
struct PartialCaseResult {
  outcome: Result<Vec<u8>, String>,
  land_asks: u64,
  settled_ok: bool,
  records: usize,
  before_store: (usize, u64),
  after_store: (usize, u64),
  unanswered: u64,
}

/// Runs one S5d partial-failure scenario (`fail_names` selects which half fails) on `daemon`.
fn run_s5d_partial_case(
  daemon: &crate::Daemon,
  repository: RepositoryId,
  request: Vec<u8>,
  fail_names: bool,
  target_settles: u64,
) -> PartialCaseResult {
  let (sent, got) = std::sync::mpsc::sync_channel(1);
  crate::daemon::observe_first(daemon, move |state| {
    let before_store = state
      .vcs_stores
      .content()
      .map_or((0, 0), |c| (c.len(), c.charged()));
    let task = slates_rt::futures::spawn(async move {
      let (outcome, land_asks) = partial_pair_drive(repository, &request, fail_names).await;
      let settled_ok = settled(target_settles).await;
      let (records, after_store, unanswered) = crate::state::with_state(|state| {
        let records = crate::vcs_store::tests::records(state, repository).len();
        let after = state
          .vcs_stores
          .content()
          .map_or((0, 0), |c| (c.len(), c.charged()));
        let unanswered = state
          .refusals
          .get(crate::vcs_store::homes::SETTLE_UNANSWERED)
          .copied()
          .unwrap_or(0);
        (records, after, unanswered)
      })
      .unwrap();
      let _ = sent.send(PartialCaseResult {
        outcome,
        land_asks,
        settled_ok,
        records,
        before_store,
        after_store,
        unanswered,
      });
    })
    .expect("partial failure task");
    slates_rt::futures::detach(task).expect("detached");
  });
  got.recv().expect("partial failure completed")
}

/// S5c1, S5c2 & S5d: Do: on a 4-shard store-backed daemon, drive stock git's `create` push through
/// the edge homing path (`homed_drive`). Expect: push succeeds with byte-exact ref update,
/// `OVERLAPPED_HOME_PAIRS == 1`, `PUSH_LANDED == 1`, `ZERO_CLONE_HOMED_BYTES > 0`,
/// `LOCAL_ORIGIN_PREHASHED_HOMES >= 2`, and `prehashed_object_puts >= 2`.
#[test]
fn s5c_s5d_git_push_overlaps_prehashed_homing_before_land_and_moves_all_counters() {
  let (_store, daemon) = crate::test_store::audit_daemon_of_stored(S5_TEST_SHARDS);
  let repository = git_repository_on(&daemon, "s5-overlap");
  let request = chain()
    .into_iter()
    .next()
    .map(|(scenario, _)| scenario.request.to_vec())
    .expect("create");
  let (sent, got) = std::sync::mpsc::sync_channel(1);
  crate::daemon::observe_first(&daemon, move |_| {
    let task = slates_rt::futures::spawn(async move {
      let outcome = homed_drive(repository, &request).await;
      let records =
        crate::state::with_state(|state| crate::vcs_store::tests::records(state, repository).len());
      let _ = sent.send((outcome.is_ok(), records));
    })
    .expect("push task");
    slates_rt::futures::detach(task).expect("detached");
  });
  let (ok, records) = got.recv().expect("push finished");
  let overlapped = sum_daemon_counter(&daemon, S5_TEST_SHARDS, super::OVERLAPPED_HOME_PAIRS);
  let landed = sum_daemon_counter(&daemon, S5_TEST_SHARDS, super::PUSH_LANDED);
  let zero_clone = sum_daemon_counter(
    &daemon,
    S5_TEST_SHARDS,
    crate::vcs_store::homes::ZERO_CLONE_HOMED_BYTES,
  );
  let prehashed_homes = sum_daemon_counter(
    &daemon,
    S5_TEST_SHARDS,
    crate::vcs_store::homes::LOCAL_ORIGIN_PREHASHED_HOMES,
  );
  let prehashed_puts = sum_daemon_prehashed_puts(&daemon, S5_TEST_SHARDS);
  daemon.stop();

  assert!(ok, "overlapped pre-hashed git push must succeed");
  assert_eq!(records, Some(1), "one durable record committed");
  assert_eq!(overlapped, 1, "OVERLAPPED_HOME_PAIRS must move");
  assert_eq!(landed, 1, "PUSH_LANDED must move strictly after pair");
  assert!(zero_clone > 0, "ZERO_CLONE_HOMED_BYTES must move");
  assert!(
    prehashed_homes >= 2,
    "LOCAL_ORIGIN_PREHASHED_HOMES must count both Names and Pack: {prehashed_homes}"
  );
  assert!(
    prehashed_puts >= 2,
    "prehashed_object_puts must count pre-hashed puts: {prehashed_puts}"
  );
}

/// Asserts that one S5d partial-failure run refused `HomedShort`, never requested `Land`, wrote
/// zero records, settled cleanly with zero region holds, and leaked zero content-store holds.
fn assert_s5d_partial_case(result: &PartialCaseResult, region_held: usize, label: &str) {
  assert_eq!(
    result.outcome,
    Err("Unlanded(HomedShort)".to_owned()),
    "{label}"
  );
  assert_eq!(result.land_asks, 0, "Land must never run: {label}");
  assert_eq!(result.records, 0, "no register records written: {label}");
  assert!(result.settled_ok, "failure settle completed: {label}");
  assert_eq!(result.unanswered, 0, "every home answered release: {label}");
  assert_eq!(region_held, 0, "zero leaked region holds: {label}");
  assert_eq!(
    result.after_store, result.before_store,
    "zero leaked content-store holds: {label}"
  );
}

/// S5d partial-failure gate: Do: on a 4-shard store-backed daemon, drive a git push twice with
/// opposite halves of `Home(Names) || Home(Pack)` failing (`Names` OK + `Pack` fail, then `Names`
/// fail + `Pack` OK). Expect: in BOTH cases the push is refused `Unlanded(HomedShort)`, `Land` is
/// NEVER requested (`land_asks == 0`, `PUSH_LANDED == 0`), 0 records commit, every region hold
/// settles to empty across all 4 shards, and origin `ContentStore` count and charged bytes return
/// to their pre-push baseline (zero leaks).
#[test]
fn s5d_partial_homing_failure_never_runs_land_and_leaks_zero_holds() {
  let (_store, daemon) = crate::test_store::audit_daemon_of_stored(S5_TEST_SHARDS);
  let repo_pack_fail = git_repository_on(&daemon, "s5-pack-fail");
  let repo_names_fail = git_repository_on(&daemon, "s5-names-fail");
  let request = chain()
    .into_iter()
    .next()
    .map(|(scenario, _)| scenario.request.to_vec())
    .expect("create");

  let pack_fail = run_s5d_partial_case(&daemon, repo_pack_fail, request.clone(), false, 1);
  let held_after_a = total_region_held(&daemon, S5_TEST_SHARDS);

  let names_fail = run_s5d_partial_case(&daemon, repo_names_fail, request, true, 2);
  let held_after_b = total_region_held(&daemon, S5_TEST_SHARDS);
  let total_landed = sum_daemon_counter(&daemon, S5_TEST_SHARDS, super::PUSH_LANDED);
  daemon.stop();

  assert_s5d_partial_case(&pack_fail, held_after_a, "Pack fails / Names OK");
  assert_s5d_partial_case(&names_fail, held_after_b, "Names fails / Pack OK");
  assert_eq!(total_landed, 0, "no changeset landed on partial failure");
}

/// Verifies `compute_pipeline_window`, `compute_credit_batch_target`, and `compute_group_bytes`
/// under ample admission and overshoot trimming.
fn assert_pipeline_window_ample_and_overshoot() {
  // 5-shard Apple M5 Max profile: ~5 GB/s BLAKE3 (rate_batch ~250 MB), 256 KiB window, 2 GiB admission.
  let window_bytes = 256 * 1024;
  let rate_batch = 250_000_000;
  let quantum_group = 1_250_000;
  let shards = 5;
  let admission = 2 * 1024 * 1024 * 1024;

  let single_window = super::compute_pipeline_window(rate_batch, shards, window_bytes, admission);
  assert_eq!(single_window, rate_batch);
  let first_batch =
    super::compute_credit_batch_target(single_window, quantum_group, shards, 0, window_bytes);
  assert_eq!(first_batch, quantum_group * shards * 3);
  assert!(
    first_batch.saturating_mul(super::pipeline_total_buffers(shards)) <= single_window,
    "all primary + shadow + pending buffers must fit inside single_window"
  );
  assert_eq!(
    super::compute_group_bytes(quantum_group, single_window, shards),
    quantum_group
  );

  // Overshoot trim: if prior primary + shadow bytes consume most of single_window, the next batch
  // trims to remaining headroom so total retained bytes stay <= 1x single_window.
  let overshot = single_window - 5_000_000;
  let trimmed = super::compute_credit_batch_target(
    single_window,
    quantum_group,
    shards,
    overshot,
    window_bytes,
  );
  assert_eq!(overshot + trimmed, single_window);
}

/// Verifies the small-rate shard floor and tight-admission caps on `compute_pipeline_window`,
/// `compute_credit_batch_target`, and `compute_group_bytes`.
fn assert_pipeline_window_floor_and_tight_admission() {
  let window_bytes = 256 * 1024;
  let rate_batch = 250_000_000;
  let quantum_group = 1_250_000;
  let shards = 5;
  let admission = 2 * 1024 * 1024 * 1024;

  // Small rate floor: rate_batch below window_bytes * shards floors at one window per shard.
  let floored = super::compute_pipeline_window(64 * 1024, shards, window_bytes, admission);
  assert_eq!(floored, window_bytes * shards);

  // Tight admission: single_window respects admission / 2, batch target fits all primary + shadow
  // + pending buffers inside tight_window, and group_bytes clamps to single_window / (2 * shards).
  let tight_window = super::compute_pipeline_window(rate_batch, 4, 4096, 64 * 1024);
  assert_eq!(tight_window, 32 * 1024);
  let tight_batch = super::compute_credit_batch_target(tight_window, 4096, 4, 0, 4096);
  assert!(tight_batch.saturating_mul(super::pipeline_total_buffers(4)) <= tight_window);
  assert_eq!(
    super::compute_group_bytes(quantum_group, tight_window, 4),
    4096
  );
}

/// Verifies `ReceivePack::dispatch_meta` on a live multi-shard daemon matches the derived
/// `window_budget` and `group_bytes` formulas.
fn assert_live_dispatch_meta_formulas() {
  let (_store, daemon) = crate::test_store::audit_daemon_of_stored(S5_TEST_SHARDS);
  let repository = git_repository_on(&daemon, "w3-meta");
  let (live_window, expected_window, live_group, expected_group) =
    crate::daemon::observe_first(&daemon, move |state| {
      let push = ReceivePack::start(
        state,
        (&owner(), repository),
        false,
        &mut Vec::new(),
        Unpresented,
      )
      .expect("started");
      let meta = push.dispatch_meta(state);
      let shard_count = u64::try_from(state.shards.len().max(1)).unwrap_or(1);
      let ceiling_ns = slates_rt::futures::step_ceiling_ns().unwrap_or(meta.quantum_ns);
      let expected_rate = state.config.archive_slice_bytes_within(ceiling_ns);
      let expected_win = expected_rate
        .max(meta.window_bytes.saturating_mul(shard_count))
        .min((push.admission.left() / 2).max(meta.window_bytes));
      let per_shard_half = (expected_win / (2 * shard_count)).max(1);
      let expected_grp = state
        .config
        .archive_slice_bytes_within(crate::config::STEP_QUANTUM_CEILING_NS)
        .min(per_shard_half)
        .max(1);
      (
        meta.window_budget,
        expected_win,
        meta.group_bytes,
        expected_grp,
      )
    });
  daemon.stop();
  assert_eq!(live_window, expected_window);
  assert_eq!(live_group, expected_group);
  assert!(live_window > 0);
}

/// Wave-3 RSS budget-split & group-sizing gate:
/// 1. Asserts `compute_pipeline_window` derives the combined two-buffer window directly from
///    `rate_batch` (floored at `window_bytes * shards`, capped at `admission / 2`) without
///    crushing multi-shard pushes into tiny 1 ms scatter waves.
/// 2. Asserts `compute_credit_batch_target` splits the single-window budget across all concurrent
///    primary + shadow + pending buffers and trims the next `pending_batch` whenever prior
///    `in_flight` bytes consume most of `single_window`, keeping total bytes `<= 1x single_window`.
/// 3. Asserts `compute_group_bytes` and `ReceivePack::dispatch_meta` derive `group_bytes` from
///    `STEP_QUANTUM_CEILING_NS` capped at `single_window / (PIPELINE_BUFFERS * shards)` so groups
///    maximize worker-side tree deduplication while keeping every remote shard balanced under
///    tight admission.
#[test]
fn wave3_rss_pipeline_window_budget_splits_buffers_and_uses_quantum_ceiling_groups() {
  assert_pipeline_window_ample_and_overshoot();
  assert_pipeline_window_floor_and_tight_admission();
  assert_live_dispatch_meta_formulas();
}

/// Builds a distinct compressible blob of `len` bytes tagged with `tag` so each blob has a unique
/// SHA-1 while compressing cleanly in test packs.
fn compressible_tagged_blob(tag: u32, len: usize) -> Vec<u8> {
  let mut blob = vec![b'a'; len];
  let prefix = format!("blob-{tag:06}-");
  let copy_len = prefix.len().min(blob.len());
  blob[..copy_len].copy_from_slice(&prefix.as_bytes()[..copy_len]);
  blob
}

/// Commit tip, pack bytes, and sorted expected files built by [`multi_blob_pack`].
struct MultiBlobPack {
  tip: ObjectId,
  pack: Vec<u8>,
  files: Vec<(String, Vec<u8>)>,
}

/// Builds a valid multi-blob commit + tree pack (blobs first, then tree and commit) for
/// pipelined memory-bound testing.
fn multi_blob_pack(blob_sizes: &[(u32, usize)]) -> MultiBlobPack {
  use slates_git::object_name::{Kind, name_of};
  let mut objects = Vec::with_capacity(blob_sizes.len() + 2);
  let mut tree_entries = Vec::with_capacity(blob_sizes.len());
  let mut expected_files = Vec::with_capacity(blob_sizes.len());
  for &(tag, len) in blob_sizes {
    let bytes = compressible_tagged_blob(tag, len);
    let id = name_of(ObjectFormat::Sha1, Kind::Blob, &bytes).unwrap();
    let name = format!("f{tag:04}.txt");
    tree_entries.push((name.clone(), id));
    expected_files.push((name, bytes.clone()));
    objects.push((Kind::Blob, bytes));
  }
  tree_entries.sort_by(|a, b| a.0.cmp(&b.0));
  expected_files.sort_by(|a, b| a.0.cmp(&b.0));
  let mut tree = Vec::new();
  for (name, id) in &tree_entries {
    tree.extend_from_slice(b"100644 ");
    tree.extend_from_slice(name.as_bytes());
    tree.push(0);
    tree.extend_from_slice(id.as_bytes());
  }
  let tree_id = name_of(ObjectFormat::Sha1, Kind::Tree, &tree).unwrap();
  let commit = format!(
    "tree {tree_id}\nauthor Test <t@example.com> 1700000000 +0000\ncommitter Test <t@example.com> 1700000000 +0000\n\nw3 rss test\n"
  )
  .into_bytes();
  let commit_id = name_of(ObjectFormat::Sha1, Kind::Commit, &commit).unwrap();
  objects.push((Kind::Tree, tree));
  objects.push((Kind::Commit, commit));
  MultiBlobPack {
    tip: commit_id,
    pack: pack_of_objects(&objects),
    files: expected_files,
  }
}

/// Drives a pipelined push in `chunk_len`-byte pieces and returns
/// `(received, window_budget, peak_pipeline_bytes, queue_cap_at_answer)`.
async fn drive_pipelined_measured(
  repository: RepositoryId,
  request: &[u8],
  chunk_len: usize,
) -> Result<(Received, u64, u64, usize), String> {
  use crate::state::with_state;
  let mut lender = crate::vcs_http::git::ThisShard;
  let (mut push, window_budget) = with_state(|state| {
    let push = ReceivePack::start(
      state,
      (&owner(), repository),
      false,
      &mut Vec::new(),
      Unpresented,
    )?;
    let budget = push.dispatch_meta(state).window_budget;
    Ok::<_, super::PushFailed>((push, budget))
  })
  .ok_or("no state to start")?
  .map_err(|failed| format!("not started: {failed:?}"))?;

  for piece in request.chunks(chunk_len) {
    push
      .input_pipelined(&mut lender, piece)
      .await
      .ok_or("no state for input_pipelined")?
      .map_err(|failed| format!("input_pipelined failed: {failed:?}"))?;
  }
  push
    .end_pipelined(&mut lender)
    .await
    .ok_or("no state for end_pipelined")?
    .map_err(|failed| format!("end_pipelined failed: {failed:?}"))?;
  while push.is_resolving() {
    push
      .resolve_step_pipelined(&mut lender)
      .await
      .ok_or("no state for resolve_step_pipelined")?
      .map_err(|failed| format!("resolve_step_pipelined failed: {failed:?}"))?;
  }
  let peak_pipeline = push.peak_pipeline_bytes();
  let mut answer = Vec::new();
  loop {
    let step = with_state(|state| push.answer_step(state, &mut answer))
      .ok_or("no state for answer_step")?
      .map_err(|failed| format!("answer_step failed: {failed:?}"))?;
    match step {
      Answering::Answered(received) => {
        return Ok((
          *received,
          window_budget,
          peak_pipeline,
          push.queue_bytes_capacity(),
        ));
      }
      Answering::Turned => {
        push.bring_back_waited().await;
        carry_awaited(&mut push).await?;
        slates_rt::futures::yield_now().await;
      }
      #[cfg(unix)]
      Answering::Hook(_) => return Err("no hook configured".to_owned()),
    }
  }
}

/// Runs [`drive_pipelined_measured`] on shard 0 of `daemon` in 128-byte chunks and returns its
/// `(received, window_budget, peak_pipeline_bytes, queue_cap_at_answer)` measurements.
fn run_pipelined_measured(
  daemon: &crate::Daemon,
  repository: RepositoryId,
  req: Vec<u8>,
) -> (Received, u64, u64, usize) {
  let (sent, got) = std::sync::mpsc::sync_channel(1);
  crate::daemon::observe_first(daemon, move |_| {
    let task = slates_rt::futures::spawn(async move {
      let _ = sent.send(drive_pipelined_measured(repository, &req, 128).await);
    })
    .expect("spawn pipelined measured");
    slates_rt::futures::detach(task).expect("detached");
  });
  got
    .recv_timeout(std::time::Duration::from_secs(60))
    .expect("pipelined measured recv")
    .expect("pipelined measured push succeeded")
}

/// Drives case (a) of the Wave-3 RSS gate: 16 blobs across multiple overlapped pipelined batches,
/// asserting bounded simultaneous peak, zero retained `queue_bytes`, and parity vs serial intake.
/// Returns the observed `window_budget` for case (b).
fn assert_wave3_multi_batch_overlap(
  daemon: &crate::Daemon,
  repo_multi: RepositoryId,
  repo_serial: RepositoryId,
  blob_len: usize,
) -> u64 {
  let normal_specs: Vec<(u32, usize)> = (0..16).map(|idx| (idx, blob_len)).collect();
  let built = multi_blob_pack(&normal_specs);
  let normal_req = request(
    &[("", &built.tip.to_string(), b"refs/heads/main")],
    CAPABILITIES,
    &built.pack,
  );
  // `whole_pack_with_offsets` writes stored (uncompressed) zlib blocks, so feeding one-blob
  // socket-sized chunks (`blob_len`) lets Batch 2 & 3 overlap Batch 1 in flight rather than
  // letting Batch 1 complete and eagerly settle across ~2,000 128-byte drips.
  let (rec_a, budget_a, peak_a, queue_cap_a) =
    run_pipelined_paced(daemon, repo_multi, normal_req.clone(), blob_len, 0);
  assert_eq!(reasons(&rec_a), [b"ok"]);
  assert_eq!(queue_cap_a, 0, "queue_bytes must drop before Sealing");
  let blob_len_u64 = u64::try_from(blob_len).unwrap();
  let half_a = budget_a / 2;
  assert!(
    peak_a > half_a,
    "non-vacuity: multi-batch push must overlap in_flight + pending ({peak_a} <= {half_a})"
  );
  assert!(
    peak_a <= budget_a + blob_len_u64 * 2,
    "overlapped peak must stay bounded to <= 1x single_window ({peak_a} > {budget_a} + 2*blob)"
  );

  let (_, serial_rec) =
    pushed_sync_path_in_steps(daemon, repo_serial, &normal_req).expect("serial push");
  assert_eq!(reasons(&serial_rec), [b"ok"]);
  let piped_files =
    crate::daemon::observe_first(daemon, move |state| files(state, repo_multi, "main"));
  let serial_files =
    crate::daemon::observe_first(daemon, move |state| files(state, repo_serial, "main"));
  assert_eq!(piped_files, built.files);
  assert_eq!(piped_files, serial_files);
  budget_a
}

/// Drives case (b) of the Wave-3 RSS gate: one oversized blob (`> single_window`) followed by 8
/// trailing blobs, asserting `flush_oversized_in_flight` prevents overlapping the next batch.
fn assert_wave3_oversized_flush(
  daemon: &crate::Daemon,
  repo_oversized: RepositoryId,
  budget_a: u64,
  window_bytes: usize,
  blob_len: usize,
) {
  let oversized_len = usize::try_from(budget_a).unwrap() + window_bytes;
  let mut oversized_specs = vec![(0u32, oversized_len)];
  oversized_specs.extend((1..=8u32).map(|idx| (idx, blob_len)));
  let built = multi_blob_pack(&oversized_specs);
  let over_req = request(
    &[("", &built.tip.to_string(), b"refs/heads/main")],
    CAPABILITIES,
    &built.pack,
  );
  let (rec_b, budget_b, peak_b, queue_cap_b) =
    run_pipelined_measured(daemon, repo_oversized, over_req);
  assert_eq!(reasons(&rec_b), [b"ok"]);
  assert_eq!(queue_cap_b, 0, "queue_bytes must drop before Sealing");
  let oversized_u64 = u64::try_from(oversized_len).unwrap();
  assert!(
    peak_b >= oversized_u64,
    "non-vacuity: oversized blob passed through pipeline ({peak_b} < {oversized_u64})"
  );
  assert!(
    peak_b < oversized_u64 + budget_b / 2,
    "oversized in_flight must flush before accumulating next half ({peak_b} >= {})",
    oversized_u64 + budget_b / 2
  );
  let over_files =
    crate::daemon::observe_first(daemon, move |state| files(state, repo_oversized, "main"));
  assert_eq!(over_files, built.files);
}

/// Wave-3 RSS end-to-end pipelined memory-bound & parity gate:
/// Do: on a 4-shard store-backed daemon (rate tuned so `single_window == 4 * window_bytes`),
/// drive two multi-batch pipelined pushes:
///   (a) 16 blobs totaling `2x single_window` (exercises overlapped double-buffering across
///       multiple batches), compared byte-for-byte against `pushed_sync_path_in_steps`, and
///   (b) one oversized blob (`single_window + window_bytes`) followed by 8 trailing blobs
///       (exercises `flush_oversized_in_flight` so the oversized batch never overlaps the next).
/// Expect:
/// - Both pushes succeed (`ok`) with byte-identical landed files vs serial intake,
/// - `peak_pipeline_bytes > 0` and stays bounded to `<= 1x single_window` (+ single-chunk margin)
///   on (a) and strictly `< oversized + half` on (b),
/// - `queue_bytes_capacity == 0` into `Sealing` / completion,
/// - Zero-reinflate counters (`PUSH_CONNECT_META_JUDGED`, `PUSH_CONNECT_TREE_TARGETS_VERIFIED`,
///   `PUSH_CONNECT_TREES_SKIPPED`) all move.
#[test]
fn wave3_rss_pipelined_push_bounds_in_flight_bytes_and_drops_queue_into_sealing() {
  let store = crate::test_store::TestStore::start("w3-rss-bound");
  let handle = store.handle();
  let daemon = crate::daemon::audit_daemon_of_configured(S5_TEST_SHARDS, move |config| {
    config.vcs_disk = Some(handle);
    // Keep `rate_batch <= 4 * window_bytes` so `single_window == 4 * window_bytes` on 4 shards,
    // allowing fast deterministic multi-batch overlap tests without allocating tens of MiB.
    config.blake3_bytes_per_second = 4 * 1024 * 1024;
  });
  crate::test_store::keep_landed(&daemon);
  let repo_multi = git_repository_on(&daemon, "w3-multi");
  let repo_serial = git_repository_on(&daemon, "w3-serial");
  let repo_oversized = git_repository_on(&daemon, "w3-oversized");

  let window_bytes = crate::daemon::observe_first(&daemon, |state| {
    state
      .vcs_stores
      .content()
      .map_or(65_536, slates_vcs::ContentStore::window)
  });
  let blob_len = window_bytes / 2;
  let budget_a = assert_wave3_multi_batch_overlap(&daemon, repo_multi, repo_serial, blob_len);
  assert_wave3_oversized_flush(&daemon, repo_oversized, budget_a, window_bytes, blob_len);

  let meta_judged = sum_daemon_counter(&daemon, S5_TEST_SHARDS, super::PUSH_CONNECT_META_JUDGED);
  let targets_verified = sum_daemon_counter(
    &daemon,
    S5_TEST_SHARDS,
    super::PUSH_CONNECT_TREE_TARGETS_VERIFIED,
  );
  let trees_skipped =
    sum_daemon_counter(&daemon, S5_TEST_SHARDS, super::PUSH_CONNECT_TREES_SKIPPED);
  daemon.stop();
  assert!(
    meta_judged >= 2,
    "PUSH_CONNECT_META_JUDGED moved: {meta_judged}"
  );
  assert!(
    targets_verified >= 25,
    "PUSH_CONNECT_TREE_TARGETS_VERIFIED moved: {targets_verified}"
  );
  assert!(
    trees_skipped >= 2,
    "PUSH_CONNECT_TREES_SKIPPED moved: {trees_skipped}"
  );
}

/// Wave-7 multi-credit pipeline & credit-bound derivation gate (R3, R8):
/// Do: evaluate `pipeline_in_flight_credits`, `compute_credit_batch_target`, and
/// `compute_group_bytes` across 5-shard M5 Max, tight admission, and 1-shard degenerate inputs.
/// Expect: 1-shard degenerates to 1 credit (R8), multi-shard uses `PIPELINE_IN_FLIGHT_CREDITS`,
/// and `credits * batch_target + pending <= single_window` everywhere.
#[test]
fn w7_pipelined_credit_and_batch_target_formulas() {
  assert_eq!(super::pipeline_in_flight_credits(1), 1);
  assert_eq!(
    super::pipeline_in_flight_credits(5),
    super::PIPELINE_IN_FLIGHT_CREDITS
  );
  let m5_target = super::compute_credit_batch_target(250_000_000, 1_250_000, 5, 0, 256 * 1024);
  assert_eq!(m5_target, 1_250_000 * 5 * 3);
  assert!(m5_target * 5 <= 250_000_000);
  let tight_target = super::compute_credit_batch_target(32 * 1024, 4096, 4, 0, 4096);
  assert!(tight_target * 5 <= 32 * 1024);
}

/// Verifies single-shard (R8) pipelined parity and non-vacuity (`PUSH_PIPELINE_ORIGIN_GROUPS > 0`)
/// against `expected_files` for `req`.
fn assert_single_shard_pipelined_parity(req: Vec<u8>, expected_files: &[(String, Vec<u8>)]) {
  let (_store_1, daemon_1) = crate::test_store::audit_daemon_of_stored(1);
  crate::test_store::keep_landed(&daemon_1);
  let repo_one = git_repository_on(&daemon_1, "w7-one");
  let (rec_one, ..) = run_pipelined_measured(&daemon_1, repo_one, req);
  assert_eq!(reasons(&rec_one), [b"ok"]);
  let one_files =
    crate::daemon::observe_first(&daemon_1, move |state| files(state, repo_one, "main"));
  let one_origin_groups = sum_daemon_counter(&daemon_1, 1, super::PUSH_PIPELINE_ORIGIN_GROUPS);
  daemon_1.stop();
  assert_eq!(one_files.as_slice(), expected_files);
  assert!(
    one_origin_groups > 0,
    "1-shard degenerate must verify groups locally (origin_groups={one_origin_groups})"
  );
}

/// Drives a pipelined push on shard 0 of `daemon` with an optional async pause between batches
/// (`pace_before_next_batch`) so tests can deterministically exercise both non-starved streaming
/// (credits available / remotes caught up -> `PUSH_PIPELINE_ORIGIN_GROUPS == 0`) and credit
/// starvation (all credits full while remotes busy -> `PUSH_PIPELINE_ORIGIN_GROUPS > 0`).
async fn drive_pipelined_paced(
  repository: RepositoryId,
  request: &[u8],
  chunk_len: usize,
  yields_per_chunk: usize,
) -> Result<(Received, u64, u64, usize), String> {
  use crate::state::with_state;
  let mut lender = crate::vcs_http::git::ThisShard;
  let (mut push, window_budget) = with_state(|state| {
    let push = ReceivePack::start(
      state,
      (&owner(), repository),
      false,
      &mut Vec::new(),
      Unpresented,
    )?;
    let budget = push.dispatch_meta(state).window_budget;
    Ok::<_, super::PushFailed>((push, budget))
  })
  .ok_or("no state to start")?
  .map_err(|failed| format!("not started: {failed:?}"))?;

  for piece in request.chunks(chunk_len) {
    push
      .input_pipelined(&mut lender, piece)
      .await
      .ok_or("no state for input_pipelined")?
      .map_err(|failed| format!("input_pipelined failed: {failed:?}"))?;
    for _ in 0..yields_per_chunk {
      slates_rt::futures::yield_now().await;
    }
  }
  push
    .end_pipelined(&mut lender)
    .await
    .ok_or("no state for end_pipelined")?
    .map_err(|failed| format!("end_pipelined failed: {failed:?}"))?;
  while push.is_resolving() {
    push
      .resolve_step_pipelined(&mut lender)
      .await
      .ok_or("no state for resolve_step_pipelined")?
      .map_err(|failed| format!("resolve_step_pipelined failed: {failed:?}"))?;
  }
  let peak_pipeline = push.peak_pipeline_bytes();
  let mut answer = Vec::new();
  loop {
    let step = with_state(|state| push.answer_step(state, &mut answer))
      .ok_or("no state for answer_step")?
      .map_err(|failed| format!("answer_step failed: {failed:?}"))?;
    match step {
      Answering::Answered(received) => {
        return Ok((
          *received,
          window_budget,
          peak_pipeline,
          push.queue_bytes_capacity(),
        ));
      }
      Answering::Turned => {
        push.bring_back_waited().await;
        carry_awaited(&mut push).await?;
        slates_rt::futures::yield_now().await;
      }
      #[cfg(unix)]
      Answering::Hook(_) => return Err("no hook configured".to_owned()),
    }
  }
}

/// Runs [`drive_pipelined_paced`] on shard 0 of `daemon`.
fn run_pipelined_paced(
  daemon: &crate::Daemon,
  repository: RepositoryId,
  req: Vec<u8>,
  chunk_len: usize,
  yields_per_chunk: usize,
) -> (Received, u64, u64, usize) {
  let (sent, got) = std::sync::mpsc::sync_channel(1);
  crate::daemon::observe_first(daemon, move |_| {
    let task = slates_rt::futures::spawn(async move {
      let _ = sent.send(drive_pipelined_paced(repository, &req, chunk_len, yields_per_chunk).await);
    })
    .expect("spawn pipelined paced");
    slates_rt::futures::detach(task).expect("detached");
  });
  got
    .recv_timeout(std::time::Duration::from_secs(60))
    .expect("pipelined paced recv")
    .expect("pipelined paced push succeeded")
}

/// Builds `count` synthetic single-blob [`VerifyGroup`]s of `bytes` each, charged to `admission`.
fn make_test_verify_groups(
  count: usize,
  bytes: usize,
  admission: &mut slates_git::Admission,
) -> Vec<super::verify_pool::VerifyGroup> {
  use slates_git::object_name::{Kind, ObjectFormat};
  use slates_git::unpack::Unverified;
  let bytes_u64 = u64::try_from(bytes).unwrap_or(u64::MAX);
  (0..count)
    .map(|idx| {
      let fill = u8::try_from(idx % 251).unwrap_or(0);
      let hold = admission.hold(bytes_u64).expect("hold");
      super::verify_pool::VerifyGroup {
        format: ObjectFormat::Sha1,
        room: 1 << 20,
        bytes: bytes_u64,
        objects: vec![Unverified {
          at: idx,
          offset: u64::try_from(idx).unwrap_or(0).saturating_mul(bytes_u64),
          stored: bytes_u64,
          crc: 0,
          kind: Kind::Blob,
          depth: 0,
          content: vec![fill; bytes],
          hold,
        }],
      }
    })
    .collect()
}

/// Builds a manual in-memory [`super::verify_pool::GitVerifyPool`] with `worker_count` dummy
/// channels so unit tests can drive stealing, weight caps, and exact pack-order reassembly
/// deterministically without spawning remote tasks.
fn make_manual_verify_pool(
  worker_count: usize,
  quantum_slice_bytes: u64,
) -> (
  super::verify_pool::GitVerifyPool,
  Vec<slates_rt::sync::ChannelReceiver<super::verify_pool::GitVerifyTask>>,
  slates_rt::sync::Sender<super::verify_pool::GitVerifyDone>,
) {
  let (out_tx, out_rx) = slates_rt::sync::channel(16).expect("out channel");
  let mut workers = Vec::with_capacity(worker_count);
  let mut receivers = Vec::with_capacity(worker_count);
  for _ in 0..worker_count {
    let (in_tx, in_rx) = slates_rt::sync::channel(8).expect("worker channel");
    workers.push(super::verify_pool::VerifyWorkerSlot {
      in_tx,
      in_flight: 0,
      in_flight_weight: 0,
    });
    receivers.push(in_rx);
  }
  let pool = super::verify_pool::GitVerifyPool::from_test_parts(
    workers,
    out_rx,
    1_000_000,
    quantum_slice_bytes,
  );
  (pool, receivers, out_tx)
}

/// Wave-10 persistent [`super::verify_pool::GitVerifyPool`] work-stealing and pack-order gate
/// (R2, R3, R8, R9):
/// Do: build a manual 2-worker `GitVerifyPool` with 6 groups (`4` dispatched to workers up to
/// `VERIFY_WORKER_CREDITS = 2` each, `2` remaining pending), run `steal_front_turn` with an
/// unbounded ceiling, then return the 4 remote worker completions out of order and await the front
/// batch.
/// Expect: `steal_front_turn` steals only the 2 un-dispatched tail groups (`StealStop::Exhausted`),
/// `origin_groups == 2`, and `await_front_batch` reassembles all 6 groups in exact pack order
/// `[0, 1, 2, 3, 4, 5]` with zero admission leaks.
#[test]
fn w7_work_stealing_helper_zero_steals_when_ready_and_tail_steals_when_pending() {
  let (_store, daemon) = crate::test_store::audit_daemon_of_stored(2);
  let (done_tx, done_rx) = std::sync::mpsc::sync_channel(1);
  crate::daemon::observe_first(&daemon, move |_| {
    let task = slates_rt::futures::spawn(async move {
      let mut admission = slates_git::Admission::new(1 << 20);
      let (mut pool, mut rxs, out_tx) = make_manual_verify_pool(2, 1024);
      let seq = pool.push_test_batch(make_test_verify_groups(6, 64, &mut admission));
      assert!(pool.test_pump());
      assert_eq!(pool.pending_tasks_len(), 2);

      let (stolen, stop) = pool
        .steal_front_turn(u64::MAX, || 0, || false)
        .expect("steal turn");
      assert_eq!(
        (stolen, stop),
        (2, super::verify_pool::StealStop::Exhausted)
      );
      assert_eq!(pool.pending_tasks_len(), 0);

      // Complete the 4 remote worker slices in reverse order to prove exact pack-order reassembly.
      let mut dispatched = Vec::new();
      for (worker_idx, rx) in rxs.iter_mut().enumerate() {
        while let Ok(Some(task)) = rx.try_recv() {
          dispatched.push((worker_idx, task));
        }
      }
      assert_eq!(dispatched.len(), 4);
      for (worker_idx, task) in dispatched.into_iter().rev() {
        let weight = task.group.bytes.max(1);
        let verified = super::verify_pool::run_verify_group(task.group);
        let _ = out_tx.try_send(super::verify_pool::GitVerifyDone {
          worker_idx,
          batch_seq: seq,
          group_idx: task.group_idx,
          weight,
          verified,
        });
      }
      let finished = pool.await_front_batch(false).await.expect("finished");
      let origin_groups = finished.origin_groups;
      let ats: Vec<usize> = finished
        .verified
        .iter()
        .flat_map(|group| group.items.iter().map(|item| item.at))
        .collect();
      for group in finished.verified {
        super::verify_pool::release_verified_group(group, &mut admission);
      }
      pool.clear_and_release(&mut admission);
      let _ = done_tx.send((origin_groups, ats, admission.left() == (1 << 20)));
    })
    .expect("spawn verify pool test");
    slates_rt::futures::detach(task).expect("detach");
  });
  let (origin_groups, ats, all_released) = done_rx
    .recv_timeout(std::time::Duration::from_secs(30))
    .expect("verify pool test recv");
  daemon.stop();
  assert_eq!(origin_groups, 2);
  assert_eq!(ats, vec![0, 1, 2, 3, 4, 5]);
  assert!(all_released, "every admission hold must be released");
}

/// Asserts that shard-0 verifies 0 groups locally while remote credits remain available during
/// streaming body arrival.
fn assert_origin_free_when_credits_available() -> usize {
  let store_free = crate::test_store::TestStore::start("w7-origin-free");
  let handle_free = store_free.handle();
  let daemon_free = crate::daemon::audit_daemon_of_configured(S5_TEST_SHARDS, move |config| {
    config.vcs_disk = Some(handle_free);
    config.blake3_bytes_per_second = 16 * 1024 * 1024;
  });
  crate::test_store::keep_landed(&daemon_free);
  let repo_free = git_repository_on(&daemon_free, "w7-free");
  let window_bytes = crate::daemon::observe_first(&daemon_free, |state| {
    state
      .vcs_stores
      .content()
      .map_or(65_536, slates_vcs::ContentStore::window)
  });
  let blob_len = window_bytes / 4;
  let free_specs: Vec<(u32, usize)> = (0..8).map(|idx| (idx, blob_len)).collect();
  let free_built = multi_blob_pack(&free_specs);
  let free_req = request(
    &[("", &free_built.tip.to_string(), b"refs/heads/main")],
    CAPABILITIES,
    &free_built.pack,
  );
  let (rec_free, ..) = run_pipelined_paced(&daemon_free, repo_free, free_req, 128, 1);
  assert_eq!(reasons(&rec_free), [b"ok"]);
  let free_origin_groups = sum_daemon_counter(
    &daemon_free,
    S5_TEST_SHARDS,
    super::PUSH_PIPELINE_ORIGIN_GROUPS,
  );
  let free_files =
    crate::daemon::observe_first(&daemon_free, move |state| files(state, repo_free, "main"));
  daemon_free.stop();
  assert_eq!(free_files, free_built.files);
  assert_eq!(
    free_origin_groups, 0,
    "shard-0 must take 0 verify groups while credits are available (got {free_origin_groups})"
  );
  window_bytes
}

/// Wave-7 work-stealing "help only when blocked" non-vacuity and R8 parity gate:
/// Do:
///   (a) on a 4-shard daemon, push a pack where credits remain available while body bytes arrive;
///   (b) on a 4-shard daemon under credit starvation (rapid burst with >= 8 quantum groups per
///       batch so `groups.len() > remote_shards` while `front` is still pending), push through
///       `input_pipelined` + `end_pipelined` + `resolve_step_pipelined`;
///   (c) compare 4-shard, 1-shard (R8 degenerate), and serial oracle `pushed_sync_path_in_steps`.
/// Expect:
/// - `PUSH_PIPELINE_ORIGIN_GROUPS == 0` in (a) when credits are available / body bytes arriving;
/// - `PUSH_PIPELINE_CONCURRENT_BATCHES >= 1` in (b) and `PUSH_PIPELINE_ORIGIN_GROUPS > 0` on
///   1-shard degenerate in (c);
/// - `peak_pipeline_bytes <= budget + 2*blob` and byte-identical landed files across 4-shard,
///   1-shard, and serial oracle.
#[test]
fn w7_help_only_when_blocked_keeps_origin_free_and_steals_only_on_starvation_with_r8_parity() {
  let window_bytes = assert_origin_free_when_credits_available();

  // Case (b) & (c): credit starvation + R8 1-shard vs 4-shard vs serial oracle parity.
  let store = crate::test_store::TestStore::start("w7-starvation");
  let handle = store.handle();
  let daemon = crate::daemon::audit_daemon_of_configured(S5_TEST_SHARDS, move |config| {
    config.vcs_disk = Some(handle);
    // Size quantum groups to <= 4 KiB so each 85 KiB batch yields >= 12 VerifyGroups (> 3 remotes),
    // exercising both multi-credit overlap and tail work-stealing under credit starvation.
    config.blake3_bytes_per_second = 256 * 1024;
  });
  crate::test_store::keep_landed(&daemon);
  let repo_piped = git_repository_on(&daemon, "w7-piped");
  let repo_serial = git_repository_on(&daemon, "w7-serial");

  let small_blob = window_bytes / 8;
  let specs: Vec<(u32, usize)> = (0..96).map(|idx| (idx, small_blob)).collect();
  let built = multi_blob_pack(&specs);
  let req = request(
    &[("", &built.tip.to_string(), b"refs/heads/main")],
    CAPABILITIES,
    &built.pack,
  );

  let (rec_piped, budget, peak, queue_cap) =
    run_pipelined_paced(&daemon, repo_piped, req.clone(), 8192, 0);
  assert_eq!(reasons(&rec_piped), [b"ok"]);
  assert_eq!(queue_cap, 0);
  let blob_u64 = u64::try_from(small_blob).unwrap();
  assert!(
    peak <= budget + blob_u64 * 2,
    "multi-credit peak must stay bounded to <= single_window ({peak} > {budget} + 2*blob)"
  );

  let (_, rec_serial) = pushed_sync_path_in_steps(&daemon, repo_serial, &req).expect("serial push");
  assert_eq!(reasons(&rec_serial), [b"ok"]);
  let piped_files =
    crate::daemon::observe_first(&daemon, move |state| files(state, repo_piped, "main"));
  let serial_files =
    crate::daemon::observe_first(&daemon, move |state| files(state, repo_serial, "main"));
  assert_eq!(piped_files, built.files);
  assert_eq!(piped_files, serial_files);

  let concurrent = sum_daemon_counter(
    &daemon,
    S5_TEST_SHARDS,
    super::PUSH_PIPELINE_CONCURRENT_BATCHES,
  );
  daemon.stop();
  assert!(
    concurrent >= 1,
    "multi-credit pipeline must overlap batches on remote shards (concurrent={concurrent})"
  );
  assert_single_shard_pipelined_parity(req, &built.files);
}

/// Builds a pack with 8 whole base blobs followed by 8 `OFS_DELTA` children (one per base blob)
/// plus a tree and commit naming all 16 files so multi-batch pipelining tests exercise real
/// cross-batch `OFS_DELTA` chains spanning in-flight remote batches.
fn cross_batch_ofs_delta_pack(blob_len: usize) -> MultiBlobPack {
  use slates_git::entry::{self, Header, Representation};
  use slates_git::object_name::{Kind, name_of};
  let mut pack = Vec::new();
  let mut writer = slates_git::pack::Writer::new(ObjectFormat::Sha1, 18, &mut pack);
  let mut at = entry::PACK_HEADER_LEN;
  let mut base_offsets = Vec::with_capacity(8);
  let mut base_contents = Vec::with_capacity(8);
  let mut tree_entries = Vec::with_capacity(16);
  let mut expected_files = Vec::with_capacity(16);
  for idx in 0..8u32 {
    let bytes = compressible_tagged_blob(idx, blob_len);
    let id = name_of(ObjectFormat::Sha1, Kind::Blob, &bytes).unwrap();
    let name = format!("base-{idx:02}.txt");
    tree_entries.push((name.clone(), id));
    expected_files.push((name, bytes.clone()));
    base_offsets.push(at);
    base_contents.push(bytes.clone());
    let header = Header {
      representation: Representation::Whole(Kind::Blob),
      size: u64::try_from(bytes.len()).unwrap(),
    };
    let zlib = stored_zlib(&bytes);
    entry::write(header, at, &mut writer).unwrap();
    slates_git::out::Out::put(&mut writer, &zlib);
    at += entry::written_len(header, at).unwrap() + u64::try_from(zlib.len()).unwrap();
  }
  for idx in 0..8usize {
    let mut child = base_contents[idx].clone();
    let patch = format!("delta-child-{idx:02}");
    child[..patch.len()].copy_from_slice(patch.as_bytes());
    let id = name_of(ObjectFormat::Sha1, Kind::Blob, &child).unwrap();
    let name = format!("child-{idx:02}.txt");
    tree_entries.push((name.clone(), id));
    expected_files.push((name, child.clone()));
    let delta = build_copy_replace_delta(&base_contents[idx], &child, patch.len());
    let header = Header {
      representation: Representation::OfsDelta {
        base: base_offsets[idx],
      },
      size: u64::try_from(delta.len()).unwrap(),
    };
    let zlib = stored_zlib(&delta);
    entry::write(header, at, &mut writer).unwrap();
    slates_git::out::Out::put(&mut writer, &zlib);
    at += entry::written_len(header, at).unwrap() + u64::try_from(zlib.len()).unwrap();
  }
  tree_entries.sort_by(|a, b| a.0.cmp(&b.0));
  expected_files.sort_by(|a, b| a.0.cmp(&b.0));
  let mut tree = Vec::new();
  for (name, id) in &tree_entries {
    tree.extend_from_slice(b"100644 ");
    tree.extend_from_slice(name.as_bytes());
    tree.push(0);
    tree.extend_from_slice(id.as_bytes());
  }
  let tree_id = name_of(ObjectFormat::Sha1, Kind::Tree, &tree).unwrap();
  let commit = format!(
    "tree {tree_id}\nauthor Test <t@example.com> 1700000000 +0000\ncommitter Test <t@example.com> 1700000000 +0000\n\nw7 cross-batch ofs_delta\n"
  )
  .into_bytes();
  let commit_id = name_of(ObjectFormat::Sha1, Kind::Commit, &commit).unwrap();
  for (kind, content) in [(Kind::Tree, tree), (Kind::Commit, commit)] {
    let header = Header {
      representation: Representation::Whole(kind),
      size: u64::try_from(content.len()).unwrap(),
    };
    let zlib = stored_zlib(&content);
    entry::write(header, at, &mut writer).unwrap();
    slates_git::out::Out::put(&mut writer, &zlib);
    at += entry::written_len(header, at).unwrap() + u64::try_from(zlib.len()).unwrap();
  }
  writer.finish().unwrap();
  MultiBlobPack {
    tip: commit_id,
    pack,
    files: expected_files,
  }
}

fn push_delta_varint(mut value: usize, dst: &mut Vec<u8>) {
  loop {
    let mut byte = u8::try_from(value & 0x7f).unwrap();
    value >>= 7;
    if value != 0 {
      byte |= 0x80;
    }
    dst.push(byte);
    if value == 0 {
      break;
    }
  }
}

fn push_delta_copy_op(off: usize, len: usize, dst: &mut Vec<u8>) {
  let mut cmd = 0x80u8;
  let mut params = Vec::new();
  for shift in [0u32, 8, 16, 24] {
    let byte = u8::try_from((off >> shift) & 0xff).unwrap();
    if byte != 0 {
      cmd |= 1 << (shift / 8);
      params.push(byte);
    }
  }
  for (idx, shift) in [(4u8, 0u32), (5, 8), (6, 16)] {
    let byte = u8::try_from((len >> shift) & 0xff).unwrap();
    if byte != 0 {
      cmd |= 1 << idx;
      params.push(byte);
    }
  }
  dst.push(cmd);
  dst.extend_from_slice(&params);
}

/// Encodes a valid Git delta replacing the first `prefix_len` bytes of `base` with `target[..prefix_len]`
/// and copying the remainder from `base`.
fn build_copy_replace_delta(base: &[u8], target: &[u8], prefix_len: usize) -> Vec<u8> {
  let mut out = Vec::new();
  push_delta_varint(base.len(), &mut out);
  push_delta_varint(target.len(), &mut out);
  out.push(u8::try_from(prefix_len).unwrap());
  out.extend_from_slice(&target[..prefix_len]);
  let mut off = prefix_len;
  while off < base.len() {
    let len = (base.len() - off).min(65_535);
    push_delta_copy_op(off, len, &mut out);
    off += len;
  }
  out
}

async fn run_shadow_pipelined_push(
  repo: RepositoryId,
  req: Vec<u8>,
  chunk_len: usize,
) -> (Received, u64) {
  let mut lender = crate::vcs_http::git::ThisShard;
  let mut push = crate::state::with_state(|state| {
    ReceivePack::start(state, (&owner(), repo), false, &mut Vec::new(), Unpresented)
  })
  .unwrap()
  .unwrap();
  for piece in req.chunks(chunk_len) {
    push
      .input_pipelined(&mut lender, piece)
      .await
      .unwrap()
      .unwrap();
  }
  push.end_pipelined(&mut lender).await.unwrap().unwrap();
  while push.is_resolving() {
    push
      .resolve_step_pipelined(&mut lender)
      .await
      .unwrap()
      .unwrap();
  }
  let shadow_after_intake = push.in_flight_retained_bytes();
  let mut answer = Vec::new();
  let rec = loop {
    match crate::state::with_state(|state| push.answer_step(state, &mut answer))
      .unwrap()
      .unwrap()
    {
      Answering::Answered(rec) => break *rec,
      Answering::Turned => {
        push.bring_back_waited().await;
        carry_awaited(&mut push).await.unwrap();
        slates_rt::futures::yield_now().await;
      }
      #[cfg(unix)]
      Answering::Hook(_) => panic!("no hook configured"),
    }
  };
  (rec, shadow_after_intake)
}

/// Wave-7 cross-batch `OFS_DELTA` inline shadow resolution & memory drop gate (R3, R5, R8):
/// Do: on a 4-shard store-backed daemon, push 8 whole blobs followed by 8 cross-batch `OFS_DELTA`
/// children spanning multiple in-flight batches; compare against serial intake and 1-shard R8.
/// Expect: `PUSH_PHASE_INPUT_BATCHES >= 2`, `PUSH_PHASE_RESOLVE_OBJECTS == 0` (zero waiting
/// `OFS_DELTA` punts), zero retained shadow bytes entering `Sealing`, and byte-identical landed
/// files across 4-shard, 1-shard, and serial oracle.
#[test]
fn w7_in_flight_shadow_resolves_cross_batch_ofs_deltas_inline_and_drops_before_sealing() {
  let store = crate::test_store::TestStore::start("w7-shadow-ofs");
  let handle = store.handle();
  let daemon = crate::daemon::audit_daemon_of_configured(S5_TEST_SHARDS, move |config| {
    config.vcs_disk = Some(handle);
    config.blake3_bytes_per_second = 4 * 1024 * 1024;
  });
  crate::test_store::keep_landed(&daemon);
  let repo_piped = git_repository_on(&daemon, "w7-shadow-piped");
  let repo_serial = git_repository_on(&daemon, "w7-shadow-serial");
  let window_bytes = crate::daemon::observe_first(&daemon, |state| {
    state
      .vcs_stores
      .content()
      .map_or(65_536, slates_vcs::ContentStore::window)
  });
  let blob_len = window_bytes / 2;
  let built = cross_batch_ofs_delta_pack(blob_len);
  let req = request(
    &[("", &built.tip.to_string(), b"refs/heads/main")],
    CAPABILITIES,
    &built.pack,
  );
  let (sent, got) = std::sync::mpsc::sync_channel(1);
  let req_for_task = req.clone();
  crate::daemon::observe_first(&daemon, move |_| {
    let task = slates_rt::futures::spawn(async move {
      let _ = sent.send(run_shadow_pipelined_push(repo_piped, req_for_task, blob_len).await);
    })
    .expect("spawn shadow ofs test");
    slates_rt::futures::detach(task).expect("detach");
  });
  let (rec, shadow_after_intake) = got
    .recv_timeout(std::time::Duration::from_secs(60))
    .expect("shadow ofs recv");
  assert_eq!(
    (reasons(&rec), shadow_after_intake),
    (vec![b"ok".to_vec()], 0)
  );
  let input_batches = sum_daemon_counter(&daemon, S5_TEST_SHARDS, super::PUSH_PHASE_INPUT_BATCHES);
  let resolve_objects =
    sum_daemon_counter(&daemon, S5_TEST_SHARDS, super::PUSH_PHASE_RESOLVE_OBJECTS);
  let (_, rec_serial) = pushed_sync_path_in_steps(&daemon, repo_serial, &req).expect("serial");
  let piped_files =
    crate::daemon::observe_first(&daemon, move |state| files(state, repo_piped, "main"));
  let serial_files =
    crate::daemon::observe_first(&daemon, move |state| files(state, repo_serial, "main"));
  daemon.stop();
  assert!(
    input_batches >= 2,
    "non-vacuity: pack must span >= 2 pipelined batches (got {input_batches})"
  );
  assert_eq!(
    (reasons(&rec_serial), resolve_objects),
    (vec![b"ok".to_vec()], 0)
  );
  assert_eq!(piped_files, built.files);
  assert_eq!(piped_files, serial_files);
  assert_single_shard_pipelined_parity(req, &built.files);
}

/// Sub-case (d) of `w7_steal_tail_breaks_at_step_ceiling_deadline`: `verify_worker_ceiling_ns`
/// stays strictly positive and capped at `STEP_QUANTUM_CEILING_NS`.
fn assert_worker_ceiling_capped_to_step_quantum() {
  let ceiling = super::verify_pool::verify_worker_ceiling_ns(Some(u64::MAX), u64::MAX);
  assert!(
    ceiling <= crate::config::STEP_QUANTUM_CEILING_NS && ceiling > 0,
    "worker ceiling must be positive and <= STEP_QUANTUM_CEILING_NS (got {ceiling})"
  );
}

/// Sub-case (a) of `w7_steal_tail_breaks_at_step_ceiling_deadline`: exhausted ceiling (`0 ns`)
/// breaks after strictly 1 stolen group with `StealStop::HitCeiling`.
fn assert_steal_breaks_at_exhausted_ceiling(admission: &mut slates_git::Admission) {
  use super::verify_pool::StealStop;

  let (mut pool, mut rxs, _out) = make_manual_verify_pool(1, 1024);
  assert_eq!(pool.worker_count(), 1);
  pool.push_test_batch(make_test_verify_groups(8, 64, admission));
  assert!(pool.test_pump());
  assert_eq!(pool.pending_tasks_len(), 6);
  let res = pool.steal_front_turn(0, || 100, || false);
  assert_eq!(res, Some((1, StealStop::HitCeiling)));
  assert_eq!(pool.pending_tasks_len(), 5);
  for rx in &mut rxs {
    while let Ok(Some(task)) = rx.try_recv() {
      super::verify_pool::release_unverified_group(task.group, admission);
    }
  }
  pool.clear_and_release(admission);
}

/// Sub-case (b) of `w7_steal_tail_breaks_at_step_ceiling_deadline`: `others_waiting() == true`
/// steals 0 groups with `StealStop::OthersWaiting` so the caller parks event-driven on `out_rx`.
fn assert_steal_yields_when_others_waiting(admission: &mut slates_git::Admission) {
  use super::verify_pool::StealStop;

  let (mut pool, _rxs, _out) = make_manual_verify_pool(1, 1024);
  pool.push_test_batch(make_test_verify_groups(4, 64, admission));
  let res = pool.steal_front_turn(u64::MAX, || 0, || true);
  assert_eq!(res, Some((0, StealStop::OthersWaiting)));
  assert_eq!(pool.pending_tasks_len(), 4);
  pool.clear_and_release(admission);
}

/// Sub-case (c) of `w7_steal_tail_breaks_at_step_ceiling_deadline`: single-item weight cap skips
/// oversized groups on the owner shard with `StealStop::Exhausted`.
fn assert_steal_skips_oversized_groups(admission: &mut slates_git::Admission) {
  use super::verify_pool::StealStop;

  let (mut pool, _rxs, _out) = make_manual_verify_pool(1, 32);
  pool.push_test_batch(make_test_verify_groups(3, 64, admission));
  let res = pool.steal_front_turn(u64::MAX, || 0, || false);
  assert_eq!(res, Some((0, StealStop::Exhausted)));
  assert_eq!(pool.pending_tasks_len(), 3);
  pool.clear_and_release(admission);
}

/// R9 cooperative-deadline, `OthersWaiting`, and single-item weight-cap gate on
/// [`super::verify_pool::GitVerifyPool::steal_front_turn`]:
/// Do: (a) run `steal_front_turn` with 6 pending groups and an exhausted ceiling (`0 ns`);
/// (b) run `steal_front_turn` with `waiting = || true`;
/// (c) build a pool whose `quantum_slice_bytes` is smaller than the queued group's size and run
/// `steal_front_turn`;
/// (d) check `verify_worker_ceiling_ns` stays capped at `STEP_QUANTUM_CEILING_NS`.
/// Expect: (a) breaks after strictly 1 group with `StealStop::HitCeiling` (leaving 5 pending);
/// (b) breaks with 0 steals and `StealStop::OthersWaiting` (zero busy-spin);
/// (c) steals 0 oversized groups with `StealStop::Exhausted`;
/// (d) `verify_worker_ceiling_ns <= STEP_QUANTUM_CEILING_NS`.
#[test]
fn w7_steal_tail_breaks_at_step_ceiling_deadline() {
  assert_worker_ceiling_capped_to_step_quantum();
  let mut admission = slates_git::Admission::new(1 << 20);
  assert_steal_breaks_at_exhausted_ceiling(&mut admission);
  assert_steal_yields_when_others_waiting(&mut admission);
  assert_steal_skips_oversized_groups(&mut admission);
  assert_eq!(admission.left(), 1 << 20);
}

/// Wave-10 non-atomic batch commit gate (mixed accept + refuse refs):
/// Do: seed a repository with `main`, `existing`, and `block` at `FIRST` plus a policy denying
/// `refs/heads/denied` (and on Unix an `update` hook declining `refs/heads/hooked`), then send
/// one non-atomic multi-ref push mixing 4 valid creates (`ok-a`, `ok-b`, `ok-c`, `ok-d`) with a
/// D/F conflict (`block/sub`), a bad old OID (`existing`), a policy-denied ref (`denied`), and
/// (on Unix) a hook-declined ref (`hooked`).
/// Expect: exact wire-order `ok`/`ng` outcomes (valid creates `ok`, every invalid ref declined
/// with its exact reason), all 4 valid creates committed in ONE batched `push_sealed` transaction
/// (`NON_ATOMIC_BATCH_COMMITS == 1`, `NON_ATOMIC_BATCH_REFS == 4`), and zero refused refs bound.
#[test]
fn w10_non_atomic_batch_commits_mixed_refs_in_one_tx_preserving_exact_order() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  crate::test_store::keep_landed(&daemon);
  let repo = git_repository_on(&daemon, "w10-mixed-batch");
  #[cfg(unix)]
  let hook = script(
    HookPointName::GitUpdate,
    "update",
    "if [ \"$1\" = refs/heads/hooked ]; then echo \"nope\"; exit 1; fi",
  );
  crate::daemon::observe_first(&daemon, move |state| {
    let rules = vec![deny(PolicyRight::Submit, "refs/heads/denied")];
    #[cfg(unix)]
    let hooks = vec![hook.config.clone()];
    #[cfg(not(unix))]
    let hooks = Vec::new();
    set_policy(state, "w10-mixed-batch", 0, (rules, hooks));
  });
  let seed = request(
    &[
      ("", FIRST, b"refs/heads/main"),
      ("", FIRST, b"refs/heads/existing"),
      ("", FIRST, b"refs/heads/block"),
    ],
    CAPABILITIES,
    pack_of(scenario!("create").request),
  );
  #[cfg(unix)]
  let (_, seed_rec, _) = pushed_with_hooks(&daemon, repo, &seed).expect("seed");
  #[cfg(not(unix))]
  let (_, seed_rec) = pushed_sync_path_in_steps(&daemon, repo, &seed).expect("seed");
  assert_eq!(reasons(&seed_rec), vec![b"ok".to_vec(); 3]);

  let before = crate::daemon::observe_first(&daemon, |state| {
    (
      state
        .refusals
        .get(super::NON_ATOMIC_BATCH_COMMITS)
        .copied()
        .unwrap_or(0),
      state
        .refusals
        .get(super::NON_ATOMIC_BATCH_REFS)
        .copied()
        .unwrap_or(0),
    )
  });
  let cmds: Vec<(&str, &str, &[u8])> = vec![
    ("", FIRST, b"refs/heads/ok-a"),
    ("", FIRST, b"refs/heads/block/sub"),
    ("", FIRST, b"refs/heads/ok-b"),
    (SECOND, FIRST, b"refs/heads/existing"),
    ("", FIRST, b"refs/heads/denied"),
    ("", FIRST, b"refs/heads/ok-c"),
    #[cfg(unix)]
    ("", FIRST, b"refs/heads/hooked"),
    ("", FIRST, b"refs/heads/ok-d"),
  ];
  let mixed = request(&cmds, CAPABILITIES, empty_pack());
  #[cfg(unix)]
  let (_, received, _) = pushed_with_hooks(&daemon, repo, &mixed).expect("mixed push");
  #[cfg(not(unix))]
  let (_, received) = pushed_sync_path_in_steps(&daemon, repo, &mixed).expect("mixed push");
  let (commits, refs, bound_flags) = crate::daemon::observe_first(&daemon, move |state| {
    (
      state
        .refusals
        .get(super::NON_ATOMIC_BATCH_COMMITS)
        .copied()
        .unwrap_or(0)
        .saturating_sub(before.0),
      state
        .refusals
        .get(super::NON_ATOMIC_BATCH_REFS)
        .copied()
        .unwrap_or(0)
        .saturating_sub(before.1),
      (
        bound(state, repo, "ok-a"),
        bound(state, repo, "ok-b"),
        bound(state, repo, "ok-c"),
        bound(state, repo, "ok-d"),
        bound(state, repo, "block/sub"),
        bound(state, repo, "denied"),
        bound(state, repo, "hooked"),
      ),
    )
  });
  daemon.stop();
  let got = reasons(&received);
  #[cfg(unix)]
  let expected = vec![
    b"ok".to_vec(),
    REFNAME_CONFLICT.to_vec(),
    b"ok".to_vec(),
    b"failed to update ref".to_vec(),
    protected::HOOK_DECLINED.to_vec(),
    b"ok".to_vec(),
    protected::HOOK_DECLINED.to_vec(),
    b"ok".to_vec(),
  ];
  #[cfg(not(unix))]
  let expected = vec![
    b"ok".to_vec(),
    REFNAME_CONFLICT.to_vec(),
    b"ok".to_vec(),
    b"failed to update ref".to_vec(),
    protected::HOOK_DECLINED.to_vec(),
    b"ok".to_vec(),
    b"ok".to_vec(),
  ];
  assert_eq!(got, expected, "exact per-ref wire order preserved");
  assert_eq!(
    (commits, refs),
    (1, 4),
    "non-vacuity: 4 accepted non-atomic creates must commit in 1 batched DB transaction"
  );
  assert_eq!(bound_flags, (true, true, true, true, false, false, false));
}

/// Seeds `repo` on the active shard with `main`, `b1`, `b2`, `b3` at `FIRST` and `SECOND` indexed
/// via `seed-tip` for non-atomic CAS race and per-green fallback tests.
async fn seed_fallback_repo_on_shard(repo: RepositoryId) {
  let seed_1 = request(
    &[
      ("", FIRST, b"refs/heads/main"),
      ("", FIRST, b"refs/heads/b1"),
      ("", FIRST, b"refs/heads/b2"),
      ("", FIRST, b"refs/heads/b3"),
    ],
    CAPABILITIES,
    pack_of(scenario!("create").request),
  );
  let rec_1 = pushed_awaited(repo, &seed_1).await;
  assert_eq!(reasons(&rec_1), vec![b"ok".to_vec(); 4]);
  let seed_2 = request(
    &[("", SECOND, b"refs/heads/seed-tip")],
    CAPABILITIES,
    pack_of(scenario!("update").request),
  );
  let rec_2 = pushed_awaited(repo, &seed_2).await;
  assert_eq!(reasons(&rec_2), vec![b"ok".to_vec()]);
  on_state(|state| {
    for name in ["main", "b1", "b2", "b3"] {
      if let Some(green) = state.db.partition().repositories().branch(repo, name) {
        crate::green_ready::made_now(state, green);
      }
    }
  });
}

/// Wave-10 non-atomic batch concurrent CAS race + per-green `push_sealed` fallback gate:
/// Do:
///   (a) stage two non-atomic updates `[b1, b2]` (`FIRST -> SECOND`) on session 1, concurrently
///       advance `b1` via session 2 before session 1 flushes, then flush session 1;
///   (b) fence `b3`'s green (`GreenFence::ContentMissing`) so `push_sealed` refuses a multi-ref
///       batch at commit time, and push `[main (FIRST->SECOND), b3 (FIRST->SECOND),
///       b4 (create at SECOND)]` non-atomically.
/// Expect: in (a), ONLY raced `b1` reports `ng`, `b2` commits `ok` with `SECOND`, and
/// `NON_ATOMIC_BATCH_FALLBACKS >= 1`; in (b), `push_sealed` batch refusal triggers per-ref
/// fallback so `main` and `b4` commit `ok`, ONLY fenced `b3` reports `ng`, and
/// `NON_ATOMIC_BATCH_FALLBACKS` increments again.
#[test]
fn w10_non_atomic_batch_concurrent_cas_race_and_per_green_fallback() {
  on_batch_update_shard_awaited(["w10-fallback"], |[repo]| async move {
    seed_fallback_repo_on_shard(repo).await;
    let one_call_before = on_state(|state| {
      state
        .refusals
        .get(super::ONE_CALL_BUILDS)
        .copied()
        .unwrap_or(0)
    });
    // (a) Concurrent CAS race on `b1` while `[b1, b2]` are staged in push 1's `non_atomic_batch`.
    let req_1 = request(
      &[
        (FIRST, SECOND, b"refs/heads/b1"),
        (FIRST, SECOND, b"refs/heads/b2"),
      ],
      CAPABILITIES,
      empty_pack(),
    );
    let (mut push_1, mut dec_1) = on_state(|state| {
      let (_, mut push_1) = started(state, repo);
      push_1.input(state, &req_1).unwrap();
      push_1.end(state).unwrap();
      let mut dec_1 = take_ready_deciding(state, &mut push_1);
      while !step_direct_server_judge(state, &mut push_1, &mut dec_1, false) {}
      (push_1, dec_1)
    });
    let race_req = request(
      &[(FIRST, SECOND, b"refs/heads/b1")],
      CAPABILITIES,
      empty_pack(),
    );
    let race_rec = pushed_awaited(repo, &race_req).await;
    assert_eq!(reasons(&race_rec), vec![b"ok".to_vec()]);

    let (rec_1, fallbacks_after_a, b2_files) = on_state(|state| {
      dec_1.flush_non_atomic(
        state,
        (&push_1.principal, push_1.session.hidden(), &push_1.waits),
        &mut push_1.admission,
      );
      dec_1.ahead.give_back(state);
      dec_1.sealed.abandon(state);
      let late = dec_1.non_atomic_batch.take_late_declined();
      dec_1
        .non_atomic_batch
        .release_admission(&mut push_1.admission);
      let mut received = dec_1.deciding.received();
      super::apply_late_declined(&mut received, late);
      let fallbacks = state
        .refusals
        .get(super::NON_ATOMIC_BATCH_FALLBACKS)
        .copied()
        .unwrap_or(0);
      (received, fallbacks, files(state, repo, "b2"))
    });
    dropped_in_a_step(push_1);
    assert_eq!(
      reasons(&rec_1),
      vec![b"failed to update ref".to_vec(), b"ok".to_vec()],
      "only raced b1 fails; sibling b2 commits"
    );
    assert!(fallbacks_after_a >= 1);
    assert_eq!(b2_files, vec![("text".to_owned(), text(true))]);

    // (b) Per-green `push_sealed` refusal (`fenced_greens`) triggers clean per-ref fallback.
    on_state(|state| {
      let b3 = state
        .db
        .partition()
        .repositories()
        .branch(repo, "b3")
        .expect("b3");
      crate::green_ready::made_now(state, b3);
      state.fenced_greens.insert(
        b3,
        crate::merge_service::GreenFence::ContentMissing { version: 1 },
      );
    });
    let req_2 = request(
      &[
        (FIRST, SECOND, b"refs/heads/main"),
        (FIRST, SECOND, b"refs/heads/b3"),
        ("", SECOND, b"refs/heads/b4"),
      ],
      CAPABILITIES,
      empty_pack(),
    );
    let rec_2 = pushed_awaited(repo, &req_2).await;
    let (fallbacks_after_b, one_call_after, main_files, b4_bound) = on_state(|state| {
      (
        state
          .refusals
          .get(super::NON_ATOMIC_BATCH_FALLBACKS)
          .copied()
          .unwrap_or(0),
        state
          .refusals
          .get(super::ONE_CALL_BUILDS)
          .copied()
          .unwrap_or(0),
        files(state, repo, "main"),
        bound(state, repo, "b4"),
      )
    });
    assert_eq!(
      reasons(&rec_2),
      vec![
        b"ok".to_vec(),
        b"failed to update ref".to_vec(),
        b"ok".to_vec()
      ],
      "batch refusal falls back per-ref: main and b4 land, only fenced b3 fails"
    );
    assert!(fallbacks_after_b > fallbacks_after_a);
    assert_eq!(
      one_call_after, one_call_before,
      "B6 invariant: non-atomic batch fallback must never run synchronous one-call verdict builds"
    );
    assert_eq!(main_files, vec![("text".to_owned(), text(true))]);
    assert!(b4_bound);
  });
}

/// Runs a multi-batch pipelined push on a daemon of `shards` shards and returns its landed files.
fn pipelined_files_on_shards(
  shards: u16,
  name: &'static str,
  req: Vec<u8>,
) -> Vec<(String, Vec<u8>)> {
  let store = crate::test_store::TestStore::start(name);
  let handle = store.handle();
  let daemon = crate::daemon::audit_daemon_of_configured(shards, move |config| {
    config.vcs_disk = Some(handle);
    config.blake3_bytes_per_second = 512 * 1024;
  });
  crate::test_store::keep_landed(&daemon);
  let repo = git_repository_on(&daemon, name);
  let (rec, ..) = run_pipelined_paced(&daemon, repo, req, 2048, 0);
  assert_eq!(reasons(&rec), vec![b"ok".to_vec()]);
  let landed = crate::daemon::observe_first(&daemon, move |state| files(state, repo, "main"));
  daemon.stop();
  landed
}

/// Wave-10 persistent [`super::verify_pool::GitVerifyPool`] multi-shard parity, mid-flight drop,
/// and corrupt-pack fail-fast gate (R2, R8, R9):
/// Do:
///   (a) run a multi-batch pack through `input_pipelined` + `end_pipelined` on `shards = 1`, `2`,
///       and `4`, comparing landed files byte for byte;
///   (b) start a pipelined push on a 4-shard daemon, dispatch >= 1 batch into `GitVerifyPool`, and
///       drop `ReceivePack` mid-flight without calling `end_pipelined`;
///   (c) push a corrupt (bit-flipped) pack through `input_pipelined` + `end_pipelined` on a
///       4-shard daemon.
/// Expect: (a) byte-identical landed files across 1, 2, and 4 shards (R8); (b) mid-flight drop
/// shuts down remote workers cleanly with zero hang on `daemon.stop()`; (c) corrupt pack fails
/// fast with a typed unpack refusal and leaves `main` unbound.
#[test]
fn w10_verify_pool_mid_flight_drop_corrupt_pack_and_shard_counts() {
  let specs: Vec<(u32, usize)> = (0..12).map(|idx| (idx, 4096)).collect();
  let built = multi_blob_pack(&specs);
  let req = request(
    &[("", &built.tip.to_string(), b"refs/heads/main")],
    CAPABILITIES,
    &built.pack,
  );
  // (a) shards = 1, 2, 4 byte-exact parity.
  let files_1 = pipelined_files_on_shards(1, "w10-pool-s1", req.clone());
  let files_2 = pipelined_files_on_shards(2, "w10-pool-s2", req.clone());
  let files_4 = pipelined_files_on_shards(4, "w10-pool-s4", req.clone());
  assert_eq!(files_1, built.files);
  assert_eq!(files_2, built.files);
  assert_eq!(files_4, built.files);

  // (b) Hostile mid-flight drop on 4 shards: zero hang, zero orphaned workers.
  let store = crate::test_store::TestStore::start("w10-pool-hostile");
  let handle = store.handle();
  let daemon = crate::daemon::audit_daemon_of_configured(4, move |config| {
    config.vcs_disk = Some(handle);
    config.blake3_bytes_per_second = 512 * 1024;
  });
  crate::test_store::keep_landed(&daemon);
  let repo_drop = git_repository_on(&daemon, "w10-pool-drop");
  let repo_corrupt = git_repository_on(&daemon, "w10-pool-corrupt");
  let half = req.len() / 2;
  let req_drop = req.clone();
  let (drop_tx, drop_rx) = std::sync::mpsc::sync_channel(1);
  crate::daemon::observe_first(&daemon, move |_| {
    let task = slates_rt::futures::spawn(async move {
      let mut push = on_state(|state| started(state, repo_drop).1);
      let mut lender = crate::vcs_http::git::ThisShard;
      let _ = push.input_pipelined(&mut lender, &req_drop[..half]).await;
      dropped_in_a_step(push);
      let _ = drop_tx.send(());
    })
    .expect("spawn drop task");
    slates_rt::futures::detach(task).expect("detach");
  });
  drop_rx
    .recv_timeout(std::time::Duration::from_secs(30))
    .expect("mid-flight drop completed without hang");

  // (c) Corrupt pack (flipped checksum trailer byte) fails fast with typed refusal.
  let mut bad_req = req;
  if let Some(last) = bad_req.last_mut() {
    *last ^= 0xff;
  }
  let (rec_corrupt, ..) = run_pipelined_paced(&daemon, repo_corrupt, bad_req, 4096, 0);
  let corrupt_files =
    crate::daemon::observe_first(&daemon, move |state| files(state, repo_corrupt, "main"));
  daemon.stop();
  assert!(
    rec_corrupt.unpacked.as_ref().is_some_and(Result::is_err),
    "corrupt pack must fail fast with unpack error"
  );
  assert!(
    corrupt_files.is_empty(),
    "corrupt pack must leave main empty"
  );
}

/// Wave-10 R1 Blocker #2 gate (phantom-ref D/F poisoning):
/// Do: seed `main` at `FIRST`, then send one non-atomic push creating BOTH a valid ~4,200-char
/// git ref `refs/heads/foo/<21*200 x>` (exceeding `verbs::longest_name()`) and its sibling parent
/// `refs/heads/foo`.
/// Expect: the overly long descendant is declined immediately before `applied_refs` records it,
/// `refs/heads/foo` commits `ok`, and `foo` is bound in the repository.
#[test]
fn w10_r1_phantom_df_long_ref_does_not_poison_valid_sibling() {
  on_stored_shard_awaited(["w10-r1-df"], |[repo]| async move {
    let seed = request(
      &[("", FIRST, b"refs/heads/main")],
      CAPABILITIES,
      pack_of(scenario!("create").request),
    );
    assert_eq!(reasons(&pushed_awaited(repo, &seed).await), vec![b"ok"]);
    let long_tail = vec!["x".repeat(200); 21].join("/");
    let long_ref = format!("refs/heads/foo/{long_tail}");
    let push_req = request(
      &[
        ("", FIRST, long_ref.as_bytes()),
        ("", FIRST, b"refs/heads/foo"),
      ],
      CAPABILITIES,
      empty_pack(),
    );
    let rec = pushed_awaited(repo, &push_req).await;
    let got = reasons(&rec);
    assert_ne!(got.first().map(Vec::as_slice), Some(b"ok".as_slice()));
    assert_eq!(got.get(1).map(Vec::as_slice), Some(b"ok".as_slice()));
    let (foo_bound, long_bound) = on_state(|state| {
      (
        bound(state, repo, "foo"),
        bound(state, repo, &format!("foo/{long_tail}")),
      )
    });
    assert!(foo_bound, "valid sibling refs/heads/foo must commit");
    assert!(!long_bound, "invalid long descendant must stay unbound");
  });
}

/// Wave-10 R1 Blocker #3 gate (`Update -> Create` A-850/A-753 base sharing):
/// Do: seed `main` at `FIRST` (materialized at version 1), then push `UPDATE refs/heads/main`
/// (`FIRST -> SECOND`) alongside `CREATE refs/tags/v2` (`"" -> SECOND`) with `SECOND`'s pack in
/// one non-atomic push.
/// Expect: both refs succeed `ok`, `main` flushes before `v2` (never batched into one multi-ref
/// commit), and `v2`'s lineage origin branches directly from `(main, version 2)`.
#[test]
fn w10_r1_update_then_create_flushes_for_a850_base_sharing() {
  on_stored_shard_awaited(["w10-r1-a850"], |[repo]| async move {
    let seed = request(
      &[("", FIRST, b"refs/heads/main")],
      CAPABILITIES,
      pack_of(scenario!("create").request),
    );
    assert_eq!(reasons(&pushed_awaited(repo, &seed).await), vec![b"ok"]);
    let (main_green, before_commits, before_refs) = on_state(|state| {
      let main_green = state
        .db
        .partition()
        .repositories()
        .branch(repo, "main")
        .expect("main");
      crate::green_ready::made_now(state, main_green);
      (
        main_green,
        state
          .refusals
          .get(super::NON_ATOMIC_BATCH_COMMITS)
          .copied()
          .unwrap_or(0),
        state
          .refusals
          .get(super::NON_ATOMIC_BATCH_REFS)
          .copied()
          .unwrap_or(0),
      )
    });
    let req = request(
      &[
        (FIRST, SECOND, b"refs/heads/main"),
        ("", SECOND, b"refs/tags/v2"),
      ],
      CAPABILITIES,
      pack_of(scenario!("update").request),
    );
    let rec = pushed_awaited(repo, &req).await;
    assert_eq!(reasons(&rec), vec![b"ok".to_vec(), b"ok".to_vec()]);
    let (batch_commits, batch_refs, v2_origin) = on_state(|state| {
      let repos = state.db.partition().repositories();
      let v2_green = repos.branch(repo, "refs/tags/v2").expect("v2");
      let origin = repos.member(v2_green).map(|m| m.origin);
      (
        state
          .refusals
          .get(super::NON_ATOMIC_BATCH_COMMITS)
          .copied()
          .unwrap_or(0)
          .saturating_sub(before_commits),
        state
          .refusals
          .get(super::NON_ATOMIC_BATCH_REFS)
          .copied()
          .unwrap_or(0)
          .saturating_sub(before_refs),
        origin,
      )
    });
    assert_eq!(
      (batch_commits, batch_refs),
      (0, 0),
      "uncommitted Update bringing new commit SECOND must flush before Create v2"
    );
    assert_eq!(
      v2_origin,
      Some(slates_db::catalog::MemberOrigin::Branch {
        from: main_green,
        version: 2,
      }),
      "v2 must branch from (main, version 2) via A-850/A-753 holding_head"
    );
  });
}

/// Wave-10 R1 Blocker #1 gate (adaptive quantum pacing + kind reset + multi-batch create/delete
/// commits with Admission release):
/// Do: (a) drive `NonAtomicBatch::record_commit_timing` and `note_kind` through fast, slow, and
/// over-ceiling timings; (b) push 18 non-atomic tag creates then 18 non-atomic tag deletes on a
/// stored shard.
/// Expect: (a) batch limit ramps up smoothly (`<= 2x` per flush), shrinks immediately when over
/// target/ceiling, and resets to `initial_batch_limit()` on kind transitions; (b) all 18 creates
/// and all 18 deletes succeed across quantum-bounded batches without leaking `Admission` holds.
#[test]
fn w10_r1_non_atomic_batch_adaptive_quantum_pacing_and_kind_reset() {
  let init = super::initial_batch_limit();
  let mut batch = super::NonAtomicBatch::default();
  assert_eq!(batch.effective_limit(), init);
  batch.note_kind(super::BatchKind::CreateDeferred);
  batch.record_commit_timing(init, 50_000);
  let ramped = batch.effective_limit();
  assert_eq!(ramped, init.saturating_mul(2));
  batch.record_commit_timing(ramped, crate::config::STEP_QUANTUM_CEILING_NS + 100_000);
  assert!(batch.effective_limit() <= ramped / 2);
  batch.record_commit_timing(batch.effective_limit(), 20_000);
  let before_switch = batch.effective_limit();
  batch.note_kind(super::BatchKind::Delete);
  assert!(batch.effective_limit() <= init.min(before_switch.max(init)));

  on_stored_shard_awaited(["w10-r1-pace"], |[repo]| async move {
    let seed = request(
      &[("", FIRST, b"refs/heads/main")],
      CAPABILITIES,
      pack_of(scenario!("create").request),
    );
    assert_eq!(reasons(&pushed_awaited(repo, &seed).await), vec![b"ok"]);
    let tags: Vec<String> = (0..18).map(|idx| format!("refs/tags/p{idx:02}")).collect();
    let create_cmds: Vec<(&str, &str, &[u8])> =
      tags.iter().map(|t| ("", FIRST, t.as_bytes())).collect();
    let create_rec = pushed_awaited(repo, &request(&create_cmds, CAPABILITIES, empty_pack())).await;
    assert_eq!(reasons(&create_rec), vec![b"ok".to_vec(); 18]);
    let delete_cmds: Vec<(&str, &str, &[u8])> =
      tags.iter().map(|t| (FIRST, "", t.as_bytes())).collect();
    let delete_rec = pushed_awaited(repo, &request(&delete_cmds, CAPABILITIES, empty_pack())).await;
    assert_eq!(reasons(&delete_rec), vec![b"ok".to_vec(); 18]);
    let remaining: usize = on_state(|state| {
      tags
        .iter()
        .filter(|t| bound(state, repo, t.as_str()))
        .count()
    });
    assert_eq!(remaining, 0);
  });
}

/// Wave-10 R1 P3/P5 gate (`GitVerifyPool::clear_and_release` in-flight hold reclamation +
/// `shutdown()` resetting `initialized`):
/// Do: pump 2 groups into a manual worker's `in_rx` channel and push 1 completed `GitVerifyDone`
/// into `out_rx`, then call `clear_and_release(&mut admission)` WITHOUT draining `rxs`; verify
/// `ensure_workers` can re-initialize workers after `shutdown()`.
/// Expect: 100% of `admission.left()` is reclaimed immediately with zero leaked bytes, and
/// `shutdown()` resets `initialized` so subsequent `ensure_workers` restores remote workers.
#[test]
fn w10_r1_verify_pool_clear_and_release_reclaims_in_flight_holds_and_resets_shutdown() {
  let mut admission = slates_git::Admission::new(1 << 20);
  let (mut pool, mut rxs, out_tx) = make_manual_verify_pool(1, 1024);
  let seq = pool.push_test_batch(make_test_verify_groups(5, 128, &mut admission));
  assert!(pool.test_pump());
  let popped = rxs[0].try_recv().ok().flatten().expect("dispatched task");
  let verified = super::verify_pool::run_verify_group(popped.group);
  let done = super::verify_pool::GitVerifyDone {
    worker_idx: 0,
    batch_seq: seq,
    group_idx: popped.group_idx,
    weight: 128,
    verified,
  };
  assert!(out_tx.try_send(done).is_ok());
  assert!(admission.left() < (1 << 20));
  // Leave the remaining dispatched task inside `rxs[0]` and `done` inside `out_rx` untouched.
  pool.clear_and_release(&mut admission);
  assert_eq!(
    admission.left(),
    1 << 20,
    "clear_and_release must reclaim 100% of in-flight remote and out_rx admission holds"
  );
  assert!(!pool.has_remote_workers());

  let daemon = crate::daemon::audit_daemon_of(2);
  let reinit_workers = crate::daemon::observe_first(&daemon, |state| {
    let mut live_pool = super::verify_pool::GitVerifyPool::default();
    let meta = super::DispatchMeta {
      origin: state.shard,
      shards: state.shards.clone(),
      quantum_ns: state.config.step_quantum_ns(),
      quantum_slice_bytes: 4096,
      window_bytes: 4096,
      window_budget: 16384,
      group_bytes: 4096,
      format: slates_git::object_name::ObjectFormat::Sha1,
      room: 1 << 20,
    };
    live_pool.ensure_workers(&meta);
    let first = live_pool.has_remote_workers();
    live_pool.shutdown();
    let after_shutdown = live_pool.has_remote_workers();
    live_pool.ensure_workers(&meta);
    let after_reinit = live_pool.has_remote_workers();
    live_pool.shutdown();
    (first, after_shutdown, after_reinit)
  });
  daemon.stop();
  assert_eq!(reinit_workers, (true, false, true));
}

/// Wave-10 R1 P3 gate (policy-denied update skips `ahead_turn` and clears `self.preparing` before
/// a subsequent create):
/// Do: seed materialized `main` at `FIRST`, configure policy denying `Submit` on `refs/heads/main`,
/// and send one non-atomic push updating `refs/heads/main` (`FIRST -> SECOND`) and creating
/// `refs/heads/feat` (`"" -> SECOND`).
/// Expect: `main` is declined with `HOOK_DECLINED`, `feat` succeeds `ok`, and `UPDATE_SLICES`
/// stays 0 for the policy-denied update.
#[test]
fn w10_r1_policy_denied_update_skips_ahead_turn_and_clears_preparing() {
  on_stored_shard_awaited(["w10-r1-policy"], |[repo]| async move {
    let seed = request(
      &[("", FIRST, b"refs/heads/main")],
      CAPABILITIES,
      pack_of(scenario!("create").request),
    );
    assert_eq!(reasons(&pushed_awaited(repo, &seed).await), vec![b"ok"]);
    let before_slices = on_state(|state| {
      let main_green = state
        .db
        .partition()
        .repositories()
        .branch(repo, "main")
        .expect("main");
      crate::green_ready::made_now(state, main_green);
      set_policy(
        state,
        "w10-r1-policy",
        0,
        (
          vec![deny(PolicyRight::Submit, "refs/heads/main")],
          Vec::new(),
        ),
      );
      state
        .refusals
        .get(crate::repository::push::UPDATE_SLICES)
        .copied()
        .unwrap_or(0)
    });
    let req = request(
      &[
        (FIRST, SECOND, b"refs/heads/main"),
        ("", SECOND, b"refs/heads/feat"),
      ],
      CAPABILITIES,
      pack_of(scenario!("update").request),
    );
    let rec = pushed_awaited(repo, &req).await;
    let (after_slices, feat_bound) = on_state(|state| {
      (
        state
          .refusals
          .get(crate::repository::push::UPDATE_SLICES)
          .copied()
          .unwrap_or(0),
        bound(state, repo, "feat"),
      )
    });
    assert_eq!(
      reasons(&rec),
      vec![protected::HOOK_DECLINED.to_vec(), b"ok".to_vec()]
    );
    assert!(feat_bound);
    assert_eq!(
      after_slices, before_slices,
      "policy-denied update must not run judge_update_ahead"
    );
  });
}

/// Wave-10 R1 P4 gate (`SealedPush::prepared` retention across failed `admit` / `push_sealed`):
/// Do: seal a push containing `FIRST`, run `admission_turn` so its move is pre-admitted in
/// `SealedPush::prepared`, invoke `SealedPush::admit` with a 2-move batch whose second move names
/// a missing object (causing `admit` to return `Err`), then invoke `SealedPush::admit` for the
/// valid first move alone and call `restore_uncommitted_prepared` before admitting it again.
/// Expect: the failed 2-move `admit` restores the pre-admitted move, and subsequent single-move
/// `admit` calls succeed cleanly.
#[test]
fn w10_r1_sealed_push_retains_prepared_moves_across_failed_admit() {
  on_stored_shard_awaited(["w10-r1-prep"], |[repo]| async move {
    let seed = request(
      &[("", FIRST, b"refs/heads/main")],
      CAPABILITIES,
      pack_of(scenario!("create").request),
    );
    assert_eq!(reasons(&pushed_awaited(repo, &seed).await), vec![b"ok"]);
    let req = request(
      &[("", FIRST, b"refs/heads/other")],
      CAPABILITIES,
      empty_pack(),
    );
    let (push, mut dec) = on_state(|state| {
      let (_, mut push) = started(state, repo);
      push.input(state, &req).unwrap();
      push.end(state).unwrap();
      let dec = take_ready_deciding(state, &mut push);
      (push, dec)
    });
    let first_oid = named(FIRST);
    let missing_oid = named(SECOND);
    let (failed_batch_err, kept_after_partial_admit, retry_ok, kept_after_restore, restored_ok) =
      on_state(|state| {
        let key = super::unheld_key(repo);
        let mut admitting = None;
        let ns = state.config.step_quantum_ns();
        while !dec
          .sealed
          .admission_turn(state, (key, first_oid), (&mut admitting, ns), &push.waits)
        {}
        assert!(dec.sealed.has_prepared_for(first_oid));
        let batch_res = dec.sealed.admit(
          (&mut state.store, &mut state.vcs_stores),
          vec![(key, 1, Some(first_oid)), (key, 2, Some(missing_oid))],
        );
        let kept_after_partial = dec.sealed.has_prepared_for(first_oid);
        let retry_res = dec.sealed.admit(
          (&mut state.store, &mut state.vcs_stores),
          vec![(key, 1, Some(first_oid))],
        );
        dec.sealed.restore_uncommitted_prepared();
        let kept_after_restore = dec.sealed.has_prepared_for(first_oid);
        let restored_res = dec.sealed.admit(
          (&mut state.store, &mut state.vcs_stores),
          vec![(key, 1, Some(first_oid))],
        );
        dec.ahead.give_back(state);
        dec.sealed.abandon(state);
        (
          batch_res.is_err(),
          kept_after_partial,
          retry_res.is_ok(),
          kept_after_restore,
          restored_res.is_ok(),
        )
      });
    dropped_in_a_step(push);
    assert!(
      failed_batch_err,
      "batch containing missing object must fail"
    );
    assert!(
      kept_after_partial_admit,
      "partial admit failure must restore taken prepared move"
    );
    assert!(
      retry_ok,
      "single move must succeed after failed batch admit"
    );
    assert!(
      kept_after_restore,
      "restore_uncommitted_prepared must put uncommitted move back in prepared"
    );
    assert!(
      restored_ok,
      "subsequent admit must succeed with restored prepared move"
    );
  });
}

/// Stages every command of non-atomic push `req` in `dec.non_atomic_batch` without flushing yet.
fn stage_non_atomic_push(
  repo: RepositoryId,
  req: &[u8],
) -> (ReceivePack, Box<super::DecidingPush>) {
  on_state(|state| {
    let (_, mut push) = started(state, repo);
    push.input(state, req).unwrap();
    push.end(state).unwrap();
    let mut dec = take_ready_deciding(state, &mut push);
    while !step_direct_server_judge(state, &mut push, &mut dec, false) {}
    (push, dec)
  })
}

/// Flushes a staged non-atomic push, cleans up its admission/ahead/sealed state, and returns its
/// final wire-ordered `Received` report.
fn finish_staged_non_atomic_push(
  mut push: ReceivePack,
  mut dec: Box<super::DecidingPush>,
) -> slates_git::receive::Received {
  let received = on_state(|state| {
    dec.flush_non_atomic(
      state,
      (&push.principal, push.session.hidden(), &push.waits),
      &mut push.admission,
    );
    dec.ahead.give_back(state);
    dec.sealed.abandon(state);
    let late = dec.non_atomic_batch.take_late_declined();
    dec.non_atomic_batch.release_admission(&mut push.admission);
    let mut received = dec.deciding.received();
    super::apply_late_declined(&mut received, late);
    received
  });
  dropped_in_a_step(push);
  received
}

/// Seeds `repo` with `main` plus materialized `branches` at `FIRST` and indexes `SECOND`.
async fn seed_materialized_branches(repo: RepositoryId, branches: &[&str]) {
  let mut seed_specs: Vec<(&str, &str, Vec<u8>)> = vec![("", FIRST, b"refs/heads/main".to_vec())];
  for name in branches {
    seed_specs.push(("", FIRST, format!("refs/heads/{name}").into_bytes()));
  }
  let refs: Vec<(&str, &str, &[u8])> = seed_specs
    .iter()
    .map(|(old, new, name)| (*old, *new, name.as_slice()))
    .collect();
  let seed_1 = request(&refs, CAPABILITIES, pack_of(scenario!("create").request));
  assert_eq!(
    reasons(&pushed_awaited(repo, &seed_1).await),
    vec![b"ok".to_vec(); refs.len()]
  );
  let seed_2 = request(
    &[("", SECOND, b"refs/heads/seed-tip")],
    CAPABILITIES,
    pack_of(scenario!("update").request),
  );
  assert_eq!(
    reasons(&pushed_awaited(repo, &seed_2).await),
    vec![b"ok".to_vec()]
  );
  on_state(|state| {
    for name in core::iter::once("main").chain(branches.iter().copied()) {
      if let Some(green) = state.db.partition().repositories().branch(repo, name) {
        crate::green_ready::made_now(state, green);
      }
    }
  });
}

/// Wave-10 R2 Blocker #1 gate (staged Update/Delete live branch-binding CAS verification):
/// Do:
///   (a) stage `[UPDATE u_ret (FIRST->SECOND), UPDATE u_ret_sib (FIRST->SECOND)]`, concurrently
///       retire/delete `u_ret` before flush, then flush;
///   (b) stage `[UPDATE u_rec (FIRST->SECOND), UPDATE u_rec_sib (FIRST->SECOND)]`, concurrently
///       delete + recreate `u_rec` at `SECOND` before flush, then flush;
///   (c) stage `[DELETE d_rec (FIRST->""), DELETE d_rec_sib (FIRST->"")]`, concurrently delete +
///       recreate `d_rec` at `SECOND` (same version 1 on a brand-new green) before flush, then
///       flush.
/// Expect: in (a) `u_ret` is rejected `ng`, stays unbound, and its retired green's head does NOT
/// advance while `u_ret_sib` commits `ok`; in (b) `u_rec` is rejected `ng` with its old green
/// untouched while `u_rec_sib` commits `ok`; in (c) `d_rec` delete is rejected `ng` and the newly
/// recreated `d_rec` branch survives at `SECOND` while `d_rec_sib` is deleted `ok`.
#[test]
fn w10_r2_staged_update_and_delete_reject_concurrent_retire_and_recreate() {
  on_batch_update_shard_awaited(["w10-r2-cas"], |[repo]| async move {
    seed_materialized_branches(
      repo,
      &[
        "u_ret",
        "u_ret_sib",
        "u_rec",
        "u_rec_sib",
        "d_rec",
        "d_rec_sib",
      ],
    )
    .await;

    // (a) Concurrent retire during staged Update.
    let (u_ret_green, u_ret_head_before) = on_state(|state| {
      let green = state
        .db
        .partition()
        .repositories()
        .branch(repo, "u_ret")
        .expect("u_ret");
      (green, state.db.partition().green_head(green))
    });
    let req_a = request(
      &[
        (FIRST, SECOND, b"refs/heads/u_ret"),
        (FIRST, SECOND, b"refs/heads/u_ret_sib"),
      ],
      CAPABILITIES,
      empty_pack(),
    );
    let (push_a, dec_a) = stage_non_atomic_push(repo, &req_a);
    let del_a = request(
      &[(FIRST, "", b"refs/heads/u_ret")],
      CAPABILITIES,
      empty_pack(),
    );
    assert_eq!(reasons(&pushed_awaited(repo, &del_a).await), vec![b"ok"]);
    let rec_a = finish_staged_non_atomic_push(push_a, dec_a);
    assert_eq!(
      reasons(&rec_a),
      vec![b"failed to update ref".to_vec(), b"ok".to_vec()],
      "staged Update on concurrently retired branch must fail CAS while sibling commits"
    );
    let (u_ret_bound, u_ret_head_after, u_ret_sib_files) = on_state(|state| {
      (
        bound(state, repo, "u_ret"),
        state.db.partition().green_head(u_ret_green),
        files(state, repo, "u_ret_sib"),
      )
    });
    assert!(!u_ret_bound, "retired branch u_ret must stay unbound");
    assert_eq!(
      u_ret_head_after, u_ret_head_before,
      "retired orphaned green must never be mutated by staged Update"
    );
    assert_eq!(u_ret_sib_files, vec![("text".to_owned(), text(true))]);

    // (b) Concurrent delete + recreate during staged Update.
    let (u_rec_old_green, u_rec_old_head) = on_state(|state| {
      let green = state
        .db
        .partition()
        .repositories()
        .branch(repo, "u_rec")
        .expect("u_rec");
      (green, state.db.partition().green_head(green))
    });
    let req_b = request(
      &[
        (FIRST, SECOND, b"refs/heads/u_rec"),
        (FIRST, SECOND, b"refs/heads/u_rec_sib"),
      ],
      CAPABILITIES,
      empty_pack(),
    );
    let (push_b, dec_b) = stage_non_atomic_push(repo, &req_b);
    let del_b = request(
      &[(FIRST, "", b"refs/heads/u_rec")],
      CAPABILITIES,
      empty_pack(),
    );
    assert_eq!(reasons(&pushed_awaited(repo, &del_b).await), vec![b"ok"]);
    let recre_b = request(
      &[("", SECOND, b"refs/heads/u_rec")],
      CAPABILITIES,
      empty_pack(),
    );
    assert_eq!(reasons(&pushed_awaited(repo, &recre_b).await), vec![b"ok"]);
    let rec_b = finish_staged_non_atomic_push(push_b, dec_b);
    assert_eq!(
      reasons(&rec_b),
      vec![b"failed to update ref".to_vec(), b"ok".to_vec()],
      "staged Update on concurrently deleted+recreated branch must fail CAS"
    );
    let (u_rec_old_head_after, u_rec_new_green, u_rec_sib_files) = on_state(|state| {
      (
        state.db.partition().green_head(u_rec_old_green),
        state.db.partition().repositories().branch(repo, "u_rec"),
        files(state, repo, "u_rec_sib"),
      )
    });
    assert_eq!(u_rec_old_head_after, u_rec_old_head);
    assert!(u_rec_new_green.is_some() && u_rec_new_green != Some(u_rec_old_green));
    assert_eq!(u_rec_sib_files, vec![("text".to_owned(), text(true))]);

    // (c) Concurrent delete + recreate (at SECOND, version 1) during staged Delete.
    let req_c = request(
      &[
        (FIRST, "", b"refs/heads/d_rec"),
        (FIRST, "", b"refs/heads/d_rec_sib"),
      ],
      CAPABILITIES,
      empty_pack(),
    );
    let (push_c, dec_c) = stage_non_atomic_push(repo, &req_c);
    let del_c = request(
      &[(FIRST, "", b"refs/heads/d_rec")],
      CAPABILITIES,
      empty_pack(),
    );
    assert_eq!(reasons(&pushed_awaited(repo, &del_c).await), vec![b"ok"]);
    let recre_c = request(
      &[("", SECOND, b"refs/heads/d_rec")],
      CAPABILITIES,
      empty_pack(),
    );
    assert_eq!(reasons(&pushed_awaited(repo, &recre_c).await), vec![b"ok"]);
    let rec_c = finish_staged_non_atomic_push(push_c, dec_c);
    assert_eq!(
      reasons(&rec_c),
      vec![b"failed to update ref".to_vec(), b"ok".to_vec()],
      "staged Delete must reject CAS after concurrent delete+recreate at new commit"
    );
    let (d_rec_bound, d_rec_files, d_rec_sib_bound) = on_state(|state| {
      if let Some(green) = state.db.partition().repositories().branch(repo, "d_rec") {
        crate::green_ready::made_now(state, green);
      }
      (
        bound(state, repo, "d_rec"),
        files(state, repo, "d_rec"),
        bound(state, repo, "d_rec_sib"),
      )
    });
    assert!(
      d_rec_bound,
      "recreated d_rec branch must survive stale Delete"
    );
    assert_eq!(d_rec_files, vec![("text".to_owned(), text(true))]);
    assert!(!d_rec_sib_bound, "sibling delete d_rec_sib must succeed");
  });
}

/// Wave-10 R2 Blocker #2 gate (multi-update non-atomic batch fallback preserves B6
/// `ONE_CALL_BUILDS == 0` across both `plan`-stage and `landed_planned`-stage refusals):
/// Do:
///   (a) gate `e1` and `e2` with `WriteMode::Ask`, push both non-atomically so the 2-ref `Update`
///       batch fails in `plan` (`ApprovalRequired`) and falls back per-ref;
///   (b) stage `[ok_u (FIRST->SECOND), rej_u (FIRST->SECOND)]` and invalidate `rej_u`'s base so
///       both pass `plan`, `updates_taken` adopts `ok_u`, and `rej_u` fails in `judge()` inside
///       `landed_planned`, forcing verdict-buffer restoration and per-ref fallback.
/// Expect: in (a) both report `ng`, `NON_ATOMIC_BATCH_FALLBACKS` increments, and
/// `ONE_CALL_BUILDS == 0`; in (b) `ok_u` commits `ok` with `SECOND` content, `rej_u` reports `ng`,
/// `NON_ATOMIC_BATCH_FALLBACKS` increments, and `ONE_CALL_BUILDS == 0`.
#[test]
fn w10_r2_multi_update_fallback_preserves_zero_one_call_builds() {
  on_batch_update_shard_awaited(["w10-r2-fb"], |[repo]| async move {
    seed_materialized_branches(repo, &["e1", "e2", "ok_u", "rej_u"]).await;
    let (one_call_before, fallbacks_before) = on_state(|state| {
      for name in ["e1", "e2"] {
        let green = state
          .db
          .partition()
          .repositories()
          .branch(repo, name)
          .expect("branch");
        let op = slates_db::op::Op::VolumeWritePolicySet {
          id: green,
          policy: slates_db::catalog::WritePolicy {
            merge: slates_db::catalog::WriteMode::Ask,
            land: slates_db::catalog::WriteMode::Bypass,
            require_signed_merges: false,
          },
        };
        state.db.mutate(&mut state.segment, &op, 0).unwrap();
      }
      (
        state
          .refusals
          .get(super::ONE_CALL_BUILDS)
          .copied()
          .unwrap_or(0),
        state
          .refusals
          .get(super::NON_ATOMIC_BATCH_FALLBACKS)
          .copied()
          .unwrap_or(0),
      )
    });

    // (a) `plan`-stage refusal on both updates (`ApprovalRequired`).
    let req_a = request(
      &[
        (FIRST, SECOND, b"refs/heads/e1"),
        (FIRST, SECOND, b"refs/heads/e2"),
      ],
      CAPABILITIES,
      empty_pack(),
    );
    let rec_a = pushed_awaited(repo, &req_a).await;
    assert_eq!(
      reasons(&rec_a),
      vec![
        b"failed to update ref".to_vec(),
        b"failed to update ref".to_vec()
      ]
    );
    let (one_call_a, fallbacks_a) = on_state(|state| {
      (
        state
          .refusals
          .get(super::ONE_CALL_BUILDS)
          .copied()
          .unwrap_or(0),
        state
          .refusals
          .get(super::NON_ATOMIC_BATCH_FALLBACKS)
          .copied()
          .unwrap_or(0),
      )
    });
    assert!(fallbacks_a > fallbacks_before);
    assert_eq!(
      one_call_a, one_call_before,
      "plan-stage Update fallback must never invoke synchronous one-call builds"
    );

    // (b) `landed_planned`-stage refusal: stage `[ok_u, rej_u]` and invalidate `rej_u`'s base so
    // `plan` passes, `updates_taken` adopts `ok_u`, and `judge()` rejects `rej_u` with
    // `BaseUnavailable`.
    let req_b = request(
      &[
        (FIRST, SECOND, b"refs/heads/ok_u"),
        (FIRST, SECOND, b"refs/heads/rej_u"),
      ],
      CAPABILITIES,
      empty_pack(),
    );
    let (push_b, mut dec_b) = stage_non_atomic_push(repo, &req_b);
    if let Some(rej_entry) = dec_b.non_atomic_batch.entries.get_mut(1)
      && let crate::repository::push::BranchChange::Update { work, .. } = &mut rej_entry.planned.0
    {
      work.base = u64::MAX;
      work.id = [0xee; 32];
    }
    let rec_b = finish_staged_non_atomic_push(push_b, dec_b);
    let (one_call_b, fallbacks_b, ok_u_files) = on_state(|state| {
      (
        state
          .refusals
          .get(super::ONE_CALL_BUILDS)
          .copied()
          .unwrap_or(0),
        state
          .refusals
          .get(super::NON_ATOMIC_BATCH_FALLBACKS)
          .copied()
          .unwrap_or(0),
        files(state, repo, "ok_u"),
      )
    });
    assert_eq!(
      reasons(&rec_b),
      vec![b"ok".to_vec(), b"failed to update ref".to_vec()],
      "post-updates_taken landed_planned failure must restore ok_u buffers and commit ok_u cleanly"
    );
    assert!(fallbacks_b > fallbacks_a);
    assert_eq!(
      one_call_b, one_call_before,
      "landed_planned-stage Update fallback must preserve ONE_CALL_BUILDS == 0"
    );
    assert_eq!(ok_u_files, vec![("text".to_owned(), text(true))]);
  });
}

/// Wave-10 R2 P3 gate (`stage_non_atomic_and_pace` flushes prior homogeneous batch before
/// `note_kind` on `BatchKind` transitions):
/// Do: seed materialized `u1`, `u2` at `FIRST` with `SECOND` indexed, then send one non-atomic
/// push carrying 2 `CreateDeferred` tags (`c1`, `c2` at `FIRST`) followed by 2 `Update` branches
/// (`u1`, `u2` from `FIRST -> SECOND`) — 4 refs total, below `initial_batch_limit() == 5`.
/// Expect: all 4 refs commit `ok` across 2 separate homogeneous batch commits (`NON_ATOMIC_BATCH_COMMITS == 2`,
/// `NON_ATOMIC_BATCH_REFS == 4`), never mixed into 1 batch, with `ONE_CALL_BUILDS == 0`.
#[test]
fn w10_r2_batch_kind_transition_flushes_homogeneous_batch_before_note_kind() {
  on_batch_update_shard_awaited(["w10-r2-kind"], |[repo]| async move {
    seed_materialized_branches(repo, &["u1", "u2"]).await;
    let (before_commits, before_refs, before_one_call) = on_state(|state| {
      (
        state
          .refusals
          .get(super::NON_ATOMIC_BATCH_COMMITS)
          .copied()
          .unwrap_or(0),
        state
          .refusals
          .get(super::NON_ATOMIC_BATCH_REFS)
          .copied()
          .unwrap_or(0),
        state
          .refusals
          .get(super::ONE_CALL_BUILDS)
          .copied()
          .unwrap_or(0),
      )
    });
    let req = request(
      &[
        ("", FIRST, b"refs/tags/c1"),
        ("", FIRST, b"refs/tags/c2"),
        (FIRST, SECOND, b"refs/heads/u1"),
        (FIRST, SECOND, b"refs/heads/u2"),
      ],
      CAPABILITIES,
      empty_pack(),
    );
    let rec = pushed_awaited(repo, &req).await;
    assert_eq!(reasons(&rec), vec![b"ok".to_vec(); 4]);
    let (commits_delta, refs_delta, one_call_after, u1_files, u2_files) = on_state(|state| {
      (
        state
          .refusals
          .get(super::NON_ATOMIC_BATCH_COMMITS)
          .copied()
          .unwrap_or(0)
          .saturating_sub(before_commits),
        state
          .refusals
          .get(super::NON_ATOMIC_BATCH_REFS)
          .copied()
          .unwrap_or(0)
          .saturating_sub(before_refs),
        state
          .refusals
          .get(super::ONE_CALL_BUILDS)
          .copied()
          .unwrap_or(0),
        files(state, repo, "u1"),
        files(state, repo, "u2"),
      )
    });
    assert_eq!(
      (commits_delta, refs_delta),
      (2, 4),
      "CreateDeferred -> Update kind transition must flush prior homogeneous batch before note_kind"
    );
    assert_eq!(one_call_after, before_one_call);
    assert_eq!(u1_files, vec![("text".to_owned(), text(true))]);
    assert_eq!(u2_files, vec![("text".to_owned(), text(true))]);
  });
}

/// Wave-10 R3 P2 gate (`ServerJudge::planned` `Entry::Retire` live-binding CAS check):
/// Do: seed materialized `victim_old` and `slow` at `FIRST` with `SECOND` indexed; start an
/// `--atomic` push `[DELETE refs/heads/victim_old, UPDATE refs/heads/slow]`; advance cooperative
/// `Deciding::step` turns until both commands are judged (`dec.ahead.updates` populated before
/// `Appending`); concurrently `RetireBranch("victim_old")` and `BindBranch("innocent_new", green)`
/// on the same green; then run the remaining atomic append steps.
/// Expect: atomic push fails with `[ATOMIC_TRANSACTION_FAILED, ATOMIC_TRANSACTION_FAILED]` naming
/// `refs/heads/victim_old`, `innocent_new` survives bound to `victim_green` with `FIRST` content,
/// `victim_old` stays unbound, and `slow` stays untouched at `FIRST` (`green_head` unchanged).
#[test]
fn w10_r3_atomic_retire_rejects_concurrent_retire_and_rebind_cas() {
  on_stored_shard_awaited(["w10-r3-atomic-retire"], |[repo]| async move {
    seed_materialized_branches(repo, &["victim_old", "slow"]).await;
    let (victim_green, slow_green, slow_head_before) = on_state(|state| {
      let repositories = state.db.partition().repositories();
      let victim = repositories.branch(repo, "victim_old").expect("victim_old");
      let slow = repositories.branch(repo, "slow").expect("slow");
      (victim, slow, state.db.partition().green_head(slow))
    });
    let req = request(
      &[
        (FIRST, "", b"refs/heads/victim_old"),
        (FIRST, SECOND, b"refs/heads/slow"),
      ],
      ATOMIC,
      empty_pack(),
    );
    let (push, received) = on_state(|state| {
      let (_, mut push) = started(state, repo);
      push.input(state, &req).unwrap();
      push.end(state).unwrap();
      let mut dec = take_ready_deciding(state, &mut push);
      let mut done = false;
      while !done && dec.ahead.tried.is_none() {
        done = step_direct_server_judge(state, &mut push, &mut dec, false);
      }
      assert!(
        !done,
        "atomic push must still be before Appending when both commands finish judging"
      );
      let retired = dispatch(
        state,
        1,
        &owner(),
        RequestBody::RetireBranch {
          repository: "w10-r3-atomic-retire".to_owned(),
          name: "victim_old".to_owned(),
        },
      );
      assert!(matches!(retired, ReplyBody::Acknowledged), "{retired:?}");
      let rebound = dispatch(
        state,
        1,
        &owner(),
        RequestBody::BindBranch {
          repository: "w10-r3-atomic-retire".to_owned(),
          name: "innocent_new".to_owned(),
          green: super::to_wire_volume(victim_green),
        },
      );
      assert!(matches!(rebound, ReplyBody::Acknowledged), "{rebound:?}");
      while !step_direct_server_judge(state, &mut push, &mut dec, false) {}
      dec.ahead.give_back(state);
      dec.sealed.abandon(state);
      dec.non_atomic_batch.release_admission(&mut push.admission);
      (push, dec.deciding.received())
    });
    dropped_in_a_step(push);
    assert_eq!(
      reasons(&received),
      [ATOMIC_TRANSACTION_FAILED, ATOMIC_TRANSACTION_FAILED],
      "atomic DELETE must reject with Moved when target green was concurrently retired and rebound"
    );
    assert_first_line_names(&received, b"refs/heads/victim_old");
    let (old_bound, new_green, new_files, slow_head_after, slow_files) = on_state(|state| {
      (
        bound(state, repo, "victim_old"),
        state
          .db
          .partition()
          .repositories()
          .branch(repo, "innocent_new"),
        files(state, repo, "innocent_new"),
        state.db.partition().green_head(slow_green),
        files(state, repo, "slow"),
      )
    });
    assert!(!old_bound, "retired victim_old must stay unbound");
    assert_eq!(
      new_green,
      Some(victim_green),
      "rebound innocent_new must survive intact on victim_green"
    );
    assert_eq!(new_files, vec![("text".to_owned(), text(false))]);
    assert_eq!(
      slow_head_after, slow_head_before,
      "atomic transaction rollback must leave sibling slow untouched"
    );
    assert_eq!(slow_files, vec![("text".to_owned(), text(false))]);
  });
}

/// Runs a non-atomic push directly on the shard with pre-seeded `NonAtomicBatch` pacing state and
/// returns `(received, (last_kind, ema_ns_per_ref, batch_limit))` right after stepping completes.
fn run_paced_non_atomic_push(
  repo: RepositoryId,
  req: &[u8],
  seed: (Option<super::BatchKind>, u64, usize),
  assert_sync_refs: &[&[u8]],
) -> (
  slates_git::receive::Received,
  (Option<super::BatchKind>, u64, usize),
) {
  let (push, dec, snapshot) = on_state(|state| {
    let (_, mut push) = started(state, repo);
    push.input(state, req).unwrap();
    push.end(state).unwrap();
    let mut dec = take_ready_deciding(state, &mut push);
    for name in assert_sync_refs {
      assert!(
        dec.non_atomic_batch.must_commit_sync(name),
        "expected sync bypass on {}",
        String::from_utf8_lossy(name)
      );
    }
    dec.non_atomic_batch.last_kind = seed.0;
    dec.non_atomic_batch.ema_ns_per_ref = seed.1;
    dec.non_atomic_batch.batch_limit = seed.2;
    while !step_direct_server_judge(state, &mut push, &mut dec, false) {}
    let snapshot = (
      dec.non_atomic_batch.last_kind,
      dec.non_atomic_batch.ema_ns_per_ref,
      dec.non_atomic_batch.batch_limit,
    );
    (push, dec, snapshot)
  });
  (finish_staged_non_atomic_push(push, dec), snapshot)
}

/// Wave-10 R3 P3 gate (`must_commit_non_atomic_sync` bypass must not contaminate `NonAtomicBatch`
/// timing/limit for another `BatchKind`, while normal homogeneous staged flushes still pace):
/// Do:
///   (a) seed `NonAtomicBatch` with `last_kind = Some(BatchKind::Update)`, `ema = 1`, `limit = 1`
///       and run an intra-push D/F sync-bypass pair `[DELETE df_a, CREATE df_a/child]`;
///   (b) seed `last_kind = Some(BatchKind::Update)`, `ema = u64::MAX / 4`, `limit = 1` and run a
///       second sync-bypass pair `[DELETE df_b, CREATE df_b/child]`;
///   (c) non-vacuity check: seed `last_kind = Some(BatchKind::Update)`, `ema = 1`, `limit = 1`
///       and run a normal homogeneous staged `Update` `[UPDATE u1]`.
/// Expect: in (a) and (b), sync bypass commits `ok` without altering `(last_kind, ema, limit)`;
/// in (c), normal staged flush commits `ok` and updates `(ema, limit)` from `(1, 1)` on every host
/// speed.
#[test]
fn w10_r3_sync_bypass_does_not_contaminate_non_atomic_batch_timing() {
  on_batch_update_shard_awaited(["w10-r3-sync-timing"], |[repo]| async move {
    seed_materialized_branches(repo, &["df_a", "df_b", "u1"]).await;

    let req_a = request(
      &[
        (FIRST, "", b"refs/heads/df_a"),
        ("", FIRST, b"refs/heads/df_a/child"),
      ],
      CAPABILITIES,
      empty_pack(),
    );
    let (rec_a, snap_a) = run_paced_non_atomic_push(
      repo,
      &req_a,
      (Some(super::BatchKind::Update), 1, 1),
      &[b"refs/heads/df_a", b"refs/heads/df_a/child"],
    );
    assert_eq!(reasons(&rec_a), vec![b"ok".to_vec(); 2]);
    assert_eq!(
      snap_a,
      (Some(super::BatchKind::Update), 1, 1),
      "fast D/F sync bypass must not raise another BatchKind's batch_limit or alter its EMA"
    );

    let sentinel_ema = u64::MAX / 4;
    let req_b = request(
      &[
        (FIRST, "", b"refs/heads/df_b"),
        ("", FIRST, b"refs/heads/df_b/child"),
      ],
      CAPABILITIES,
      empty_pack(),
    );
    let (rec_b, snap_b) = run_paced_non_atomic_push(
      repo,
      &req_b,
      (Some(super::BatchKind::Update), sentinel_ema, 1),
      &[b"refs/heads/df_b", b"refs/heads/df_b/child"],
    );
    assert_eq!(reasons(&rec_b), vec![b"ok".to_vec(); 2]);
    assert_eq!(
      snap_b,
      (Some(super::BatchKind::Update), sentinel_ema, 1),
      "D/F sync bypass must not pull down another BatchKind's high EMA"
    );

    let req_c = request(
      &[(FIRST, SECOND, b"refs/heads/u1")],
      CAPABILITIES,
      empty_pack(),
    );
    let (rec_c, snap_c) =
      run_paced_non_atomic_push(repo, &req_c, (Some(super::BatchKind::Update), 1, 1), &[]);
    assert_eq!(reasons(&rec_c), vec![b"ok".to_vec()]);
    assert_eq!(snap_c.0, Some(super::BatchKind::Update));
    assert_ne!(
      (snap_c.1, snap_c.2),
      (1, 1),
      "normal homogeneous staged flush at batch_limit == 1 must still drive record_commit_timing"
    );
  });
}

/// Builds a two-commit chain `(c1, c2)` and a single pack carrying both commits and their trees.
fn two_commit_pack() -> (String, String, Vec<u8>) {
  let (c1, mut objs) = flat_commit(1, "c1", None);
  let (c2, objs2) = flat_commit(1, "c2", Some(c1));
  objs.extend(objs2);
  (c1.to_string(), c2.to_string(), pack_of_objects(&objs))
}

/// Returns `(main_green, member_origin_of_branch)` for `branch` in `repo`.
fn main_and_origin(
  repo: RepositoryId,
  branch: &str,
) -> (
  slates_db::catalog::VolumeId,
  Option<slates_db::catalog::MemberOrigin>,
) {
  on_state(|state| {
    let repos = state.db.partition().repositories();
    let main_green = repos.branch(repo, "main").expect("main");
    let green = repos.branch(repo, branch).expect("branch");
    (main_green, repos.member(green).map(|m| m.origin))
  })
}

/// Festival #7 regression (a1): exact `git-git.git` unborn-default shape (`alias` + unborn default
/// `main` at the same commit `c1`, followed by `next` at `c2` in one non-atomic push).
async fn assert_unborn_default_same_commit_then_create(repo: RepositoryId) {
  let (c1, c2, pack) = two_commit_pack();
  let req = request(
    &[
      ("", c1.as_str(), b"refs/heads/alias"),
      ("", c1.as_str(), b"refs/heads/main"),
      ("", c2.as_str(), b"refs/heads/next"),
    ],
    CAPABILITIES,
    &pack,
  );
  let rec = pushed_awaited(repo, &req).await;
  assert_eq!(
    reasons(&rec),
    vec![b"ok".to_vec(); 3],
    "alias, unborn default main, and subsequent create next must all commit ok"
  );
  let (main_green, next_origin) = main_and_origin(repo, "next");
  assert_eq!(
    next_origin,
    Some(slates_db::catalog::MemberOrigin::Branch {
      from: main_green,
      version: 1,
    }),
    "next must branch from materialized (main, version 1), never stale unborn version 0"
  );
  let next_files = on_state(|state| files(state, repo, "next"));
  assert_eq!(next_files, vec![("f00000".to_owned(), b"c2 0\n".to_vec())]);
}

/// Festival #7 sibling (a2): unborn default `main` bringing unindexed `c1` followed by `copy`
/// creating at `c2` which is already indexed on an owing non-default branch `seed`.
async fn assert_unborn_default_then_indexed_owing_create(repo: RepositoryId) {
  let (c1, c2, pack) = two_commit_pack();
  let seed = request(
    &[("", c2.as_str(), b"refs/heads/seed")],
    CAPABILITIES,
    &pack,
  );
  assert_eq!(reasons(&pushed_awaited(repo, &seed).await), vec![b"ok"]);
  let req = request(
    &[
      ("", c1.as_str(), b"refs/heads/main"),
      ("", c2.as_str(), b"refs/heads/copy"),
    ],
    CAPABILITIES,
    empty_pack(),
  );
  let rec = pushed_awaited(repo, &req).await;
  assert_eq!(
    reasons(&rec),
    vec![b"ok".to_vec(); 2],
    "unborn default main and subsequent create copy at indexed-owing c2 must both commit ok"
  );
  let (main_green, copy_origin) = main_and_origin(repo, "copy");
  assert_eq!(
    copy_origin,
    Some(slates_db::catalog::MemberOrigin::Branch {
      from: main_green,
      version: 1,
    }),
    "copy must branch from materialized (main, version 1)"
  );
}

/// Festival #7 sibling (b): `Update main (c1 -> c2)` where `c2` is already indexed on an owing
/// branch `owing_side`, followed by `Create refs/tags/v2` at `c2` in the same non-atomic push.
async fn assert_update_to_indexed_owing_commit_flushes_before_create(repo: RepositoryId) {
  let (c1, c2, pack) = two_commit_pack();
  let seed = request(
    &[
      ("", c1.as_str(), b"refs/heads/main"),
      ("", c2.as_str(), b"refs/heads/owing_side"),
    ],
    CAPABILITIES,
    &pack,
  );
  assert_eq!(reasons(&pushed_awaited(repo, &seed).await), vec![b"ok"; 2]);
  on_state(|state| {
    let main_green = state
      .db
      .partition()
      .repositories()
      .branch(repo, "main")
      .expect("main");
    crate::green_ready::made_now(state, main_green);
  });
  let req = request(
    &[
      (c1.as_str(), c2.as_str(), b"refs/heads/main"),
      ("", c2.as_str(), b"refs/tags/v2"),
    ],
    CAPABILITIES,
    empty_pack(),
  );
  let rec = pushed_awaited(repo, &req).await;
  assert_eq!(reasons(&rec), vec![b"ok".to_vec(); 2]);
  let (main_green, v2_origin) = main_and_origin(repo, "refs/tags/v2");
  assert_eq!(
    v2_origin,
    Some(slates_db::catalog::MemberOrigin::Branch {
      from: main_green,
      version: 2,
    }),
    "v2 must branch from (main, version 2) even when c2 was already indexed on owing_side"
  );
}

/// Wave-10 Festival #7 regression gate (unborn-default `UpdateDeferred` sync commit and
/// `BatchKind` pre-judge flush):
/// Do: run three non-atomic pushes covering (a1) `alias` + unborn default `main` at same `c1` +
/// `next` at `c2` (exact `git-git.git` shape), (a2) unborn default `main` at `c1` + `copy` at
/// already-indexed-owing `c2`, and (b) `Update main (c1 -> c2)` (with `c2` indexed on owing
/// `owing_side`) + `Create refs/tags/v2` at `c2`.
/// Expect: every ref commits `ok`, `next` and `copy` branch from `(main, version 1)` (never failing
/// with `failed to update ref` against stale unborn version 0), `v2` branches from `(main, version 2)`,
/// and `ONE_CALL_BUILDS == 0`.
#[test]
fn w10_festival7_unborn_default_and_kind_transition_flush_before_create() {
  on_stored_shard_awaited(
    ["w10-f7-same", "w10-f7-owing", "w10-f7-upd"],
    |[repo_a1, repo_a2, repo_b]| async move {
      let one_call_before = on_state(|state| {
        state
          .refusals
          .get(super::ONE_CALL_BUILDS)
          .copied()
          .unwrap_or(0)
      });
      assert_unborn_default_same_commit_then_create(repo_a1).await;
      assert_unborn_default_then_indexed_owing_create(repo_a2).await;
      assert_update_to_indexed_owing_commit_flushes_before_create(repo_b).await;
      let one_call_after = on_state(|state| {
        state
          .refusals
          .get(super::ONE_CALL_BUILDS)
          .copied()
          .unwrap_or(0)
      });
      assert_eq!(one_call_after, one_call_before);
    },
  );
}

/// Materializes `branch` in `repo` synchronously on the test shard.
fn materialize_branch(repo: RepositoryId, branch: &str) {
  on_state(|state| {
    let green = state
      .db
      .partition()
      .repositories()
      .branch(repo, branch)
      .expect("branch");
    crate::green_ready::made_now(state, green);
  });
}

/// Commits and packs for the R5 deleted-default-branch Cases 9A and 9B.
struct DeletedDefaultFixture {
  c1: String,
  c2: String,
  o1: String,
  o3: String,
  c1_pack: Vec<u8>,
  seed_9b_pack: Vec<u8>,
  c2_pack: Vec<u8>,
  o1_pack: Vec<u8>,
}

/// Builds commits (`c1 -> c2`, unrelated `o1 -> o2 -> o3`) and packs for Cases 9A and 9B.
fn deleted_default_fixture() -> DeletedDefaultFixture {
  let (c1, objs_c1) = flat_commit(1, "c1", None);
  let (c2, objs_c2) = flat_commit(1, "c2", Some(c1));
  let (o1, objs_o1) = flat_commit(1, "o1", None);
  let (o2, objs_o2) = flat_commit(1, "o2", Some(o1));
  let (o3, objs_o3) = flat_commit(1, "o3", Some(o2));
  let c1_pack = pack_of_objects(&objs_c1);
  let mut seed_9b_objs = objs_c1;
  seed_9b_objs.extend(objs_o1.clone());
  seed_9b_objs.extend(objs_o2);
  seed_9b_objs.extend(objs_o3);
  DeletedDefaultFixture {
    c1: c1.to_string(),
    c2: c2.to_string(),
    o1: o1.to_string(),
    o3: o3.to_string(),
    c1_pack,
    seed_9b_pack: pack_of_objects(&seed_9b_objs),
    c2_pack: pack_of_objects(&objs_c2),
    o1_pack: pack_of_objects(&objs_o1),
  }
}

/// R5 Case 9A: deleted default branch `main` re-created at already-indexed `c1` (from materialized
/// `side`, so `has_uncommitted_new_commit == false`) followed by creating `orphan` at unrelated `o1`
/// in one non-atomic push.
async fn assert_recreate_deleted_default_from_side_then_orphan(repo: RepositoryId) {
  let fix = deleted_default_fixture();
  let seed = request(
    &[
      ("", fix.c1.as_str(), b"refs/heads/main"),
      ("", fix.c1.as_str(), b"refs/heads/side"),
    ],
    CAPABILITIES,
    &fix.c1_pack,
  );
  assert_eq!(reasons(&pushed_awaited(repo, &seed).await), vec![b"ok"; 2]);
  materialize_branch(repo, "side");
  let retire = request(
    &[(fix.c1.as_str(), "", b"refs/heads/main")],
    CAPABILITIES,
    empty_pack(),
  );
  assert_eq!(reasons(&pushed_awaited(repo, &retire).await), vec![b"ok"]);
  assert!(!on_state(|state| bound(state, repo, "main")));
  let req = request(
    &[
      ("", fix.c1.as_str(), b"refs/heads/main"),
      ("", fix.o1.as_str(), b"refs/heads/orphan"),
    ],
    CAPABILITIES,
    &fix.o1_pack,
  );
  let rec = pushed_awaited(repo, &req).await;
  assert_eq!(
    reasons(&rec),
    vec![b"ok".to_vec(); 2],
    "Case 9A: re-creating deleted default main and creating orphan must both commit ok"
  );
  let (main_green, orphan_origin) = main_and_origin(repo, "orphan");
  assert_eq!(
    orphan_origin,
    Some(slates_db::catalog::MemberOrigin::Branch {
      from: main_green,
      version: 1,
    }),
    "Case 9A: orphan must branch from re-created (main, version 1)"
  );
  let orphan_files = on_state(|state| files(state, repo, "orphan"));
  assert_eq!(
    orphan_files,
    vec![("f00000".to_owned(), b"o1 0\n".to_vec())]
  );
}

/// R5 Case 9B: deleted default branch `main` re-created at new commit `c2` (gen 2, so
/// `has_uncommitted_new_commit == true`) followed by creating `copy` at already-indexed-owing `o3`
/// (gen 3, so `target_indexed == true`) in one non-atomic push.
async fn assert_recreate_deleted_default_new_commit_then_indexed_owing_create(repo: RepositoryId) {
  let fix = deleted_default_fixture();
  let seed = request(
    &[
      ("", fix.c1.as_str(), b"refs/heads/main"),
      ("", fix.c1.as_str(), b"refs/heads/side"),
      ("", fix.o3.as_str(), b"refs/heads/owing_seed"),
    ],
    CAPABILITIES,
    &fix.seed_9b_pack,
  );
  assert_eq!(reasons(&pushed_awaited(repo, &seed).await), vec![b"ok"; 3]);
  materialize_branch(repo, "side");
  let retire = request(
    &[(fix.c1.as_str(), "", b"refs/heads/main")],
    CAPABILITIES,
    empty_pack(),
  );
  assert_eq!(reasons(&pushed_awaited(repo, &retire).await), vec![b"ok"]);
  assert!(on_state(|state| {
    let owing_seed = state
      .db
      .partition()
      .repositories()
      .branch(repo, "owing_seed")
      .expect("owing_seed");
    !bound(state, repo, "main") && state.greens.is_owing(&owing_seed)
  }));
  let req = request(
    &[
      ("", fix.c2.as_str(), b"refs/heads/main"),
      ("", fix.o3.as_str(), b"refs/heads/copy"),
    ],
    CAPABILITIES,
    &fix.c2_pack,
  );
  let rec = pushed_awaited(repo, &req).await;
  assert_eq!(
    reasons(&rec),
    vec![b"ok".to_vec(); 2],
    "Case 9B: re-creating deleted default main at new c2 and creating copy at owing o3 must both commit ok"
  );
  let (main_green, copy_origin) = main_and_origin(repo, "copy");
  assert_eq!(
    copy_origin,
    Some(slates_db::catalog::MemberOrigin::Branch {
      from: main_green,
      version: 1,
    }),
    "Case 9B: copy must branch from re-created (main, version 1)"
  );
  let copy_files = on_state(|state| files(state, repo, "copy"));
  assert_eq!(copy_files, vec![("f00000".to_owned(), b"o3 0\n".to_vec())]);
}

/// Wave-10 R5 regression gate (re-creating a previously deleted default branch via
/// `BranchChange::CreateDeferred` must commit synchronously in
/// `ServerJudge::must_commit_non_atomic_sync`):
/// Do: run Case 9A (deleted default `main` re-created at indexed `c1` from materialized `side`
/// with `Create orphan`) and Case 9B (deleted default `main` re-created at new `c2` with
/// `Create copy` at indexed-owing `o3`) in single non-atomic pushes.
/// Expect: every ref commits `ok`, both `orphan` and `copy` branch from re-created
/// `MemberOrigin::Branch { from: main_green, version: 1 }`, files match, and
/// `ONE_CALL_BUILDS == 0`.
#[test]
fn w10_r5_recreate_deleted_default_branch_commits_sync_before_create() {
  on_stored_shard_awaited(
    ["w10-r5-case9a", "w10-r5-case9b"],
    |[repo_9a, repo_9b]| async move {
      let one_call_before = on_state(|state| {
        state
          .refusals
          .get(super::ONE_CALL_BUILDS)
          .copied()
          .unwrap_or(0)
      });
      assert_recreate_deleted_default_from_side_then_orphan(repo_9a).await;
      assert_recreate_deleted_default_new_commit_then_indexed_owing_create(repo_9b).await;
      let one_call_after = on_state(|state| {
        state
          .refusals
          .get(super::ONE_CALL_BUILDS)
          .copied()
          .unwrap_or(0)
      });
      assert_eq!(one_call_after, one_call_before);
    },
  );
}

/// Builds a single-file commit naming `f.txt` with `blob` over optional `parent`: returns its id
/// and objects (`commit`, `tree`, `blob`).
fn single_blob_commit(
  blob: &[u8],
  word: &str,
  parent: Option<ObjectId>,
) -> (ObjectId, Vec<(slates_git::object_name::Kind, Vec<u8>)>) {
  use slates_git::object_name::{Kind, name_of};
  let blob_id = name_of(ObjectFormat::Sha1, Kind::Blob, blob).expect("blob id");
  let mut tree = b"100644 f.txt\0".to_vec();
  tree.extend_from_slice(blob_id.as_bytes());
  let tree_id = name_of(ObjectFormat::Sha1, Kind::Tree, &tree).expect("tree id");
  let parent_line = parent
    .map(|id| format!("parent {id}\n"))
    .unwrap_or_default();
  let commit = format!(
    "tree {tree_id}\n{parent_line}author A <a@example.com> 1700000000 +0000\n\
     committer A <a@example.com> 1700000000 +0000\n\n{word}\n"
  )
  .into_bytes();
  let commit_id = name_of(ObjectFormat::Sha1, Kind::Commit, &commit).expect("commit id");
  (
    commit_id,
    vec![
      (Kind::Commit, commit),
      (Kind::Tree, tree),
      (Kind::Blob, blob.to_vec()),
    ],
  )
}

/// Counters captured across a multi-branch materialized update push.
struct MaterializedUpdateCounts {
  reasons: Vec<Vec<u8>>,
  batch_commits: u64,
  batch_refs: u64,
  one_call_builds: u64,
  landing_step_works: u64,
  landing_step_ns: u64,
  work_byte_cap: u64,
}

/// Seeds `branches` at a `payload_bytes`-sized `f.txt` commit, materializes every branch, and
/// pushes a non-atomic update replacing `f.txt` across all `branches`.
async fn push_materialized_large_file_updates(
  repo: RepositoryId,
  branches: &[&str],
  payload_bytes: usize,
) -> MaterializedUpdateCounts {
  let before_blob = vec![b'a'; payload_bytes];
  let after_blob = vec![b'b'; payload_bytes];
  let (c1, objs1) = single_blob_commit(&before_blob, "c1", None);
  let (c2, objs2) = single_blob_commit(&after_blob, "c2", Some(c1));
  let c1_hex = c1.to_string();
  let c2_hex = c2.to_string();
  let ref_names: Vec<String> = branches.iter().map(|b| format!("refs/heads/{b}")).collect();
  let seed_cmds: Vec<(&str, &str, &[u8])> = ref_names
    .iter()
    .map(|r| ("", c1_hex.as_str(), r.as_bytes()))
    .collect();
  let seed_rec = pushed_awaited(
    repo,
    &request(&seed_cmds, CAPABILITIES, &pack_of_objects(&objs1)),
  )
  .await;
  assert_eq!(reasons(&seed_rec), vec![b"ok".to_vec(); branches.len()]);
  for branch in branches {
    materialize_branch(repo, branch);
  }
  let (before_commits, before_refs, before_one_call) = on_state(|state| {
    let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
    (
      count(super::NON_ATOMIC_BATCH_COMMITS),
      count(super::NON_ATOMIC_BATCH_REFS),
      count(super::ONE_CALL_BUILDS),
    )
  });
  let update_cmds: Vec<(&str, &str, &[u8])> = ref_names
    .iter()
    .map(|r| (c1_hex.as_str(), c2_hex.as_str(), r.as_bytes()))
    .collect();
  let rec = pushed_awaited(
    repo,
    &request(&update_cmds, CAPABILITIES, &pack_of_objects(&objs2)),
  )
  .await;
  on_state(|state| {
    for branch in branches {
      assert_eq!(
        files(state, repo, branch),
        vec![("f.txt".to_owned(), after_blob.clone())],
        "landed payload on {branch} must match byte for byte"
      );
    }
    let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
    let work_byte_cap = state
      .config
      .archive_slice_bytes_within(super::NON_ATOMIC_BATCH_TARGET_NS)
      .min(
        state
          .config
          .copy_slice_bytes_within(super::NON_ATOMIC_BATCH_TARGET_NS),
      )
      .max(1);
    MaterializedUpdateCounts {
      reasons: reasons(&rec),
      batch_commits: count(super::NON_ATOMIC_BATCH_COMMITS).saturating_sub(before_commits),
      batch_refs: count(super::NON_ATOMIC_BATCH_REFS).saturating_sub(before_refs),
      one_call_builds: count(super::ONE_CALL_BUILDS).saturating_sub(before_one_call),
      landing_step_works: count(crate::repository::push::LANDING_STEP_WORKS),
      landing_step_ns: count(crate::repository::push::LANDING_STEP_NS),
      work_byte_cap,
    }
  })
}

/// Ensures `blake3_bytes_per_second` meets a release-representative floor (`2.4 GiB/s` -> `300 KiB`
/// half-target archive slice over `NON_ATOMIC_BATCH_TARGET_NS`, matching Apple M5 Max release) so
/// unoptimized `-O0` debug `cargo test` builds (where pure-Rust `blake3` probes ~25x slower at
/// ~90–100 MB/s -> ~11.5 KiB cap) still exercise multi-ref `NonAtomicBatch` `Update` staging, CAS
/// fallback, and kind transitions deterministically without relaxing any production R9 gate.
fn configure_release_blake3_floor(config: &mut crate::config::DaemonConfig) {
  const RELEASE_BLAKE3_BYTES_PER_SECOND: u64 = 300 * 1024 * 8_000;
  config.blake3_bytes_per_second = config
    .blake3_bytes_per_second
    .max(RELEASE_BLAKE3_BYTES_PER_SECOND);
}

/// Asserts that 64 KiB materialized updates within the `NON_ATOMIC_BATCH_TARGET_NS` unified work
/// byte cap batch through `NonAtomicBatch` without synchronous fallback or un-adopted works.
fn assert_64k_updates_batch(payload_bytes: usize) {
  const BATCH_BRANCHES: [&str; 6] = ["b1", "b2", "b3", "b4", "b5", "b6"];
  let counts = on_stored_shard_configured_awaited(
    ["w10-r6-64k-batch"],
    configure_release_blake3_floor,
    move |[repo]| async move {
      push_materialized_large_file_updates(repo, &BATCH_BRANCHES, payload_bytes).await
    },
  );
  let payload_u64 = u64::try_from(payload_bytes).expect("payload fits u64");
  assert_eq!(counts.reasons, vec![b"ok".to_vec(); BATCH_BRANCHES.len()]);
  assert!(
    counts.work_byte_cap > payload_u64,
    "release-rate work_byte_cap ({}) must exceed 64 KiB",
    counts.work_byte_cap
  );
  assert!(
    counts.batch_commits >= 1 && counts.batch_refs >= 2,
    "64 KiB materialized Updates must batch through NonAtomicBatch (got commits={}, refs={}, cap={})",
    counts.batch_commits,
    counts.batch_refs,
    counts.work_byte_cap
  );
  assert_eq!((counts.one_call_builds, counts.landing_step_works), (0, 0));
  assert!(counts.landing_step_ns > 0);
}

/// Asserts that materialized updates exceeding `non_atomic_work_byte_cap()` via the
/// `copy_slice_bytes_within` arm bypass `NonAtomicBatch` and commit solo to preserve R9.
fn assert_over_budget_updates_commit_solo(payload_bytes: usize) {
  const SOLO_BRANCHES: [&str; 4] = ["s1", "s2", "s3", "s4"];
  let payload_u64 = u64::try_from(payload_bytes).expect("payload fits u64");
  let slow_memcpy = payload_u64.saturating_mul(1_000_000_000) / super::NON_ATOMIC_BATCH_TARGET_NS;
  let solo = on_stored_shard_configured_awaited(
    ["w10-r6-64k-solo-r9"],
    move |config| {
      configure_release_blake3_floor(config);
      config.memcpy_bytes_per_second = slow_memcpy;
    },
    move |[repo]| async move {
      push_materialized_large_file_updates(repo, &SOLO_BRANCHES, payload_bytes).await
    },
  );
  assert_eq!(solo.reasons, vec![b"ok".to_vec(); SOLO_BRANCHES.len()]);
  assert!(
    solo.work_byte_cap < payload_u64,
    "over-budget profile work_byte_cap ({}) must stay below 64 KiB",
    solo.work_byte_cap
  );
  assert_eq!(
    (solo.batch_commits, solo.batch_refs),
    (0, 0),
    "increments exceeding non_atomic_work_byte_cap() must commit solo for R9"
  );
  assert_eq!((solo.one_call_builds, solo.landing_step_works), (0, 0));
}

/// Wave-10 R6 regression gate (`ServerJudge::is_large_work_change` uses
/// `non_atomic_work_byte_cap()` over `NON_ATOMIC_BATCH_TARGET_NS` instead of `step_quantum_ns()`):
/// Do:
///   (a) on a shard with release-representative BLAKE3 throughput, seed and materialize 6 branches
///       at a 64 KiB `f.txt` commit, then push a non-atomic update rewriting `f.txt` across all 6
///       branches;
///   (b) on a shard whose `memcpy_bytes_per_second` prices `copy_slice_bytes_within(
///       NON_ATOMIC_BATCH_TARGET_NS)` at half the 64 KiB payload (binding the `min` arm of
///       `non_atomic_work_byte_cap()`), repeat the same 4-branch non-atomic update.
/// Expect:
///   (a) all 6 refs commit `ok` with byte-identical 64 KiB contents, batch through
///       `NonAtomicBatch` (`NON_ATOMIC_BATCH_COMMITS >= 1`, `NON_ATOMIC_BATCH_REFS >= 2`), keep
///       `ONE_CALL_BUILDS == 0` and `LANDING_STEP_WORKS == 0`, and record landing step timing;
///   (b) when an increment genuinely exceeds `non_atomic_work_byte_cap()`, every ref still commits
///       `ok` solo (`NON_ATOMIC_BATCH_COMMITS == 0`, `NON_ATOMIC_BATCH_REFS == 0`) to preserve the
///       `500 µs` R9 step ceiling.
#[test]
fn w10_r6_materialized_64k_updates_batch_within_r9_target() {
  const PAYLOAD_BYTES: usize = 64 * 1024;
  assert_64k_updates_batch(PAYLOAD_BYTES);
  assert_over_budget_updates_commit_solo(PAYLOAD_BYTES);
}

/// Configures a deterministic shard profile mirroring Apple M5 Max release: `archive_slice_bytes`
/// for `NON_ATOMIC_BATCH_TARGET_NS` (250 µs, half-slice 125 µs) is `300 KiB` while `copy_slice_bytes`
/// is `2.5 MiB`, isolating the BLAKE3/archive work-byte anchor and cumulative `staged_chain_bytes`
/// cap independently of host load.
fn configure_r7_archive_vs_memcpy_profile(config: &mut crate::config::DaemonConfig) {
  config.blake3_bytes_per_second = 300 * 1024 * 8_000;
  config.memcpy_bytes_per_second = 20_000_000_000;
}

/// Asserts that `256 KiB` materialized updates (each below the `300 KiB` `work_byte_cap`, but two
/// exceeding it) flush solo at the cumulative `staged_chain_bytes` cap and that `512 KiB` updates
/// commit solo against `archive_slice_bytes_within` even while `copy_slice_bytes_within` is 2.5 MiB.
fn assert_r7_cold_256k_and_512k_updates_never_pack_over_cap() {
  const BRANCHES_256K: [&str; 6] = ["b1", "b2", "b3", "b4", "b5", "b6"];
  const BRANCHES_512K: [&str; 4] = ["l1", "l2", "l3", "l4"];
  let (c256, c512) = on_stored_shard_configured_awaited(
    ["w10-r7-256k", "w10-r7-512k"],
    configure_r7_archive_vs_memcpy_profile,
    |[repo_256, repo_512]| async move {
      let c256 = push_materialized_large_file_updates(repo_256, &BRANCHES_256K, 256 * 1024).await;
      let c512 = push_materialized_large_file_updates(repo_512, &BRANCHES_512K, 512 * 1024).await;
      (c256, c512)
    },
  );
  assert_eq!(c256.work_byte_cap, 300 * 1024);
  assert_eq!(c256.reasons, vec![b"ok".to_vec(); BRANCHES_256K.len()]);
  assert_eq!(
    (c256.batch_commits, c256.batch_refs),
    (0, 0),
    "6x 256 KiB Updates under 300 KiB work_byte_cap must flush solo before staging a 2nd ref"
  );
  assert_eq!((c256.one_call_builds, c256.landing_step_works), (0, 0));
  assert_eq!(c512.reasons, vec![b"ok".to_vec(); BRANCHES_512K.len()]);
  assert_eq!(
    (c512.batch_commits, c512.batch_refs),
    (0, 0),
    "4x 512 KiB Updates exceeding 300 KiB archive work_byte_cap must commit solo"
  );
  assert_eq!((c512.one_call_builds, c512.landing_step_works), (0, 0));
}

/// Seeds `n_warm` tiny materialized branches (`w01..`) and `n_large` `256 KiB` materialized
/// branches (`b01..`) whose update commits rank strictly after the tiny warmup commit, then pushes
/// all `n_warm + n_large` updates in one non-atomic push.
async fn run_warmed_small_plus_256k_push(
  repo: RepositoryId,
  n_warm: usize,
  n_large: usize,
) -> (Vec<Vec<u8>>, u64, u64, u64, u64) {
  let small_after = b"small-after\n".to_vec();
  let large_after = vec![b'L'; 256 * 1024];
  let (s1, s1_objs) = single_blob_commit(b"small-before\n", "s1", None);
  let (s2, s2_objs) = single_blob_commit(&small_after, "s2", Some(s1));
  let (l1, l1_objs) = single_blob_commit(&vec![b'A'; 256 * 1024], "l1", Some(s2));
  let (l2, l2_objs) = single_blob_commit(&large_after, "l2", Some(l1));
  let (s1_hex, s2_hex, l1_hex, l2_hex) = (
    s1.to_string(),
    s2.to_string(),
    l1.to_string(),
    l2.to_string(),
  );
  let warm_names: Vec<String> = (1..=n_warm).map(|n| format!("w{n:02}")).collect();
  let large_names: Vec<String> = (1..=n_large).map(|n| format!("b{n:02}")).collect();
  let warm_refs: Vec<String> = warm_names
    .iter()
    .map(|n| format!("refs/heads/{n}"))
    .collect();
  let large_refs: Vec<String> = large_names
    .iter()
    .map(|n| format!("refs/heads/{n}"))
    .collect();

  let mut seed_objs = s1_objs;
  seed_objs.extend(s2_objs.iter().cloned());
  seed_objs.extend(l1_objs);
  let mut seed_cmds: Vec<(&str, &str, &[u8])> = warm_refs
    .iter()
    .map(|r| ("", s1_hex.as_str(), r.as_bytes()))
    .collect();
  seed_cmds.extend(
    large_refs
      .iter()
      .map(|r| ("", l1_hex.as_str(), r.as_bytes())),
  );
  let seed_rec = pushed_awaited(
    repo,
    &request(&seed_cmds, CAPABILITIES, &pack_of_objects(&seed_objs)),
  )
  .await;
  assert_eq!(reasons(&seed_rec), vec![b"ok".to_vec(); n_warm + n_large]);
  for name in warm_names.iter().chain(large_names.iter()) {
    materialize_branch(repo, name);
  }
  let (before_commits, before_refs, before_one_call) = on_state(|state| {
    let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
    (
      count(super::NON_ATOMIC_BATCH_COMMITS),
      count(super::NON_ATOMIC_BATCH_REFS),
      count(super::ONE_CALL_BUILDS),
    )
  });

  let mut upd_objs = s2_objs;
  upd_objs.extend(l2_objs);
  let mut upd_cmds: Vec<(&str, &str, &[u8])> = warm_refs
    .iter()
    .map(|r| (s1_hex.as_str(), s2_hex.as_str(), r.as_bytes()))
    .collect();
  upd_cmds.extend(
    large_refs
      .iter()
      .map(|r| (l1_hex.as_str(), l2_hex.as_str(), r.as_bytes())),
  );
  let rec = pushed_awaited(
    repo,
    &request(&upd_cmds, CAPABILITIES, &pack_of_objects(&upd_objs)),
  )
  .await;
  on_state(|state| {
    for name in &warm_names {
      assert_eq!(
        files(state, repo, name),
        vec![("f.txt".to_owned(), small_after.clone())]
      );
    }
    for name in &large_names {
      assert_eq!(
        files(state, repo, name),
        vec![("f.txt".to_owned(), large_after.clone())]
      );
    }
    let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
    (
      reasons(&rec),
      count(super::NON_ATOMIC_BATCH_COMMITS).saturating_sub(before_commits),
      count(super::NON_ATOMIC_BATCH_REFS).saturating_sub(before_refs),
      count(super::ONE_CALL_BUILDS).saturating_sub(before_one_call),
      count(crate::repository::push::LANDING_STEP_WORKS),
    )
  })
}

/// Asserts that warming `BatchKind::Update` with tiny updates cannot cause subsequent `256 KiB`
/// updates in the same push to pack `>= 2` large updates into one `push_sealed` transaction, while
/// `5x 64 KiB` updates split cleanly at `4` refs (`<= 300 KiB`) and non-materialized deferred tag
/// creates/deletes still batch cleanly.
fn assert_r7_warmed_mixed_updates_and_deferred_creates() {
  const N_WARM: usize = 12;
  const N_LARGE: usize = 6;
  const BRANCHES_64K: [&str; 5] = ["k1", "k2", "k3", "k4", "k5"];
  let (warm_res, c64, tag_counts) = on_stored_shard_configured_awaited(
    ["w10-r7-warm-mixed", "w10-r7-64k-cap", "w10-r7-deferred"],
    configure_r7_archive_vs_memcpy_profile,
    |[repo_warm, repo_64, repo_tags]| async move {
      let warm_res = run_warmed_small_plus_256k_push(repo_warm, N_WARM, N_LARGE).await;
      let c64 = push_materialized_large_file_updates(repo_64, &BRANCHES_64K, 64 * 1024).await;
      let seed = request(
        &[("", FIRST, b"refs/heads/main")],
        CAPABILITIES,
        pack_of(scenario!("create").request),
      );
      assert_eq!(
        reasons(&pushed_awaited(repo_tags, &seed).await),
        vec![b"ok"]
      );
      let (bc0, br0) = on_state(|state| {
        let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
        (
          count(super::NON_ATOMIC_BATCH_COMMITS),
          count(super::NON_ATOMIC_BATCH_REFS),
        )
      });
      let tags: Vec<String> = (0..12).map(|n| format!("refs/tags/t{n:02}")).collect();
      let create_cmds: Vec<(&str, &str, &[u8])> =
        tags.iter().map(|t| ("", FIRST, t.as_bytes())).collect();
      let delete_cmds: Vec<(&str, &str, &[u8])> =
        tags.iter().map(|t| (FIRST, "", t.as_bytes())).collect();
      assert_eq!(
        reasons(
          &pushed_awaited(
            repo_tags,
            &request(&create_cmds, CAPABILITIES, empty_pack())
          )
          .await
        ),
        vec![b"ok".to_vec(); tags.len()]
      );
      let (bc1, br1) = on_state(|state| {
        let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
        (
          count(super::NON_ATOMIC_BATCH_COMMITS),
          count(super::NON_ATOMIC_BATCH_REFS),
        )
      });
      assert_eq!(
        reasons(
          &pushed_awaited(
            repo_tags,
            &request(&delete_cmds, CAPABILITIES, empty_pack())
          )
          .await
        ),
        vec![b"ok".to_vec(); tags.len()]
      );
      let (bc2, br2) = on_state(|state| {
        let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
        (
          count(super::NON_ATOMIC_BATCH_COMMITS),
          count(super::NON_ATOMIC_BATCH_REFS),
        )
      });
      let tag_counts = (
        (bc1.saturating_sub(bc0), br1.saturating_sub(br0)),
        (bc2.saturating_sub(bc1), br2.saturating_sub(br1)),
      );
      (warm_res, c64, tag_counts)
    },
  );
  let (warm_reasons, warm_commits, warm_refs, warm_one_call, warm_works) = warm_res;
  assert_eq!(warm_reasons, vec![b"ok".to_vec(); N_WARM + N_LARGE]);
  assert!(
    warm_commits >= 1 && warm_refs >= 5,
    "tiny warmup updates must still batch (got commits={warm_commits}, refs={warm_refs})"
  );
  assert!(
    warm_refs <= u64::try_from(N_WARM + 1).expect("fits u64"),
    "warmed BatchKind::Update must never pack >=2 256 KiB Updates past 300 KiB work_byte_cap (got batch_refs={warm_refs}, commits={warm_commits})"
  );
  assert_eq!((warm_one_call, warm_works), (0, 0));
  assert_eq!(c64.reasons, vec![b"ok".to_vec(); BRANCHES_64K.len()]);
  assert_eq!(
    (c64.batch_commits, c64.batch_refs),
    (1, 4),
    "5x 64 KiB Updates under 300 KiB work_byte_cap must flush 4 refs before staging the 5th"
  );
  assert_eq!((c64.one_call_builds, c64.landing_step_works), (0, 0));
  let ((create_commits, create_refs), (delete_commits, delete_refs)) = tag_counts;
  assert!(
    create_commits >= 1 && create_refs >= 5,
    "non-materialized deferred tag creates must remain batched (got commits={create_commits}, refs={create_refs})"
  );
  assert!(
    delete_commits >= 1 && delete_refs >= 5,
    "chain_bound == 0 tag deletes must remain batched (got commits={delete_commits}, refs={delete_refs})"
  );
}

/// Asserts on the real unconfigured host profile that small materialized updates (`1 KiB`) batch
/// cleanly while `512 KiB` updates commit solo without needing any rate override.
fn assert_r7_unconfigured_host_profile_bounds() {
  const SMALL_BRANCHES: [&str; 4] = ["u1", "u2", "u3", "u4"];
  const LARGE_BRANCHES: [&str; 3] = ["h1", "h2", "h3"];
  let (small, large) = on_stored_shard_awaited(
    ["w10-r7-host-small", "w10-r7-host-large"],
    |[repo_small, repo_large]| async move {
      let small = push_materialized_large_file_updates(repo_small, &SMALL_BRANCHES, 1024).await;
      let large =
        push_materialized_large_file_updates(repo_large, &LARGE_BRANCHES, 512 * 1024).await;
      (small, large)
    },
  );
  assert_eq!(small.reasons, vec![b"ok".to_vec(); SMALL_BRANCHES.len()]);
  assert!(
    small.batch_commits >= 1 && small.batch_refs >= 2,
    "1 KiB materialized Updates on unconfigured host profile must batch (got commits={}, refs={}, cap={})",
    small.batch_commits,
    small.batch_refs,
    small.work_byte_cap
  );
  assert_eq!(large.reasons, vec![b"ok".to_vec(); LARGE_BRANCHES.len()]);
  assert_eq!(
    (large.batch_commits, large.batch_refs),
    (0, 0),
    "512 KiB materialized Updates on unconfigured host profile must commit solo (cap={})",
    large.work_byte_cap
  );
}

/// Wave-10 R7 regression gate (`ServerJudge::non_atomic_work_byte_cap` + cumulative
/// `staged_chain_bytes` R9 cap in `NonAtomicBatch::needs_flush_for_planned`):
/// Do:
///   (a) on a shard whose `archive_slice_bytes_within(NON_ATOMIC_BATCH_TARGET_NS)` is `300 KiB`
///       while `copy_slice_bytes_within(NON_ATOMIC_BATCH_TARGET_NS)` is `2.5 MiB`, push `6x 256 KiB`
///       materialized Updates and `4x 512 KiB` materialized Updates;
///   (b) on the same profile, push `12` tiny materialized Updates followed by `6x 256 KiB`
///       materialized Updates in one non-atomic push (warming `BatchKind::Update`), `5x 64 KiB`
///       materialized Updates, and `12` deferred tag creates + `12` tag deletes;
///   (c) on the unconfigured host profile, push `4x 1 KiB` and `3x 512 KiB` materialized Updates.
/// Expect:
///   (a) both `256 KiB` (cumulative cap flush before 2nd ref) and `512 KiB` (single-item
///       `is_large_work_change` solo bypass) commit every ref `ok` with `(batch_commits, batch_refs)
///       == (0, 0)` and `ONE_CALL_BUILDS == 0`;
///   (b) warmed tiny+256 KiB batches tiny updates without ever packing `>= 2` `256 KiB` updates
///       (`batch_refs <= 13`), `5x 64 KiB` updates split deterministically at `(1, 4)` under the
///       `300 KiB` cumulative cap, and deferred tag creates/deletes remain batched (`commits >= 2`,
///       `refs >= 20`);
///   (c) unconfigured host profile batches `1 KiB` updates and commits `512 KiB` updates solo.
#[test]
fn w10_r7_non_atomic_work_byte_cap_bounds_cumulative_staged_updates() {
  assert_r7_cold_256k_and_512k_updates_never_pack_over_cap();
  assert_r7_warmed_mixed_updates_and_deferred_creates();
  assert_r7_unconfigured_host_profile_bounds();
}

/// Wave 13.2 `W13.2-C1`: deterministic pseudo-random bytes for pre-digested landing and
/// `plan_texts` oracle tests.
fn w13_2_c1_pattern(len: usize, seed: u8) -> Vec<u8> {
  (0..len)
    .map(|idx| {
      u8::try_from((idx.wrapping_mul(41) ^ (idx >> 6) ^ usize::from(seed)) & 0xFF).unwrap()
    })
    .collect()
}

/// Wave 13.2 `W13.2-C1`: encodes one revlog-style `(start, end, len, bytes)` delta hunk matching
/// `slates_store::texts::apply_into`.
fn w13_2_c1_hunk(start: u32, end: u32, data: &[u8]) -> Vec<u8> {
  let mut out = Vec::with_capacity(12 + data.len());
  out.extend_from_slice(&start.to_be_bytes());
  out.extend_from_slice(&end.to_be_bytes());
  out.extend_from_slice(&u32::try_from(data.len()).unwrap().to_be_bytes());
  out.extend_from_slice(data);
  out
}

/// Wave 13.2 `W13.2-C1`: runs an async future against a `StoreHandle` on a local `slates-rt`
/// shard thread (zero daemon overhead).
fn w13_2_c1_block_on<T: Send + 'static, F>(future: F) -> T
where
  F: std::future::Future<Output = T> + 'static,
{
  crate::test_store::waiting_runtime()
    .block_on(future)
    .expect("local runtime block_on")
}

/// Helper for [`w13_2_c1_real_store_format4_golden_scrub_and_bitflip_refusal`]: lands one payload
/// serially via `SlicedLanding::section` + `part`.
async fn w13_2_c1_land_serial_one(
  handle: &slates_store::owner::StoreHandle,
  seq: u64,
  payload: &[u8],
) -> slates_store::log::Located {
  use slates_store::log::{Header, SectionKind, Tool};
  use slates_store::store::PIECE_BYTES;

  let header = Header {
    tool: Tool::Git,
    repository: 99,
    sequence: seq,
    judged_over: seq.saturating_sub(1),
    grant: handle.grant(),
    work: seq,
    time_ns: seq * 1000,
    sections: 1,
  };
  let mut open = handle.begin(header).await.unwrap();
  open
    .section(SectionKind::Payload, u64::try_from(payload.len()).unwrap())
    .await
    .unwrap();
  let mut buf = Vec::with_capacity(PIECE_BYTES);
  for chunk in payload.chunks(PIECE_BYTES) {
    buf.clear();
    buf.extend_from_slice(chunk);
    buf = open.part(buf).await.unwrap();
  }
  open.commit().await.unwrap()
}

/// Helper for [`w13_2_c1_real_store_format4_golden_scrub_and_bitflip_refusal`]: lands one payload
/// via `SlicedLanding::section_predigest` + `part_predigested` (optionally mixing an initial
/// `part()`), returning `(Located, predigested_bytes)`.
async fn w13_2_c1_land_predigested_one(
  handle: &slates_store::owner::StoreHandle,
  seq: u64,
  payload: &[u8],
  mixed: bool,
  slab_cap: usize,
) -> (slates_store::log::Located, u64) {
  use slates_store::log::{Header, SectionKind, Tool};
  use slates_store::store::PIECE_BYTES;

  let header = Header {
    tool: Tool::Git,
    repository: 99,
    sequence: seq,
    judged_over: seq.saturating_sub(1),
    grant: handle.grant(),
    work: seq,
    time_ns: seq * 1000,
    sections: 1,
  };
  let mut open = handle.begin(header).await.unwrap();
  let ctx = open
    .section_predigest(SectionKind::Payload, u64::try_from(payload.len()).unwrap())
    .await
    .unwrap();
  let mut pos = 0usize;
  if mixed && payload.len() > PIECE_BYTES {
    let pbuf = open.part(payload[..PIECE_BYTES].to_vec()).await.unwrap();
    assert!(pbuf.is_empty());
    pos = PIECE_BYTES;
  }
  let mut predigested = 0u64;
  while pos < payload.len() {
    let take = slab_cap.min(payload.len() - pos);
    let slab = ctx
      .digest_slab(
        u64::try_from(pos).unwrap(),
        payload[pos..pos + take].to_vec(),
      )
      .unwrap();
    let recycled = open.part_predigested(slab).await.unwrap();
    assert!(recycled.is_empty());
    predigested += u64::try_from(take).unwrap();
    pos += take;
  }
  (open.commit().await.unwrap(), predigested)
}

/// Helper: reads back an entire landed payload from `store` via `Store::piece`.
fn w13_2_c1_read_whole_piecewise(
  store: &mut slates_store::store::Store,
  id: &slates_store::staging::Identity,
  len: usize,
) -> Vec<u8> {
  let staging = slates_store::staging::Staging::new(0);
  let len_u64 = u64::try_from(len).unwrap();
  let mut out = Vec::with_capacity(len);
  let mut at = 0u64;
  while at < len_u64 {
    let piece = store.piece(&staging, id, len_u64, at).unwrap().unwrap();
    out.extend_from_slice(&piece);
    at += u64::try_from(piece.len()).unwrap();
  }
  out
}

/// Helper: flips one bit at `offset` in `LOG_FILE` under `dir` using the sanctioned `StoreRoot`
/// file handle (zero `std::fs::write`).
fn w13_2_c1_flip_log_bit(dir: &std::path::Path, offset: u64) {
  use std::io::{Read, Seek, SeekFrom, Write};

  let root = crate::test_store::root(dir);
  let mut file = root.open_file(slates_store::store::LOG_FILE).unwrap();
  file.seek(SeekFrom::Start(offset)).unwrap();
  let mut byte = [0u8; 1];
  file.read_exact(&mut byte).unwrap();
  byte[0] ^= 0x01;
  file.seek(SeekFrom::Start(offset)).unwrap();
  file.write_all(&byte).unwrap();
  file.sync_data().unwrap();
}

struct W132C1LargeTarget {
  offset: u64,
  identity: slates_store::staging::Identity,
  len: u64,
  section: slates_store::log::Section,
}

fn w13_2_c1_assert_case_golden_equivalent(
  serial_store: &mut slates_store::store::Store,
  fast_store: &mut slates_store::store::Store,
  serial_loc: &slates_store::log::Located,
  fast_loc: &slates_store::log::Located,
  idx: usize,
  len: usize,
) -> (slates_store::staging::Identity, slates_store::log::Section) {
  assert_eq!(serial_loc.len, fast_loc.len);
  assert_eq!(serial_loc.offset, fast_loc.offset);
  let payload = w13_2_c1_pattern(len, u8::try_from(idx + 3).unwrap());
  let id = *blake3::hash(&payload).as_bytes();
  let s_secs = serial_store.log().sections(serial_loc).unwrap();
  let f_secs = fast_store.log().sections(fast_loc).unwrap();
  assert_eq!(s_secs, f_secs, "section heads/CRCs must match on len={len}");
  if len > 0 {
    assert_eq!(
      w13_2_c1_read_whole_piecewise(fast_store, &id, len),
      payload,
      "read-back mismatch on len={len}"
    );
  }
  (id, f_secs[0])
}

fn w13_2_c1_verify_golden_stores(
  serial_dir: &std::path::Path,
  fast_dir: &std::path::Path,
  cases: &[(usize, bool)],
  serial_located: &[slates_store::log::Located],
  fast_located: &[slates_store::log::Located],
  slab_cap: usize,
) -> W132C1LargeTarget {
  use slates_store::store::Store;

  let mut serial_store = Store::open(
    crate::test_store::root(serial_dir),
    crate::test_store::SIZING,
  )
  .unwrap();
  let mut fast_store =
    Store::open(crate::test_store::root(fast_dir), crate::test_store::SIZING).unwrap();
  serial_store.scrub().unwrap();
  fast_store.scrub().unwrap();

  let mut large_target = None;
  for (idx, &(len, _)) in cases.iter().enumerate() {
    let (identity, section) = w13_2_c1_assert_case_golden_equivalent(
      &mut serial_store,
      &mut fast_store,
      &serial_located[idx],
      &fast_located[idx],
      idx,
      len,
    );
    if len > slab_cap {
      large_target = Some(W132C1LargeTarget {
        offset: section.offset,
        identity,
        len: u64::try_from(len).unwrap(),
        section,
      });
    }
  }
  large_target.unwrap()
}

fn w13_2_c1_assert_payload_bitflip_refused(fast_dir: &std::path::Path, target: &W132C1LargeTarget) {
  use slates_store::log::LogError;
  use slates_store::staging::Staging;
  use slates_store::store::{PIECE_BYTES, Store, StoreError};

  w13_2_c1_flip_log_bit(
    fast_dir,
    target.offset + u64::try_from(PIECE_BYTES).unwrap() + 17,
  );
  let mut corrupted =
    Store::open(crate::test_store::root(fast_dir), crate::test_store::SIZING).unwrap();
  let staging = Staging::new(0);
  let piece_err = corrupted.piece(
    &staging,
    &target.identity,
    target.len,
    u64::try_from(PIECE_BYTES).unwrap(),
  );
  assert!(matches!(
    piece_err,
    Err(StoreError::Log(LogError::Corrupt(_)))
  ));
  assert!(matches!(
    corrupted.read_section(&target.section),
    Err(StoreError::Log(LogError::Corrupt(_)))
  ));
}

fn w13_2_c1_assert_section_head_bitflip_refused(fast_dir: &std::path::Path, large_offset: u64) {
  use slates_store::log::LogError;
  use slates_store::store::{Store, StoreError};

  let head_offset = large_offset - u64::try_from(slates_store::log::SECTION_HEAD_BYTES).unwrap();
  w13_2_c1_flip_log_bit(fast_dir, head_offset);
  let reopen_or_scrub = Store::open(crate::test_store::root(fast_dir), crate::test_store::SIZING)
    .and_then(|mut store| store.scrub());
  assert!(matches!(
    reopen_or_scrub,
    Err(StoreError::Log(LogError::Corrupt(_)))
  ));
}

/// Wave 13.2 `W13.2-C1`: real on-disk `Store` + `StoreOwner` `FORMAT = 4` golden equivalence,
/// `Store::scrub`, and on-disk bit-flip refusal.
#[test]
fn w13_2_c1_real_store_format4_golden_scrub_and_bitflip_refusal() {
  use core::sync::atomic::Ordering;

  use slates_store::STORE_PREDIGESTED_SLAB_BYTES;
  use slates_store::digest::predigest_slab_cap;
  use slates_store::store::PIECE_BYTES;

  let slab_cap = predigest_slab_cap().get();
  let cases: Vec<(usize, bool)> = vec![
    (0, false),
    (513, false),
    (1024, false),
    (1025, false),
    (PIECE_BYTES - 1, false),
    (PIECE_BYTES, false),
    (PIECE_BYTES + 1, false),
    (PIECE_BYTES * 2 + 555, true),
    (slab_cap + PIECE_BYTES * 2 + 1, false),
  ];

  let mut serial_ts = crate::test_store::TestStore::start("w132c1-serial");
  let mut fast_ts = crate::test_store::TestStore::start("w132c1-fast");
  let serial_handle = serial_ts.handle();
  let fast_handle = fast_ts.handle();
  let before_counter = STORE_PREDIGESTED_SLAB_BYTES.load(Ordering::Relaxed);
  let cases_for_task = cases.clone();

  let (serial_located, fast_located, expected_predigested) = w13_2_c1_block_on(async move {
    let mut serial_locs = Vec::new();
    let mut fast_locs = Vec::new();
    let mut total_predigested = 0u64;
    for (idx, &(len, mixed)) in cases_for_task.iter().enumerate() {
      let seq = u64::try_from(idx + 1).unwrap();
      let payload = w13_2_c1_pattern(len, u8::try_from(idx + 3).unwrap());
      serial_locs.push(w13_2_c1_land_serial_one(&serial_handle, seq, &payload).await);
      let (loc, bytes) =
        w13_2_c1_land_predigested_one(&fast_handle, seq, &payload, mixed, slab_cap).await;
      fast_locs.push(loc);
      total_predigested += bytes;
    }
    (serial_locs, fast_locs, total_predigested)
  });

  assert!(
    STORE_PREDIGESTED_SLAB_BYTES.load(Ordering::Relaxed) >= before_counter + expected_predigested,
    "STORE_PREDIGESTED_SLAB_BYTES must advance by at least {expected_predigested} B"
  );
  serial_ts.stop_owner();
  fast_ts.stop_owner();

  let large_target = w13_2_c1_verify_golden_stores(
    serial_ts.dir(),
    fast_ts.dir(),
    &cases,
    &serial_located,
    &fast_located,
    slab_cap,
  );
  w13_2_c1_assert_payload_bitflip_refused(fast_ts.dir(), &large_target);
  w13_2_c1_assert_section_head_bitflip_refused(fast_ts.dir(), large_target.offset);
}

/// Wave 13.2 `W13.2-C1`: hostile `SlicedLanding::section_predigest` / `part_predigested` refusals
/// over a real `StoreOwner` (zero panics, clean abandonment, subsequent valid landing commits).
#[test]
fn w13_2_c1_sliced_landing_hostile_predigest_refusals() {
  use slates_store::log::{Header, LogError, SectionKind, Tool};
  use slates_store::owner::OwnerError;
  use slates_store::store::StoreError;

  let mut ts = crate::test_store::TestStore::start("w132c1-hostile");
  let handle = ts.handle();
  w13_2_c1_block_on(async move {
    let make_header = |seq: u64, sections: u16| Header {
      tool: Tool::Git,
      repository: 7,
      sequence: seq,
      judged_over: seq.saturating_sub(1),
      grant: handle.grant(),
      work: seq,
      time_ns: seq * 1000,
      sections,
    };

    // 1. `SectionKind::Texts` and `SectionKind::Work` remain refused by `section_predigest`,
    // while unkeyed `SectionKind::Names` is accepted (Wave 13.2 `W13.2-C2`).
    for (idx, kind) in [SectionKind::Texts, SectionKind::Work]
      .into_iter()
      .enumerate()
    {
      let mut open = handle
        .begin(make_header(u64::try_from(idx + 1).unwrap(), 1))
        .await
        .unwrap();
      let err = open.section_predigest(kind, 1024).await;
      assert!(
        matches!(
          err,
          Err(OwnerError::Store(StoreError::Log(LogError::OutOfOrder(_))))
        ),
        "expected OutOfOrder for {kind:?}, got {err:?}"
      );
    }
    w13_2_c2_assert_names_predigest_accepted(&handle).await;

    // 2. Cross-section context reuse refused before writing to disk.
    let mut open = handle.begin(make_header(10, 2)).await.unwrap();
    let ctx0 = open
      .section_predigest(SectionKind::Payload, 1024)
      .await
      .unwrap();
    assert!(format!("{ctx0:?}").contains("[redacted]"));
    let slab0 = ctx0.digest_slab(0, vec![0xAA; 1024]).unwrap();
    let _ = open.part_predigested(slab0).await.unwrap();
    let _ctx1 = open
      .section_predigest(SectionKind::Payload, 1024)
      .await
      .unwrap();
    let stale_slab = ctx0.digest_slab(0, vec![0xBB; 1024]).unwrap();
    let err = open.part_predigested(stale_slab).await;
    assert!(
      matches!(
        err,
        Err(OwnerError::Store(StoreError::Log(LogError::OutOfOrder(_))))
      ),
      "expected OutOfOrder on cross-section slab, got {err:?}"
    );
    drop(open);

    // 3. Out-of-order slab offset refused and abandoned cleanly; next valid landing succeeds.
    let mut open2 = handle.begin(make_header(11, 1)).await.unwrap();
    let ctx = open2
      .section_predigest(SectionKind::Payload, 2048)
      .await
      .unwrap();
    let second_first = ctx.digest_slab(1024, vec![0xCC; 1024]).unwrap();
    let err = open2.part_predigested(second_first).await;
    assert!(matches!(
      err,
      Err(OwnerError::Store(StoreError::Log(LogError::OutOfOrder(_))))
    ));
    drop(open2);

    let mut clean = handle.begin(make_header(12, 1)).await.unwrap();
    let ctx_ok = clean
      .section_predigest(SectionKind::Record, 1025)
      .await
      .unwrap();
    let slab_ok = ctx_ok.digest_slab(0, vec![0xDD; 1025]).unwrap();
    let _ = clean.part_predigested(slab_ok).await.unwrap();
    let _ = clean.commit().await.unwrap();

    // 4. Abandoned landing replay at the exact same `log.end()` offset and plain `open.section`.
    w13_2_c1_assert_abandoned_and_plain_section_refused(&handle).await;
  });
  ts.stop_owner();
}

/// Helper for `w13_2_c1_sliced_landing_hostile_predigest_refusals`: proves non-vacuously that
/// unkeyed `SectionKind::Names` is accepted by `SlicedLanding::section_predigest` (`W13.2-C2`).
async fn w13_2_c2_assert_names_predigest_accepted(handle: &slates_store::owner::StoreHandle) {
  use slates_store::log::SectionKind;

  let mut open = handle
    .begin(w13_2_c1_hostile_header(handle, 3))
    .await
    .unwrap();
  let res = open.section_predigest(SectionKind::Names, 1024).await;
  assert!(
    res.is_ok(),
    "expected SectionKind::Names to be accepted by section_predigest, got {res:?}"
  );
}

fn w13_2_c1_hostile_header(
  handle: &slates_store::owner::StoreHandle,
  seq: u64,
) -> slates_store::log::Header {
  use slates_store::log::{Header, Tool};

  Header {
    tool: Tool::Git,
    repository: 7,
    sequence: seq,
    judged_over: seq.saturating_sub(1),
    grant: handle.grant(),
    work: seq,
    time_ns: seq * 1000,
    sections: 1,
  }
}

fn w13_2_c1_assert_out_of_order(res: Result<Vec<u8>, slates_store::owner::OwnerError>) {
  use slates_store::log::LogError;
  use slates_store::owner::OwnerError;
  use slates_store::store::StoreError;

  assert!(matches!(
    res,
    Err(OwnerError::Store(StoreError::Log(LogError::OutOfOrder(_))))
  ));
}

async fn w13_2_c1_abandoned_predigest_slab(
  handle: &slates_store::owner::StoreHandle,
  seq: u64,
) -> (u64, slates_store::digest::PreDigestedSlab) {
  use slates_store::log::SectionKind;

  let mut abandoned = handle
    .begin(w13_2_c1_hostile_header(handle, seq))
    .await
    .unwrap();
  let ctx_abandoned = abandoned
    .section_predigest(SectionKind::Payload, 2048)
    .await
    .unwrap();
  let offset = ctx_abandoned.section_offset();
  let stale = ctx_abandoned.digest_slab(0, vec![0x1A; 2048]).unwrap();
  drop(abandoned);
  (offset, stale)
}

async fn w13_2_c1_assert_reused_offset_refuses_stale(
  handle: &slates_store::owner::StoreHandle,
  seq: u64,
  abandoned_offset: u64,
  stale: slates_store::digest::PreDigestedSlab,
) -> slates_store::digest::PreDigestContext {
  use slates_store::log::SectionKind;

  let mut reused = handle
    .begin(w13_2_c1_hostile_header(handle, seq))
    .await
    .unwrap();
  let ctx_reused = reused
    .section_predigest(SectionKind::Payload, 2048)
    .await
    .unwrap();
  assert_eq!(
    ctx_reused.section_offset(),
    abandoned_offset,
    "abandoned landing must reuse identical log.end() section offset"
  );
  let replay_err = reused.part_predigested(stale).await;
  w13_2_c1_assert_out_of_order(replay_err);
  drop(reused);
  ctx_reused
}

async fn w13_2_c1_assert_plain_section_refuses_predigested(
  handle: &slates_store::owner::StoreHandle,
  seq: u64,
  ctx_reused: &slates_store::digest::PreDigestContext,
) {
  use slates_store::log::SectionKind;

  let mut plain = handle
    .begin(w13_2_c1_hostile_header(handle, seq))
    .await
    .unwrap();
  plain.section(SectionKind::Payload, 2048).await.unwrap();
  let plain_slab = ctx_reused.digest_slab(0, vec![0x2B; 2048]).unwrap();
  let plain_err = plain.part_predigested(plain_slab).await;
  w13_2_c1_assert_out_of_order(plain_err);
}

/// Helper for `w13_2_c1_sliced_landing_hostile_predigest_refusals`: proves over a real
/// `StoreOwner` that (a) an abandoned landing's `PreDigestedSlab` is refused by a second landing
/// opened at the exact same `log.end()` offset, and (b) a plain `open.section` refuses
/// `part_predigested`.
async fn w13_2_c1_assert_abandoned_and_plain_section_refused(
  handle: &slates_store::owner::StoreHandle,
) {
  let (abandoned_offset, stale) = w13_2_c1_abandoned_predigest_slab(handle, 20).await;
  let ctx_reused =
    w13_2_c1_assert_reused_offset_refuses_stale(handle, 20, abandoned_offset, stale).await;
  w13_2_c1_assert_plain_section_refuses_predigested(handle, 21, &ctx_reused).await;
}

/// Helper: executes every extent of `plan` through `read_and_verify_extent` and returns each span
/// in input order (or the first verification error).
fn w13_2_c1_execute_verified_plan(
  plan: &slates_store::verify::VerifiedReadPlan,
) -> Result<Vec<Vec<u8>>, slates_store::store::StoreError> {
  let reader = plan.reader.as_ref().expect("non-empty disk plan");
  let mut flat = vec![0u8; plan.total_bytes];
  for extent in &plan.extents {
    let mut extent_buf = vec![0u8; extent.read_len];
    slates_store::verify::read_and_verify_extent(
      reader,
      &plan.seal,
      plan.durable_end,
      extent,
      &mut extent_buf,
      None,
    )?;
    for copy in &extent.copies {
      flat[copy.flat_offset..copy.flat_offset + copy.len]
        .copy_from_slice(&extent_buf[copy.extent_offset..copy.extent_offset + copy.len]);
    }
  }
  Ok(
    plan
      .span_ranges
      .iter()
      .map(|range| {
        flat[usize::try_from(range.start).unwrap()..usize::try_from(range.end).unwrap()].to_vec()
      })
      .collect(),
  )
}

struct W132C1PlanTextsExpected {
  deltified_full: Vec<u8>,
  id_empty: slates_store::staging::Identity,
  id_small: slates_store::staging::Identity,
  id_exact: slates_store::staging::Identity,
  id_multi: slates_store::staging::Identity,
  id_delta: slates_store::staging::Identity,
  id_chunk: slates_store::staging::Identity,
  id_missing: slates_store::staging::Identity,
}

impl W132C1PlanTextsExpected {
  fn asked(&self) -> Vec<slates_store::staging::Identity> {
    vec![
      self.id_empty,
      self.id_small,
      self.id_delta,
      self.id_missing,
      self.id_exact,
      self.id_chunk,
      self.id_multi,
    ]
  }

  fn fast_ids(&self) -> Vec<slates_store::staging::Identity> {
    vec![self.id_empty, self.id_small, self.id_exact, self.id_multi]
  }
}

fn w13_2_c1_plan_texts_fixture() -> (Vec<u8>, Vec<u8>, W132C1PlanTextsExpected) {
  use slates_store::store::PIECE_BYTES;
  use slates_store::texts::{self, Form, Place, TextEntry};

  let raw_empty: Vec<u8> = Vec::new();
  let raw_small = w13_2_c1_pattern(777, 1);
  let raw_exact = w13_2_c1_pattern(PIECE_BYTES, 2);
  let raw_multi = w13_2_c1_pattern(PIECE_BYTES * 2 + 9_001, 3);
  let delta_replacement = b"DELTA_PATCH";
  let mut deltified_full = raw_small.clone();
  deltified_full.splice(10..20, delta_replacement.iter().copied());
  let delta_edit = w13_2_c1_hunk(10, 20, delta_replacement);
  let chunk_raw = b"uhello-chunk-payload".to_vec();

  let mut payload = Vec::new();
  let push_slice = |buf: &mut Vec<u8>, bytes: &[u8]| -> (u64, u64) {
    let off = u64::try_from(buf.len()).unwrap();
    buf.extend_from_slice(bytes);
    (off, u64::try_from(bytes.len()).unwrap())
  };
  let (empty_off, empty_len) = push_slice(&mut payload, &raw_empty);
  let (small_off, small_len) = push_slice(&mut payload, &raw_small);
  let (exact_off, exact_len) = push_slice(&mut payload, &raw_exact);
  let (multi_off, multi_len) = push_slice(&mut payload, &raw_multi);
  let (delta_off, delta_len) = push_slice(&mut payload, &delta_edit);
  let (chunk_off, chunk_len) = push_slice(&mut payload, &chunk_raw);
  let payload_id = *blake3::hash(&payload).as_bytes();

  let expected = W132C1PlanTextsExpected {
    id_empty: *blake3::hash(&raw_empty).as_bytes(),
    id_small: *blake3::hash(&raw_small).as_bytes(),
    id_exact: *blake3::hash(&raw_exact).as_bytes(),
    id_multi: *blake3::hash(&raw_multi).as_bytes(),
    id_delta: *blake3::hash(&deltified_full).as_bytes(),
    id_chunk: *blake3::hash(b"hello-chunk-payload").as_bytes(),
    id_missing: [0xEEu8; 32],
    deltified_full,
  };

  let make_entry = |path: &[u8], text, len, base, (offset, plen), form| TextEntry {
    path: path.to_vec(),
    tool_id: Vec::new(),
    text,
    len,
    base,
    place: Place {
      payload: payload_id,
      offset,
      len: plen,
    },
    form,
  };
  let texts_bytes = texts::encode(&[
    make_entry(
      b"a/empty",
      expected.id_empty,
      empty_len,
      None,
      (empty_off, empty_len),
      Form::Raw,
    ),
    make_entry(
      b"a/small",
      expected.id_small,
      small_len,
      None,
      (small_off, small_len),
      Form::Raw,
    ),
    make_entry(
      b"a/exact",
      expected.id_exact,
      exact_len,
      None,
      (exact_off, exact_len),
      Form::Raw,
    ),
    make_entry(
      b"a/multi",
      expected.id_multi,
      multi_len,
      None,
      (multi_off, multi_len),
      Form::Raw,
    ),
    make_entry(
      b"a/small",
      expected.id_delta,
      u64::try_from(expected.deltified_full.len()).unwrap(),
      Some(expected.id_small),
      (delta_off, delta_len),
      Form::Raw,
    ),
    make_entry(
      b"a/chunk",
      expected.id_chunk,
      u64::try_from(b"hello-chunk-payload".len()).unwrap(),
      None,
      (chunk_off, chunk_len),
      Form::Chunk,
    ),
  ]);
  (payload, texts_bytes, expected)
}

fn w13_2_c1_assert_plan_partition(
  plan: &slates_store::store::TextReadPlan,
  expected: &W132C1PlanTextsExpected,
) {
  assert_eq!(
    plan
      .fast_entries
      .iter()
      .map(|entry| (entry.input_index, entry.identity))
      .collect::<Vec<_>>(),
    vec![
      (0, expected.id_empty),
      (1, expected.id_small),
      (4, expected.id_exact),
      (6, expected.id_multi),
    ]
  );
  assert_eq!(
    plan
      .fallback
      .iter()
      .map(|entry| (entry.input_index, entry.identity))
      .collect::<Vec<_>>(),
    vec![(2, expected.id_delta), (5, expected.id_chunk)]
  );
  assert_eq!(
    plan
      .missing
      .iter()
      .map(|entry| (entry.input_index, entry.identity))
      .collect::<Vec<_>>(),
    vec![(3, expected.id_missing)]
  );
}

fn w13_2_c1_assert_plan_verified_spans(
  plan: &slates_store::store::TextReadPlan,
  serial_fast: &[Vec<u8>],
) {
  let verified_spans = w13_2_c1_execute_verified_plan(&plan.fast).unwrap();
  assert_eq!(verified_spans, serial_fast);
  for (entry, span) in plan.fast_entries.iter().zip(&verified_spans) {
    assert_eq!(
      *blake3::hash(span).as_bytes(),
      entry.identity,
      "caller per-span plain BLAKE3 auth must match entry.identity"
    );
  }
}

fn w13_2_c1_assert_plan_tamper_refused(
  dir: &std::path::Path,
  fast: &slates_store::verify::VerifiedReadPlan,
) {
  use slates_store::log::LogError;
  use slates_store::store::StoreError;

  let tamper_at = fast.extents[0].log_offset + 5;
  w13_2_c1_flip_log_bit(dir, tamper_at);
  let corrupt_err = w13_2_c1_execute_verified_plan(fast);
  assert!(matches!(
    corrupt_err,
    Err(StoreError::Log(LogError::Corrupt(_)))
  ));
  w13_2_c1_flip_log_bit(dir, tamper_at);
}

fn w13_2_c1_assert_empty_plan(
  store: &mut slates_store::store::Store,
  staging: &slates_store::staging::Staging,
  repo: u128,
) {
  let empty_plan = store.plan_texts(staging, repo, &[]).unwrap();
  assert!(empty_plan.fast.reader.is_none());
  assert!(empty_plan.fast_entries.is_empty());
}

fn w13_2_c1_assert_forgotten_plan(
  store: &mut slates_store::store::Store,
  staging: &slates_store::staging::Staging,
  repo: u128,
  asked: &[slates_store::staging::Identity],
) {
  assert!(store.forget(repo, 1).unwrap() > 0);
  let forgotten_plan = store.plan_texts(staging, repo, asked).unwrap();
  assert!(forgotten_plan.fast_entries.is_empty());
  assert!(forgotten_plan.fallback.is_empty());
  assert_eq!(forgotten_plan.missing.len(), asked.len());
  store.scrub().unwrap();
}

/// Wave 13.2 `W13.2-C1` (unblocking `W13.2-D2`): `StoreHandle::plan_texts` differential oracle
/// mixing base-free `Form::Raw` (0 B, small, exact 64 KiB, multi-piece), deltified
/// `base.is_some()`, `Form::Chunk`, missing IDs, and corrupted on-disk payload verification.
#[test]
fn w13_2_c1_plan_texts_differential_oracle() {
  use core::sync::atomic::Ordering;

  use slates_store::STORE_PLAN_TEXTS_FAST_ROWS;
  use slates_store::log::{Header, SectionKind, Tool};
  use slates_store::owner::MadeTexts;
  use slates_store::store::Store;

  let repo = 0x1320_u128;
  let (payload, texts_bytes, expected) = w13_2_c1_plan_texts_fixture();
  let asked = expected.asked();

  let mut ts = crate::test_store::TestStore::start("w132c1-plan-texts");
  let handle = ts.handle();
  let before_fast = STORE_PLAN_TEXTS_FAST_ROWS.load(Ordering::Relaxed);
  let asked_for_plan = asked.clone();
  let fast_ids = expected.fast_ids();
  let id_delta = expected.id_delta;
  let (plan, serial_fast, serial_delta) = w13_2_c1_block_on({
    let handle = handle.clone();
    async move {
      let header = Header {
        tool: Tool::Subversion,
        repository: repo,
        sequence: 1,
        judged_over: 0,
        grant: handle.grant(),
        work: 1,
        time_ns: 1000,
        sections: 2,
      };
      let _ = handle
        .land(
          header,
          vec![
            (SectionKind::Payload, payload),
            (SectionKind::Texts, texts_bytes),
          ],
        )
        .await
        .unwrap();
      let plan = handle.plan_texts(repo, asked_for_plan).await.unwrap();
      let MadeTexts::Made(serial_fast) = handle.texts(repo, fast_ids, 1 << 24).await.unwrap()
      else {
        panic!("expected serial fast texts");
      };
      let MadeTexts::Made(serial_delta) =
        handle.texts(repo, vec![id_delta], 1 << 24).await.unwrap()
      else {
        panic!("expected deltified fallback text");
      };
      (plan, serial_fast, serial_delta)
    }
  });

  w13_2_c1_assert_plan_partition(&plan, &expected);
  assert!(STORE_PLAN_TEXTS_FAST_ROWS.load(Ordering::Relaxed) >= before_fast + 4);
  w13_2_c1_assert_plan_verified_spans(&plan, &serial_fast);
  assert_eq!(serial_delta, vec![expected.deltified_full]);
  w13_2_c1_assert_plan_tamper_refused(ts.dir(), &plan.fast);

  drop(plan);
  drop(handle);
  ts.stop_owner();
  let mut store =
    Store::open(crate::test_store::root(ts.dir()), crate::test_store::SIZING).unwrap();
  let staging = slates_store::staging::Staging::new(0);
  w13_2_c1_assert_empty_plan(&mut store, &staging, repo);
  w13_2_c1_assert_forgotten_plan(&mut store, &staging, repo, &asked);
  drop(store);
}

/// Wave 13.2 `W13.2-C1`: end-to-end Git push landing a `> predigest_slab_cap()` multi-slab pack
/// on BOTH live `BulkPool` (`workers > 0`) AND R8 zero-worker inline fallback
/// (`BulkPool::disable()`), asserting `STORE_PREDIGESTED_SLAB_BYTES` advances, `BulkPool`
/// `offloaded_items` increases by `>= total_slabs` when enabled (and `0` when disabled),
/// `LAND_BUFFER_MOST` stays within `predigest_slab_cap()`, and `Store::scrub()` passes.
#[test]
fn w13_2_c1_git_push_parallel_write_and_r8_fallback() {
  use core::sync::atomic::Ordering;

  use slates_store::STORE_PREDIGESTED_SLAB_BYTES;
  use slates_store::digest::predigest_slab_cap;
  use slates_store::store::Store;

  let slab_cap = predigest_slab_cap().get();
  // Build an incompressible pack strictly larger than `slab_cap` so multiple slabs land.
  let file_bytes = 64 << 10;
  let file_count = (slab_cap / file_bytes) + 6;
  let raw = crate::vcs_store::tests::incompressible(file_count * file_bytes);
  let files: Vec<(Vec<u8>, Vec<u8>)> = raw
    .chunks(file_bytes)
    .enumerate()
    .map(|(n, chunk)| (format!("slab_{n:03}.bin").into_bytes(), chunk.to_vec()))
    .collect();
  let (objects, head) =
    crate::vcs_store::tests::commit_of(&files, &[], crate::vcs_store::tests::FIRST_DATE);
  let pack = slates_git::pack::of_whole(
    ObjectFormat::Sha1,
    objects
      .iter()
      .map(|(kind, _, bytes)| (*kind, bytes.as_slice())),
  )
  .unwrap();
  assert!(
    pack.len() > slab_cap,
    "test pack {} B must exceed slab_cap {} B",
    pack.len(),
    slab_cap
  );
  let req = request(
    &[("", &head.to_string(), b"refs/heads/main")],
    CAPABILITIES,
    &pack,
  );
  let pack_len_u64 = u64::try_from(pack.len()).unwrap();
  let slab_cap_u64 = u64::try_from(slab_cap).unwrap();
  let total_slabs = u64::try_from(pack.len().div_ceil(slab_cap)).unwrap();

  for disable_pool in [false, true] {
    let (mut store, daemon) = crate::test_store::audit_daemon_stored();
    crate::test_store::keep_landed(&daemon);
    let repo = git_repository_on(&daemon, "w132c1-push");
    let req_clone = req.clone();
    let before = STORE_PREDIGESTED_SLAB_BYTES.load(Ordering::Relaxed);
    let (received, landed_cap, offloaded_delta, workers) = crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let _pool_guard = disable_pool.then(crate::bulk_pool::TestInlineGuard::disable);
        let workers = crate::bulk_pool::worker_count();
        let before_offloaded = crate::bulk_pool::counts().offloaded_items;
        let received = pushed_awaited(repo, &req_clone).await;
        let after_offloaded = crate::bulk_pool::counts().offloaded_items;
        let landed_cap = on_state(|state| {
          state
            .refusals
            .get(crate::git_push::LAND_BUFFER_MOST)
            .copied()
            .unwrap_or(0)
        });
        (
          received,
          landed_cap,
          after_offloaded.saturating_sub(before_offloaded),
          workers,
        )
      },
      HISTORY_PATIENCE,
    );
    assert_eq!(
      reasons(&received),
      [b"ok".to_vec()],
      "push failed (disable_pool={disable_pool})"
    );
    let after = STORE_PREDIGESTED_SLAB_BYTES.load(Ordering::Relaxed);
    assert!(
      after >= before + pack_len_u64,
      "STORE_PREDIGESTED_SLAB_BYTES delta {} < pack_len {} (disable_pool={disable_pool})",
      after.saturating_sub(before),
      pack_len_u64
    );
    assert!(
      landed_cap > 0 && landed_cap <= slab_cap_u64,
      "LAND_BUFFER_MOST {landed_cap} B outside 1..={slab_cap_u64} (disable_pool={disable_pool})"
    );
    if !disable_pool && workers >= 1 {
      assert!(
        offloaded_delta >= total_slabs,
        "expected BulkPool offloaded_items delta {offloaded_delta} >= {total_slabs} slabs"
      );
    } else if disable_pool {
      assert_eq!(
        offloaded_delta, 0,
        "disabled BulkPool must record 0 offloaded_items"
      );
    }
    daemon.stop();
    store.stop_owner();
    let mut reopened = Store::open(
      crate::test_store::root(store.dir()),
      crate::test_store::SIZING,
    )
    .unwrap();
    reopened.scrub().unwrap();
  }
}

/// Stages raw `bytes` into the calling shard's content store so `parallel_write::land_payload_parallel`
/// can stream them directly without pack-verification noise.
fn w13_2_c1_stage_payload(bytes: &[u8]) -> (slates_vcs::ContentId, u64) {
  let hashed = crate::git_push::HashedNames::Few(slates_vcs::Hashed::of(bytes.to_vec()));
  let id = on_state(|state| hashed.put(state).expect("stage payload in content store"));
  (id, u64::try_from(bytes.len()).unwrap())
}

/// Reserves `ShardBudget` down to `leave_admittable` bytes, returning the held guard.
fn w13_2_c1_clamp_admittable(
  leave_admittable: u64,
) -> crate::vcs_store::parallel_read::ShardBudgetGuard {
  let charge = on_state(|state| state.store.admittable().saturating_sub(leave_admittable));
  crate::vcs_store::parallel_read::ShardBudgetGuard::acquire(
    crate::vcs_store::parallel_read::ParallelReadBudget::Shard,
    charge,
  )
  .expect("clamp shard budget")
}

/// Polls until `state.store.admittable()` returns to `expected` (reclaiming settled `BulkPool`
/// cancellations), asserting zero `ShardBudget` leak within a generous hang-guard bound.
async fn w13_2_c1_wait_budget_restored(expected: u64) {
  let deadline = std::time::Instant::now() + HISTORY_PATIENCE;
  while std::time::Instant::now() < deadline {
    crate::vcs_store::parallel_read::reclaim_settled_cancellations();
    if on_state(|state| state.store.admittable()) == expected {
      return;
    }
    slates_rt::futures::yield_now().await;
  }
  crate::vcs_store::parallel_read::reclaim_settled_cancellations();
  let actual = on_state(|state| state.store.admittable());
  assert_eq!(
    actual, expected,
    "ShardBudget did not settle back to {expected} B (observed {actual} B)"
  );
}

/// Drives a single `SlicedLanding` with 1 `SectionKind::Payload` through
/// `parallel_write::land_payload_parallel` and returns the committed `Located`.
async fn w13_2_c1_land_one_payload(
  handle: &slates_store::owner::StoreHandle,
  seq: u64,
  pack: (slates_vcs::ContentId, u64),
) -> Result<slates_store::log::Located, slates_store::owner::OwnerError> {
  let header = slates_store::log::Header {
    tool: slates_store::log::Tool::Git,
    repository: 0xC1,
    sequence: seq,
    judged_over: seq.saturating_sub(1),
    grant: handle.grant(),
    work: seq,
    time_ns: seq * 1000,
    sections: 1,
  };
  let mut open = handle.begin(header).await?;
  crate::git_push::parallel_write::land_payload_parallel(&mut open, pack).await?;
  open.commit().await
}

/// Verifies part `(a)` of [`w13_2_c1_parallel_write_recycling_shrink_and_piecewise_fallback`]:
/// constrained `ShardBudget` forces both `fit_slab_bytes` shrink and `recycled.pop()` buffer
/// reuse while advancing both process-global and shard-local pre-digested slab counters.
async fn w13_2_c1_assert_shrink_and_recycle(
  handle: &slates_store::owner::StoreHandle,
  shrink_payload: &[u8],
  slab_cap: usize,
) -> slates_store::log::Located {
  use core::sync::atomic::Ordering;
  use slates_store::STORE_PREDIGESTED_SLAB_BYTES;
  use slates_store::store::PIECE_BYTES;

  let workers = crate::bulk_pool::worker_count();
  // Clamp admittable to ~576 KiB -> fair share ~288 KiB -> `fit_slab_bytes` shrinks `slab_bytes`
  // to 256 KiB, yielding 5 slabs (>= 4 -> `recycled.pop()` reuses returned buffers across slabs).
  let pack_a = w13_2_c1_stage_payload(shrink_payload);
  let leave_a = u64::try_from(PIECE_BYTES * 9).unwrap();
  let _clamp_a = w13_2_c1_clamp_admittable(leave_a);
  let before_budget = on_state(|state| state.store.admittable());
  let before_offloaded = crate::bulk_pool::counts().offloaded_items;
  let before_slab_bytes = STORE_PREDIGESTED_SLAB_BYTES.load(Ordering::Relaxed);
  let before_local_a = crate::git_push::parallel_write::shard_predigested_slab_bytes();
  let loc_a = w13_2_c1_land_one_payload(handle, 1, pack_a).await.unwrap();
  let offloaded_a = crate::bulk_pool::counts()
    .offloaded_items
    .saturating_sub(before_offloaded);
  let cap_a = on_state(|state| {
    state
      .refusals
      .get(crate::git_push::LAND_BUFFER_MOST)
      .copied()
      .unwrap_or(0)
  });
  let expected_len = u64::try_from(shrink_payload.len()).unwrap();
  assert_eq!(on_state(|state| state.store.admittable()), before_budget);
  assert!(
    cap_a > 0 && cap_a < u64::try_from(slab_cap).unwrap(),
    "expected fit_slab_bytes shrink below {slab_cap}, got LAND_BUFFER_MOST={cap_a}"
  );
  if workers >= 1 {
    assert_eq!(
      offloaded_a, 5,
      "expected exact 5 BulkPool offloaded slabs (4 full 256 KiB + 1 tail)"
    );
  }
  assert!(STORE_PREDIGESTED_SLAB_BYTES.load(Ordering::Relaxed) >= before_slab_bytes + expected_len);
  assert_eq!(
    crate::git_push::parallel_write::shard_predigested_slab_bytes(),
    before_local_a + expected_len,
    "shard-local predigested slab counter must advance by exact payload length"
  );
  loc_a
}

/// Verifies part `(b)` of [`w13_2_c1_parallel_write_recycling_shrink_and_piecewise_fallback`]:
/// `admittable < PIECE_BYTES` forces plain `open.section`/`part` piecewise fallback with zero
/// `BulkPool` offloads and zero shard-local `part_predigested` slab bytes (immune to parallel
/// tests on other threads).
async fn w13_2_c1_assert_piecewise_fallback(
  handle: &slates_store::owner::StoreHandle,
  fallback_payload: &[u8],
) -> slates_store::log::Located {
  let pack_b = w13_2_c1_stage_payload(fallback_payload);
  let _clamp_b = w13_2_c1_clamp_admittable(1024);
  let before_offloaded_b = crate::bulk_pool::counts().offloaded_items;
  let before_local_b = crate::git_push::parallel_write::shard_predigested_slab_bytes();
  let loc_b = w13_2_c1_land_one_payload(handle, 2, pack_b).await.unwrap();
  assert_eq!(
    crate::bulk_pool::counts().offloaded_items,
    before_offloaded_b,
    "piecewise fallback must not offload slabs"
  );
  assert_eq!(
    crate::git_push::parallel_write::shard_predigested_slab_bytes(),
    before_local_b,
    "piecewise fallback must use plain open.section/part, not part_predigested"
  );
  loc_b
}

/// Wave 13.2 `W13.2-C1`: exercises (a) `>= 4` slabs under a constrained `ShardBudget` forcing BOTH
/// `fit_slab_bytes` shrink AND `recycled.pop()` buffer reuse with exact `BulkPool`
/// `offloaded_items == total_slabs` (zero interference from pack verify), and (b)
/// `stream_piecewise_fallback` end-to-end when `admittable < PIECE_BYTES`.
#[test]
fn w13_2_c1_parallel_write_recycling_shrink_and_piecewise_fallback() {
  use slates_store::digest::predigest_slab_cap;
  use slates_store::store::{PIECE_BYTES, Store};

  let slab_cap = predigest_slab_cap().get();
  let shrink_payload = w13_2_c1_pattern(PIECE_BYTES * 16 + 777, 0x51);
  let fallback_payload = w13_2_c1_pattern(PIECE_BYTES * 3 + 123, 0x62);
  let (mut store, daemon) = crate::test_store::audit_daemon_stored();
  let _ = git_repository_on(&daemon, "w132c1-shrink");
  let handle = store.handle();
  let shrink_clone = shrink_payload.clone();
  let fallback_clone = fallback_payload.clone();

  let (shrink_landed, fallback_landed) = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      let loc_a = w13_2_c1_assert_shrink_and_recycle(&handle, &shrink_clone, slab_cap).await;
      let loc_b = w13_2_c1_assert_piecewise_fallback(&handle, &fallback_clone).await;
      (loc_a, loc_b)
    },
    HISTORY_PATIENCE,
  );

  daemon.stop();
  store.stop_owner();
  let mut reopened = Store::open(
    crate::test_store::root(store.dir()),
    crate::test_store::SIZING,
  )
  .unwrap();
  let secs_a = reopened.log().sections(&shrink_landed).unwrap();
  assert_eq!(reopened.read_section(&secs_a[0]).unwrap(), shrink_payload);
  let secs_b = reopened.log().sections(&fallback_landed).unwrap();
  assert_eq!(reopened.read_section(&secs_b[0]).unwrap(), fallback_payload);
  reopened.scrub().unwrap();
}

/// Polls `fut` exactly once on the calling shard's real task waker, returning whether it finished.
async fn w13_2_c1_poll_once<F: core::future::Future + Unpin>(fut: &mut F) -> bool {
  let mut polled = false;
  core::future::poll_fn(|cx| {
    if polled {
      return core::task::Poll::Ready(false);
    }
    polled = true;
    match core::pin::Pin::new(&mut *fut).poll(cx) {
      core::task::Poll::Ready(_) => core::task::Poll::Ready(true),
      core::task::Poll::Pending => core::task::Poll::Ready(false),
    }
  })
  .await
}

/// Polls `fut` in bounded cooperative steps until `fut` finishes, `workers == 0`, or at least one
/// `BulkPool` slab has been offloaded (`offloaded_items > before_offloaded`), returning whether
/// `fut` finished.
async fn w13_2_c1_poll_until_offloaded<F: core::future::Future + Unpin>(
  fut: &mut F,
  workers: usize,
  before_offloaded: u64,
) -> bool {
  let deadline = std::time::Instant::now() + HISTORY_PATIENCE;
  while std::time::Instant::now() < deadline {
    let finished = w13_2_c1_poll_once(fut).await;
    if finished || workers == 0 || crate::bulk_pool::counts().offloaded_items > before_offloaded {
      return finished;
    }
    slates_rt::futures::yield_now().await;
  }
  false
}

/// Verifies part `(c)` of [`w13_2_c1_parallel_write_borrowed_drop_and_cancel_zero_leak`]:
/// dropping [`ShardBudgetGuard`] while TLS `STATE` is mutably borrowed (`StateAccess::Borrowed`)
/// restores exact credit with zero leak.
fn w13_2_c1_assert_borrowed_guard_drop() {
  use crate::vcs_store::parallel_read::{ParallelReadBudget, ShardBudgetGuard};
  use slates_store::store::PIECE_BYTES;

  let charge = u64::try_from(PIECE_BYTES * 2).unwrap();
  let budget_before = on_state(|state| state.store.admittable());
  let guard = ShardBudgetGuard::acquire(ParallelReadBudget::Shard, charge).unwrap();
  assert_eq!(
    on_state(|state| state.store.admittable()),
    budget_before - charge
  );
  on_state(|_| drop(guard));
  assert_eq!(
    on_state(|state| state.store.admittable()),
    budget_before,
    "ShardBudgetGuard dropped under StateAccess::Borrowed must restore exact credit"
  );
}

/// Verifies part `(d1)` of [`w13_2_c1_parallel_write_borrowed_drop_and_cancel_zero_leak`]:
/// mid-pipeline `StoreError::NotStaged` after `>= 2` offloaded slabs have completed on `BulkPool`
/// while slab 2 is still in flight cancels cleanly and restores exact `ShardBudget`.
async fn w13_2_c1_assert_mid_pipeline_not_staged(
  handle: &slates_store::owner::StoreHandle,
  slab_cap: usize,
) {
  use slates_store::owner::OwnerError;
  use slates_store::staging::Identity;
  use slates_store::store::{PIECE_BYTES, StoreError};

  // Clamp `admittable` so `fair_budget` admits `max_in_flight == 2` at `slab_cap`: slabs 0..2
  // join on `BulkPool` (`offloaded_items >= before_d1 + 2`) while slab 2 stays in flight when
  // slab 3 triggers `StoreError::NotStaged`.
  let blocks = u64::try_from(slab_cap.div_ceil(PIECE_BYTES)).unwrap();
  let digest_width = u64::try_from(core::mem::size_of::<Identity>()).unwrap();
  let one_cap_charge = u64::try_from(slab_cap).unwrap() + blocks * digest_width;
  let inbox = u64::try_from(crate::bulk_pool::INBOX_SLOTS).unwrap().max(1);
  let leave_d1 = (one_cap_charge * 2 + 64) * inbox;
  let _clamp_d1 = w13_2_c1_clamp_admittable(leave_d1);

  let three_slabs = w13_2_c1_pattern(slab_cap * 3, 0x73);
  let (id_short, len_short) = w13_2_c1_stage_payload(&three_slabs);
  let workers = crate::bulk_pool::worker_count();
  let budget_d1 = on_state(|state| state.store.admittable());
  let before_d1 = crate::bulk_pool::counts().offloaded_items;
  let err = w13_2_c1_land_one_payload(
    handle,
    1,
    (id_short, len_short + u64::try_from(slab_cap).unwrap()),
  )
  .await;
  assert!(matches!(err, Err(OwnerError::Store(StoreError::NotStaged))));
  let after_d1 = crate::bulk_pool::counts().offloaded_items;
  if workers >= 1 {
    assert!(
      after_d1 >= before_d1 + 2,
      "expected >= 2 BulkPool offloaded slabs before mid-pipeline NotStaged, got delta {}",
      after_d1.saturating_sub(before_d1)
    );
  }
  w13_2_c1_wait_budget_restored(budget_d1).await;
}

/// Verifies part `(d2)` of [`w13_2_c1_parallel_write_borrowed_drop_and_cancel_zero_leak`]:
/// dropping an active `land_payload_parallel` future AFTER `BulkPool` helpers have genuinely
/// offloaded slabs (never before `section_predigest` returns) cancels cleanly with zero
/// `ShardBudget` leak.
async fn w13_2_c1_assert_mid_flight_cancel(
  handle: &slates_store::owner::StoreHandle,
  slab_cap: usize,
) {
  use slates_store::log::{Header, Tool};

  let four_slabs = w13_2_c1_pattern(slab_cap * 4, 0x84);
  let pack_cancel = w13_2_c1_stage_payload(&four_slabs);
  let workers = crate::bulk_pool::worker_count();
  let before_offloaded = crate::bulk_pool::counts().offloaded_items;
  let budget_d2 = on_state(|state| state.store.admittable());
  let header = Header {
    tool: Tool::Git,
    repository: 0xC1,
    sequence: 2,
    judged_over: 1,
    grant: handle.grant(),
    work: 2,
    time_ns: 2000,
    sections: 1,
  };
  let mut open = handle.begin(header).await.unwrap();
  {
    let mut fut = Box::pin(crate::git_push::parallel_write::land_payload_parallel(
      &mut open,
      pack_cancel,
    ));
    let finished = w13_2_c1_poll_until_offloaded(&mut fut, workers, before_offloaded).await;
    assert!(
      !finished,
      "multi-slab parallel write must suspend mid-flight before completion"
    );
    if workers >= 1 {
      assert!(
        crate::bulk_pool::counts().offloaded_items > before_offloaded,
        "mid-flight cancellation must observe >= 1 BulkPool offloaded slab before drop"
      );
    }
    drop(fut);
  }
  drop(open);
  w13_2_c1_wait_budget_restored(budget_d2).await;
}

/// Wave 13.2 `W13.2-C1`: proves zero `ShardBudget` leaks and clean `Store::scrub()` across:
/// (c) `ShardBudgetGuard` dropped while TLS `STATE` is mutably borrowed (`StateAccess::Borrowed`);
/// (d1) mid-pipeline `StoreError::NotStaged` error while earlier slabs are digesting on `BulkPool`;
/// (d2) mid-flight future drop / cancellation while `BulkPool` helpers are actively digesting.
#[test]
fn w13_2_c1_parallel_write_borrowed_drop_and_cancel_zero_leak() {
  use slates_store::digest::predigest_slab_cap;
  use slates_store::store::Store;

  let slab_cap = predigest_slab_cap().get();
  let (mut store, daemon) = crate::test_store::audit_daemon_stored();
  let _ = git_repository_on(&daemon, "w132c1-shrink");
  let handle = store.handle();

  crate::test_store::run_on_first(
    &daemon,
    move || async move {
      w13_2_c1_assert_borrowed_guard_drop();
      w13_2_c1_assert_mid_pipeline_not_staged(&handle, slab_cap).await;
      w13_2_c1_assert_mid_flight_cancel(&handle, slab_cap).await;
    },
    HISTORY_PATIENCE,
  );

  daemon.stop();
  store.stop_owner();
  let mut reopened = Store::open(
    crate::test_store::root(store.dir()),
    crate::test_store::SIZING,
  )
  .unwrap();
  reopened.scrub().unwrap();
}

/// A commit of `tree` after `parents`, in its format, whose message is `subject`: its id and bytes.
fn w13_2_e_commit(tree: ObjectId, parents: &[ObjectId], subject: &str) -> (ObjectId, Vec<u8>) {
  use slates_git::object_name::{Kind, name_of};
  let mut text = format!("tree {tree}\n");
  for parent in parents {
    text.push_str(&format!("parent {parent}\n"));
  }
  text.push_str(
    "author A <a@example.com> 1700000000 +0000\ncommitter A <a@example.com> 1700000000 +0000\n\n",
  );
  text.push_str(subject);
  text.push('\n');
  let bytes = text.into_bytes();
  let id = name_of(tree.format(), Kind::Commit, &bytes).unwrap();
  (id, bytes)
}

/// A history of an unsigned root, an unsigned child of it, and a merge of both, as a pack: the child's id, the
/// merge's id, and the pack.
fn w13_2_e_merged_history() -> (ObjectId, ObjectId, Vec<u8>) {
  use slates_git::object_name::{Kind, name_of};
  let blob = b"a file every commit holds\n".to_vec();
  let blob_id = name_of(ObjectFormat::Sha1, Kind::Blob, &blob).unwrap();
  let mut tree = b"100644 f.txt\0".to_vec();
  tree.extend_from_slice(blob_id.as_bytes());
  let tree_id = name_of(ObjectFormat::Sha1, Kind::Tree, &tree).unwrap();
  let (root, root_bytes) = w13_2_e_commit(tree_id, &[], "root");
  let (child, child_bytes) = w13_2_e_commit(tree_id, &[root], "child");
  let (merge, merge_bytes) = w13_2_e_commit(tree_id, &[child, root], "merge");
  let pack = pack_of_objects(&[
    (Kind::Commit, root_bytes),
    (Kind::Commit, child_bytes),
    (Kind::Commit, merge_bytes),
    (Kind::Tree, tree),
    (Kind::Blob, blob),
  ]);
  (child, merge, pack)
}

/// The words each refused command of `received` was refused with, empty for one that landed.
fn w13_2_e_refusals(received: &Received) -> Vec<String> {
  received
    .outcomes
    .iter()
    .map(|outcome| match outcome {
      Outcome::Ok(_) => String::new(),
      Outcome::Ng(declined) => String::from_utf8_lossy(&declined.hook).into_owned(),
    })
    .collect()
}

/// `request` pushed to `repository` a step at a time, `between` run on the shard once the push has compiled its first
/// policy, after the step that judged its first ref: what was received, and the policies the push compiled and reused.
async fn w13_2_e_pushed_with(
  repository: RepositoryId,
  request: &[u8],
  between: impl FnOnce(&mut ShardState),
) -> (Received, u64, u64) {
  let counted = |state: &ShardState| {
    [super::POLICY_COMPILES, super::POLICY_REUSES]
      .map(|name| state.refusals.get(name).copied().unwrap_or(0))
  };
  let before = on_state(|state| counted(state));
  let (_, mut push) = on_state(|state| started(state, repository));
  on_state(|state| push.input(state, request)).expect("taken");
  on_state(|state| push.end(state)).expect("ended");
  let mut between = Some(between);
  let mut answer = Vec::new();
  let received = loop {
    match on_state(|state| push.answer_step(state, &mut answer)).expect("answered") {
      Answering::Answered(received) => break *received,
      Answering::Turned => {
        slates_rt::futures::yield_now().await;
        carry_awaited(&mut push).await.expect("carried");
      }
      #[cfg(unix)]
      step @ Answering::Hook(_) => panic!("no hook runs here: {step:?}"),
    }
    if on_state(|state| counted(state))[0] > before[0]
      && let Some(between) = between.take()
    {
      on_state(between);
    }
  };
  dropped_in_a_step(push);
  assert!(
    between.is_none(),
    "the push compiled a policy before it ended"
  );
  let [compiled, reused] = on_state(|state| counted(state));
  (received, compiled - before[0], reused - before[1])
}

/// W13.2-E item 1 (A-622 part 2, A-644): a push compiles its repository's policy once for all its refs, again the
/// moment its owner sets another, and judges each ref by every requirement a rule imposes whether the policy was
/// compiled for it or kept. Do: (1) push three new refs at one commit under a policy allowing all, and once the first
/// is judged set one denying submits on the second; (2) push four refs under a policy of signed commits on two and a
/// linear history on one: an unsigned commit to each signed ref, a merge to the linear one, and a commit to a free one.
/// Expect: (1) the first and third land and the second is refused by the rule set meanwhile, two policies compiled; (2)
/// each ruled ref refused for its own requirement, the second signed ref as the first, the free ref landed, and one
/// policy compiled for all four. Red before: one policy read as the push began judged every ref, so (1)'s second ref
/// landed after its rule was set.
#[test]
fn git_push_mid_push_policy_version_change_recompiles_and_signed_linear_still_refuse() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let moved = git_repository_on(&daemon, "policy-moved");
  let ruled = git_repository_on(&daemon, "policy-ruled");
  let (child, merge, pack) = w13_2_e_merged_history();
  let (moved_by, ruled_by) = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      let one = child.to_string();
      let three: [(&str, &str, &[u8]); 3] = [
        ("", &one, b"refs/heads/first"),
        ("", &one, b"refs/heads/second"),
        ("", &one, b"refs/heads/third"),
      ];
      let moved_by = w13_2_e_pushed_with(moved, &request(&three, CAPABILITIES, &pack), |state| {
        let rules = vec![deny(PolicyRight::Submit, "refs/heads/second")];
        set_policy(state, "policy-moved", 0, (rules, Vec::new()));
      })
      .await;
      on_state(|state| {
        let rules = vec![
          deny(PolicyRight::UnsignedCommit, "refs/heads/signed-a"),
          deny(PolicyRight::MergeCommit, "refs/heads/linear"),
          deny(PolicyRight::UnsignedCommit, "refs/heads/signed-b"),
        ];
        set_policy(state, "policy-ruled", 0, (rules, Vec::new()));
      });
      let merged = merge.to_string();
      let four: [(&str, &str, &[u8]); 4] = [
        ("", &one, b"refs/heads/signed-a"),
        ("", &merged, b"refs/heads/linear"),
        ("", &one, b"refs/heads/signed-b"),
        ("", &one, b"refs/heads/free"),
      ];
      let ruled_by = w13_2_e_pushed_with(ruled, &request(&four, CAPABILITIES, &pack), |_| {}).await;
      (moved_by, ruled_by)
    },
    HISTORY_PATIENCE,
  );
  daemon.stop();

  let (received, compiled, reused) = moved_by;
  let refusals = w13_2_e_refusals(&received);
  assert_eq!(
    reasons(&received)
      .iter()
      .map(|reason| reason == b"ok")
      .collect::<Vec<_>>(),
    [true, false, true],
    "{refusals:?}"
  );
  assert!(
    refusals[1].contains("refs/heads/second") && refusals[1].contains("rule 0"),
    "refused by the rule set while the push decided: {refusals:?}"
  );
  assert_eq!(
    compiled, 2,
    "the policy the push began under, then the one set"
  );
  assert_eq!(reused, 1, "the third ref judged by the second's policy");

  let (received, compiled, reused) = ruled_by;
  let refusals = w13_2_e_refusals(&received);
  for (at, (name, commit, rule)) in [
    ("refs/heads/signed-a", "", "signed commits required"),
    (
      "refs/heads/linear",
      &*merge.to_string(),
      "linear history required",
    ),
    ("refs/heads/signed-b", "", "signed commits required"),
  ]
  .into_iter()
  .enumerate()
  {
    assert!(
      refusals[at].contains(name) && refusals[at].contains(commit) && refusals[at].contains(rule),
      "{name}: {refusals:?}"
    );
  }
  assert_eq!(reasons(&received)[3], b"ok", "{refusals:?}");
  assert_eq!((compiled, reused), (1, 3), "one policy for the four refs");
}

/// What one push of [`git_push_inc_single_message_and_homing_shortfall_forgets_landing`] left.
struct W132EInc {
  outcome: Result<Vec<u8>, String>,
  records: usize,
  sequences: Vec<u64>,
  counted: [u64; 4],
  settled: bool,
}

/// `request` pushed to `repository` as an edge drives it, the shard's publications refused from its homing's ask to its
/// landing's answer where `unpublished`, so what its homes kept is never durable: what it left.
async fn w13_2_e_inc(
  disk: slates_store::owner::StoreHandle,
  repository: RepositoryId,
  request: Vec<u8>,
  unpublished: bool,
) -> W132EInc {
  let names = [
    super::SMALL_SINGLE_MESSAGE_LANDS,
    super::PUSH_LANDED,
    super::PUSH_UNLANDED,
    super::PUSH_UNHOMED_FORGOTTEN,
  ];
  let counted =
    |state: &ShardState| names.map(|name| state.refusals.get(name).copied().unwrap_or(0));
  let settles = |state: &ShardState| {
    let of = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
    of(crate::vcs_store::homes::SETTLED) + of(crate::vcs_store::homes::SETTLE_UNANSWERED)
  };
  let (before, owed) = on_state(|state| (counted(state), settles(state)));
  let (_, mut push) = on_state(|state| started(state, repository));
  on_state(|state| push.input(state, &request)).expect("taken");
  on_state(|state| push.end(state)).expect("ended");
  let mut answer = Vec::new();
  let outcome = loop {
    match on_state(|state| push.answer_step(state, &mut answer)) {
      Err(failed) => break Err(format!("{failed:?}")),
      Ok(Answering::Answered(_)) => break Ok(answer),
      Ok(Answering::Turned) => {
        slates_rt::futures::yield_now().await;
        let left = unpublished.then_some(0);
        crate::verbs::PUBLICATIONS_LEFT.with(|publications| publications.set(left));
        let carried = carry_awaited(&mut push).await;
        crate::verbs::PUBLICATIONS_LEFT.with(|publications| publications.set(None));
        carried.expect("carried");
      }
      #[cfg(unix)]
      Ok(step @ Answering::Hook(_)) => break Err(format!("no hook runs here: {step:?}")),
    }
  };
  dropped_in_a_step(push);
  let settled = settled(owed + 1).await;
  let sequences = disk
    .changesets(u128::from_be_bytes(repository.bytes), 0, usize::MAX)
    .await
    .expect("the store's rows")
    .iter()
    .map(|landed| landed.sequence)
    .collect();
  let (records, after) = on_state(|state| (records(state, repository), counted(state)));
  W132EInc {
    outcome,
    records,
    sequences,
    counted: core::array::from_fn(|at| after[at] - before[at]),
    settled,
  }
}

/// W13.2-E item 4 (A-767 C5; C5 part 2b): a push whose names and pack fit one piece lands through one request of the
/// node's store, its homes' publication awaited while it lands, and one whose homes never publish leaves nothing
/// behind. Do: on a store-backed shard push stock git's `create` to one repository as an edge drives it; push it to a
/// second with the shard's publications refused from its homing to its landing's answer; then push it to the second
/// again, unhindered. Expect: the first landed in one message as its repository's changeset 1, one record; the second
/// refused `Unlanded(HomedShort)`, its changeset landed and forgotten, so the store holds none and the register no
/// record, its region holds settled; the third landed as the first, as changeset 2, the forgotten one's number unused. Red before: the landing crossed to the store's thread six
/// times (the one-message count zero), and its homes' publication was awaited before it was asked.
#[test]
fn git_push_inc_single_message_and_homing_shortfall_forgets_landing() {
  let (store, daemon) = crate::test_store::audit_daemon_of_stored(1);
  let landed = git_repository_on(&daemon, "inc-landed");
  let unhomed = git_repository_on(&daemon, "inc-unhomed");
  let create = chain()[0].0.request.to_vec();
  let disk = store.handle();
  let [first, short, again] = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      let first = w13_2_e_inc(disk.clone(), landed, create.clone(), false).await;
      let short = w13_2_e_inc(disk.clone(), unhomed, create.clone(), true).await;
      let again = w13_2_e_inc(disk, unhomed, create, false).await;
      [first, short, again]
    },
    HISTORY_PATIENCE,
  );
  let held = total_region_held(&daemon, 1);
  daemon.stop();

  assert_inc_landed(&first, 1, "unhindered");
  assert_inc_unhomed(&short);
  assert_inc_landed(&again, 2, "pushed again after a shortfall");
  assert!(
    !again.sequences.contains(&1),
    "the forgotten changeset stays gone: {:?}",
    again.sequences
  );
  assert!(
    held > 0,
    "the landed pushes' contents stay held by their records"
  );
}

/// Asserts `pushed` landed in one message as its repository's changeset `sequence`, its register naming it.
fn assert_inc_landed(pushed: &W132EInc, sequence: u64, label: &str) {
  assert!(pushed.outcome.is_ok(), "{label}: {:?}", pushed.outcome);
  assert_eq!(pushed.counted, [1, 1, 0, 0], "{label}: one message, landed");
  assert!(
    pushed.sequences.contains(&sequence),
    "{label}: {:?}",
    pushed.sequences
  );
  assert_eq!(pushed.records, 1, "{label}");
}

/// Asserts `short`, whose homes never published what they kept, was refused and left nothing: its changeset landed as
/// its repository's first and forgotten, no record, its region holds let go.
fn assert_inc_unhomed(short: &W132EInc) {
  assert_eq!(short.outcome, Err("Unlanded(HomedShort)".to_owned()));
  assert_eq!(
    short.counted,
    [1, 0, 1, 1],
    "landed in one message, then forgotten and counted unlanded"
  );
  assert!(
    !short.sequences.contains(&1),
    "nothing of it in the store: {:?}",
    short.sequences
  );
  assert_eq!(short.records, 0, "nothing of it in the register");
  assert!(short.settled, "its region holds were let go");
}

/// Shape: the content store windows [`git_push_hashes_every_window_of_its_pack_on_the_bulk_helpers`]'s pack fills
/// before its last, shorter one.
const W13_2_E_PACK_WINDOWS: usize = 5;

/// W13.2-E item 2 (§4.17.1 "A push's intake"): a push's pack is hashed off its shard, every window of it. Do: push a
/// commit of one file that does not compress, its pack [`W13_2_E_PACK_WINDOWS`] windows and a part of one long, a small
/// piece at a time as an edge drives it, to one repository; push the same objects in one step (its pack hashed on the
/// shard) to another. Expect: both land; the first kept every window of its pack, the last short one too, under a hash
/// the helpers made, and the second none; and both stores hold the pack under the one identity, the plain BLAKE3 of its
/// bytes.
#[test]
fn git_push_hashes_every_window_of_its_pack_on_the_bulk_helpers() {
  use slates_git::object_name::{Kind, name_of};
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  crate::test_store::keep_landed(&daemon);
  let piped = git_repository_on(&daemon, "pack-hashed-away");
  let stepped = git_repository_on(&daemon, "pack-hashed-here");
  let ((piped_answer, piped_windows), (stepped_answer, stepped_windows), (windows, held)) =
    crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let window = on_state(|state| state.store.content.chunk_bytes());
        let blob =
          crate::vcs_store::tests::incompressible(window * W13_2_E_PACK_WINDOWS + window / 3);
        let blob_id = name_of(ObjectFormat::Sha1, Kind::Blob, &blob).unwrap();
        let mut tree = b"100644 big.bin\0".to_vec();
        tree.extend_from_slice(blob_id.as_bytes());
        let tree_id = name_of(ObjectFormat::Sha1, Kind::Tree, &tree).unwrap();
        let (commit, commit_bytes) = w13_2_e_commit(tree_id, &[], "a file longer than a window");
        let pack = pack_of_objects(&[
          (Kind::Commit, commit_bytes),
          (Kind::Tree, tree),
          (Kind::Blob, blob),
        ]);
        let create = request(
          &[("", &commit.to_string(), b"refs/heads/main")],
          CAPABILITIES,
          &pack,
        );
        let counted = || {
          on_state(|state| {
            state
              .refusals
              .get(super::PREHASHED_PACK_WINDOWS)
              .copied()
              .unwrap_or(0)
          })
        };
        let before = counted();
        let (_, received) = pipelined_drive(piped, &create).await.expect("piped");
        let between = counted();
        let in_steps = pushed_awaited(stepped, &create).await;
        let after = counted();
        let held = on_state(|state| {
          crate::vcs_store::within_budget(state, 0, |stores| {
            let content = stores.content_mut().expect("the store");
            let len = u64::try_from(pack.len()).unwrap();
            content.object_bytes(&slates_vcs::ContentId::of(&pack), len) == Some(pack.clone())
          })
        });
        (
          (reasons(&received), between - before),
          (reasons(&in_steps), after - between),
          (pack.len().div_ceil(window), held),
        )
      },
      HISTORY_PATIENCE,
    );
  daemon.stop();
  assert_eq!(piped_answer, [b"ok"]);
  assert_eq!(stepped_answer, [b"ok"]);
  assert!(
    windows > W13_2_E_PACK_WINDOWS,
    "the pack ends in a short window"
  );
  assert_eq!(
    (piped_windows, stepped_windows),
    (u64::try_from(windows).unwrap(), 0),
    "every window hashed away from the shard, none of the stepped push's"
  );
  assert!(held, "the pack is named by the BLAKE3 of its bytes");
}

/// Shape: the objects of [`git_push_orders_its_objects_and_builds_its_position_tables_on_the_bulk_helpers`]'s pack
/// beside its commit, tree and file: past two tables of position rows at a 256 KiB window.
const W13_2_E_OBJECTS: usize = 16_000;

/// W13.2-E item 3 (A-722 part 3): a large push's objects are put in order and its index's tables built beside its
/// shard, and the store it leaves is the one its own turns make. Do: push a commit of one file with
/// [`W13_2_E_OBJECTS`] more small blobs in its pack, as an edge drives it, to one repository with the shard's bulk
/// helpers and to another with none. Expect: both land; where the shard has helpers every object of the first was
/// ordered by them and every table but the one that holds both kinds of row built by them, and neither of the second's;
/// every object is found by its name and by its position in both, at the same one; and the second's tables are the
/// first's, byte for byte, so the store they share keeps no table more for it.
#[test]
fn git_push_orders_its_objects_and_builds_its_position_tables_on_the_bulk_helpers() {
  use slates_git::object_name::{Kind, name_of};
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  crate::test_store::keep_landed(&daemon);
  let helped = git_repository_on(&daemon, "sealed-beside");
  let alone = git_repository_on(&daemon, "sealed-alone");
  let (workers, sealed, positions) = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      let named = |kind, bytes: &[u8]| name_of(ObjectFormat::Sha1, kind, bytes).unwrap();
      let file = b"the one file the commit holds\n".to_vec();
      let mut tree = b"100644 f.txt\0".to_vec();
      tree.extend_from_slice(named(Kind::Blob, &file).as_bytes());
      let (commit, commit_bytes) = w13_2_e_commit(named(Kind::Tree, &tree), &[], "one file");
      let mut objects = vec![
        (Kind::Commit, commit_bytes),
        (Kind::Tree, tree),
        (Kind::Blob, file),
      ];
      objects
        .extend((0..W13_2_E_OBJECTS).map(|at| (Kind::Blob, format!("beside {at}\n").into_bytes())));
      let ids: Vec<ObjectId> = objects
        .iter()
        .map(|(kind, bytes)| named(*kind, bytes))
        .collect();
      let create = request(
        &[("", &commit.to_string(), b"refs/heads/main")],
        CAPABILITIES,
        &pack_of_objects(&objects),
      );
      let counted = || {
        on_state(|state| {
          [super::PARALLEL_SORTED_ENTRIES, super::PARALLEL_INDEX_TABLES]
            .map(|name| state.refusals.get(name).copied().unwrap_or(0))
        })
      };
      let tables = |repository| {
        on_state(|state| {
          let (content, _) = state.vcs_stores.git_ref(repository).expect("its store");
          content.census().tables
        })
      };
      let workers = crate::bulk_pool::batch_worker_slots();
      let mut sealed = Vec::new();
      for repository in [helped, alone] {
        let before = counted();
        let inline = (repository == alone).then(crate::bulk_pool::TestInlineGuard::disable);
        let (_, received) = pipelined_drive(repository, &create).await.expect("pushed");
        drop(inline);
        let after = counted();
        sealed.push((
          reasons(&received),
          [after[0] - before[0], after[1] - before[1]],
          tables(repository),
        ));
      }
      let positions = [helped, alone].map(|repository| {
        on_state(|state| {
          let (content, store) = state.vcs_stores.git_ref(repository).expect("its store");
          ids
            .iter()
            .map(|id| {
              let held = store.repository.object(content, id).expect("every object");
              let there = store.repository.id_at(content, held.position);
              assert_eq!(there, Some(*id), "found by its position too");
              held.position
            })
            .collect::<Vec<u64>>()
        })
      });
      (workers, sealed, positions)
    },
    HISTORY_PATIENCE,
  );
  daemon.stop();
  let (beside, alone) = (&sealed[0], &sealed[1]);
  assert_eq!(
    (&beside.0, &alone.0),
    (&vec![b"ok".to_vec()], &vec![b"ok".to_vec()])
  );
  assert_eq!(
    alone.1,
    [0, 0],
    "no helper, nothing sealed beside the shard"
  );
  assert_eq!(positions[0], positions[1], "one order however it was made");
  assert_eq!(
    beside.2, alone.2,
    "the same tables, so the store keeps none more for the second"
  );
  if workers == 0 {
    eprintln!(
      "SKIPPED: this host leaves no CPU for a bulk helper, so none can seal beside the shard"
    );
    return;
  }
  let objects = u64::try_from(W13_2_E_OBJECTS).unwrap() + 3;
  assert_eq!(beside.1[0], objects, "every object ordered by the helpers");
  assert!(beside.2 > 2, "{} tables", beside.2);
  assert_eq!(
    beside.1[1],
    beside.2 - 1,
    "every table built by them but the one of both kinds of row"
  );
}

/// Polls `future` once: what it answered, none where it waits.
async fn w13_2_e_polled_once<F: Future + ?Sized>(
  mut future: core::pin::Pin<&mut F>,
) -> Option<F::Output> {
  core::future::poll_fn(|waiting| match future.as_mut().poll(waiting) {
    core::task::Poll::Ready(output) => core::task::Poll::Ready(Some(output)),
    core::task::Poll::Pending => core::task::Poll::Ready(None),
  })
  .await
}

/// `request` pushed to `repository` as an edge drives it up to its landing: the push, and the landing it asks of its
/// edge.
async fn w13_2_e_asked_to_land(
  repository: RepositoryId,
  request: &[u8],
) -> (ReceivePack, Box<super::Landing>) {
  let (_, mut push) = on_state(|state| started(state, repository));
  on_state(|state| push.input(state, request)).expect("taken");
  on_state(|state| push.end(state)).expect("ended");
  let landing = w13_2_e_asks_to_land(&mut push).await;
  (push, landing)
}

/// Steps `push`, read whole, as an edge does up to its landing: the landing it asks of its edge.
async fn w13_2_e_asks_to_land(push: &mut ReceivePack) -> Box<super::Landing> {
  loop {
    let step = on_state(|state| push.answer_step(state, &mut Vec::new())).expect("a step");
    assert!(
      matches!(step, Answering::Turned),
      "answered before it landed"
    );
    push.bring_back_waited().await;
    slates_rt::futures::yield_now().await;
    match push.take_homing() {
      Some(super::Carry::Land(landing)) => return landing,
      Some(asked) => {
        let (origin, shards) = on_state(|state| (state.shard, state.shards.clone()));
        let carried = super::carry(origin, &shards, asked).await;
        on_state(|state| push.homed(state, carried));
      }
      None => {}
    }
  }
}

/// The sequences of `repository`'s changesets on the node's store: asked of its thread behind whatever was asked before.
async fn w13_2_e_changesets(
  disk: &slates_store::owner::StoreHandle,
  repository: RepositoryId,
) -> Vec<u64> {
  disk
    .changesets(u128::from_be_bytes(repository.bytes), 0, usize::MAX)
    .await
    .expect("the store's rows")
    .iter()
    .map(|landed| landed.sequence)
    .collect()
}

/// When [`w13_2_e_cut_landing`] drops a landing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum W132ECut {
  /// Once the store is asked for it.
  Asked,
  /// Once the store has also answered that it landed.
  Answered,
  /// As [`W132ECut::Answered`], the landing and its homes' publication driven with nothing to forget it: the fault
  /// itself, so a test that passes without meeting it is seen.
  Unguarded,
}

/// `landing` driven as `cut` has it driven, its homes never answering whether they published what they kept.
fn w13_2_e_landing(
  cut: W132ECut,
  landing: Box<super::Landing>,
) -> core::pin::Pin<Box<dyn Future<Output = ()>>> {
  let unanswered = core::future::pending::<bool>();
  match cut {
    W132ECut::Unguarded => Box::pin(async move {
      let (_landed, _published) =
        super::join_two(super::landed_in_pieces(*landing), unanswered).await;
    }),
    W132ECut::Asked | W132ECut::Answered => Box::pin(async move {
      super::landed_beside(*landing, unanswered).await;
    }),
  }
}

/// Asserts the store answered that `repository`'s changeset `sequence` landed, and that `landing`, which has seen so,
/// goes on: none of its homes has answered.
async fn w13_2_e_landed_unpublished(
  disk: &slates_store::owner::StoreHandle,
  (repository, sequence): (RepositoryId, u64),
  landing: core::pin::Pin<&mut dyn Future<Output = ()>>,
) {
  let held = w13_2_e_changesets(disk, repository).await;
  assert!(held.contains(&sequence), "landed: {held:?}");
  let ended = w13_2_e_polled_once(landing).await;
  assert!(ended.is_none(), "no home has answered");
}

/// The changesets counted forgotten for want of a home, and those counted kept.
fn w13_2_e_unhomed() -> [u64; 2] {
  on_state(|state| {
    [super::PUSH_UNHOMED_FORGOTTEN, super::PUSH_UNHOMED_KEPT]
      .map(|name| state.refusals.get(name).copied().unwrap_or(0))
  })
}

/// Waits until a changeset is counted past `before` ([`w13_2_e_unhomed`]), or [`SETTLE_TURNS`] answers of the store
/// have come with none: what a landing's drop owes the store is asked by a task of its own, and the store answers in the
/// order it is asked.
async fn w13_2_e_unhomed_counted(
  disk: &slates_store::owner::StoreHandle,
  repository: RepositoryId,
  before: [u64; 2],
) {
  for _ in 0..SETTLE_TURNS {
    if w13_2_e_unhomed() != before {
      return;
    }
    slates_rt::futures::yield_now().await;
    w13_2_e_changesets(disk, repository).await;
  }
}

/// Drops the landing of `request`, pushed to `repository`, at `cut`, while none of its homes has answered whether it
/// published what it kept. The changesets counted forgotten, those counted kept, and the sequences the store holds of the repository that it did
/// not before the push.
async fn w13_2_e_cut_landing(
  disk: &slates_store::owner::StoreHandle,
  repository: RepositoryId,
  request: &[u8],
  cut: W132ECut,
) -> ([u64; 2], Vec<u64>) {
  let before = w13_2_e_unhomed();
  let held_before = w13_2_e_changesets(disk, repository).await;
  let (push, landing) = w13_2_e_asked_to_land(repository, request).await;
  let sequence = landing.sequence();
  let mut landing = w13_2_e_landing(cut, landing);
  let ended = w13_2_e_polled_once(landing.as_mut()).await;
  assert!(ended.is_none(), "the store has yet to answer");
  if cut != W132ECut::Asked {
    w13_2_e_landed_unpublished(disk, (repository, sequence), landing.as_mut()).await;
  }
  drop(landing);
  dropped_in_a_step(push);
  w13_2_e_unhomed_counted(disk, repository, before).await;
  let after = w13_2_e_unhomed();
  let mut left = w13_2_e_changesets(disk, repository).await;
  left.retain(|held| !held_before.contains(held));
  ([after[0] - before[0], after[1] - before[1]], left)
}

/// W13.2-E review R1, P1 (C5 part 2b): a push whose edge goes away mid-landing (its client gone, its task reaped) leaves
/// no changeset no record will name. Do: push stock git's `create` up to its landing, its homes never answering whether
/// they published what they kept, and drop the landing once the store is asked for it; then the same to a second
/// repository, dropped once the store has answered that it landed; and to a third, its landing driven as it was before,
/// with nothing to forget it. Expect: each of the first two changesets forgotten and counted so, none kept, and
/// the store holding none of either repository's; the third still there with no record to name it, which is the fault.
#[test]
fn landed_and_published_cancel_drop_must_not_leave_unhomed_changeset_on_disk() {
  let (store, daemon) = crate::test_store::audit_daemon_of_stored(1);
  let asked = git_repository_on(&daemon, "cut-asked");
  let answered = git_repository_on(&daemon, "cut-answered");
  let unguarded = git_repository_on(&daemon, "cut-unguarded");
  let create = chain()[0].0.request.to_vec();
  let disk = store.handle();
  let [asked, answered, unguarded] = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      let asked = w13_2_e_cut_landing(&disk, asked, &create, W132ECut::Asked).await;
      let answered = w13_2_e_cut_landing(&disk, answered, &create, W132ECut::Answered).await;
      let unguarded = w13_2_e_cut_landing(&disk, unguarded, &create, W132ECut::Unguarded).await;
      [asked, answered, unguarded]
    },
    HISTORY_PATIENCE,
  );
  daemon.stop();
  let forgotten = ([1, 0], Vec::new());
  assert_eq!(asked, forgotten, "dropped once asked");
  assert_eq!(answered, forgotten, "dropped once answered");
  assert_eq!(
    unguarded,
    ([0, 0], vec![1]),
    "left with nothing to forget it"
  );
}

/// The shard's counters `names`, as they stand.
fn w13_2_e_counts<const N: usize>(names: [&str; N]) -> [u64; N] {
  on_state(|state| names.map(|name| state.refusals.get(name).copied().unwrap_or(0)))
}

/// Turns the shard [`SETTLE_TURNS`] times, whatever else waits on it run each time.
async fn w13_2_e_turned() {
  for _ in 0..SETTLE_TURNS {
    slates_rt::futures::yield_now().await;
  }
}

/// The changeset `sequence` of `repository` on `disk`, owed the store's forgetting as a landing dropped mid-way owes its
/// own.
fn w13_2_e_owed(
  disk: &slates_store::owner::StoreHandle,
  (repository, sequence): (RepositoryId, u64),
) {
  super::forget_later(super::UnnamedChangeset {
    disk: disk.clone(),
    repository: u128::from_be_bytes(repository.bytes),
    sequence,
  });
}

/// Pushes `request` to `repository`, and asserts it refused because the shard may have no landing more under way: typed,
/// counted, and before anything of it is homed, landed or recorded.
async fn w13_2_e_refused_at_bound(
  disk: &slates_store::owner::StoreHandle,
  repository: RepositoryId,
  request: &[u8],
) {
  let names = [super::PUSH_FORGETS_AT_BOUND, super::OVERLAPPED_HOME_PAIRS];
  let held = w13_2_e_changesets(disk, repository).await;
  let before = w13_2_e_counts(names);
  let pushed = w13_2_e_inc(disk.clone(), repository, request.to_vec(), false).await;
  let after = w13_2_e_counts(names);
  assert_eq!(pushed.outcome, Err("Unlanded(AttemptsAtBound)".to_owned()));
  assert_eq!((pushed.records, pushed.sequences), (0, held));
  assert_eq!(
    [after[0] - before[0], after[1] - before[1]],
    [1, 0],
    "counted, with no homing asked"
  );
}

/// On a shard whose forget task waits for the store, owes all but one of the changesets the shard may and leaves a
/// landing of `request` to `cut` under way, then drops it, then owes one more. Asserts a push to `refused` refused both
/// while the landing is under way and once it is dropped; the bound owed, the dropped landing's changeset the last of
/// it and none kept for want of a place; and the one past it kept instead, the queue no longer.
async fn w13_2_e_owed_to_its_bound(
  disk: &slates_store::owner::StoreHandle,
  (cut, refused): (RepositoryId, RepositoryId),
  request: &[u8],
) {
  let (push, landing) = w13_2_e_asked_to_land(cut, request).await;
  let bound = on_state(|state| super::forget_bound(state));
  // Sequences no landing here reaches, so the store has nothing of them to forget.
  for back in 1..u64::try_from(bound).unwrap() {
    w13_2_e_owed(disk, (refused, u64::MAX - back));
  }
  let mut landing = w13_2_e_landing(W132ECut::Asked, landing);
  let ended = w13_2_e_polled_once(landing.as_mut()).await;
  assert_eq!((ended, super::unnamed_len()), (None, bound - 1));
  w13_2_e_refused_at_bound(disk, refused, request).await;
  drop(landing);
  dropped_in_a_step(push);
  assert_eq!((super::unnamed_len(), w13_2_e_unhomed()), (bound, [0, 0]));
  w13_2_e_refused_at_bound(disk, refused, request).await;
  w13_2_e_owed(disk, (refused, u64::MAX));
  assert_eq!((super::unnamed_len(), w13_2_e_unhomed()), (bound, [0, 1]));
}

/// Waits until the shard owes the store's forgetting nothing and what it asked last is counted, or twice the answers of
/// the store forgetting `owed` changesets one after another takes have come with some owed still.
async fn w13_2_e_all_forgotten(
  disk: &slates_store::owner::StoreHandle,
  (repository, owed): (RepositoryId, usize),
) {
  for _ in 0..(4 * owed).max(SETTLE_TURNS) {
    if super::unnamed_len() == 0 {
      break;
    }
    w13_2_e_changesets(disk, repository).await;
  }
  w13_2_e_changesets(disk, repository).await;
  w13_2_e_turned().await;
}

/// On a shard whose queue is at its bound with no task forgetting it, turns the shard, then pushes `request` to
/// `refused` until it lands. Asserts nothing forgotten by waiting; the first push refused too, and everything owed
/// forgotten after it, `cut`'s landed changeset the one the store held; and the second landed.
async fn w13_2_e_drained_by_a_push(
  disk: &slates_store::owner::StoreHandle,
  (cut, refused): (RepositoryId, RepositoryId),
  request: &[u8],
) {
  let owed = super::unnamed_len();
  w13_2_e_turned().await;
  assert_eq!(super::unnamed_len(), owed, "no task forgets it");
  w13_2_e_refused_at_bound(disk, refused, request).await;
  w13_2_e_all_forgotten(disk, (cut, owed)).await;
  assert_eq!((super::unnamed_len(), w13_2_e_unhomed()), (0, [1, 1]));
  let again = w13_2_e_inc(disk.clone(), refused, request.to_vec(), false).await;
  assert_inc_landed(&again, 1, "pushed again once nothing is owed");
}

/// W13.2-E review R2, P2 (AGENTS.md section 2, item 8: every queue has a derived bound and a typed refusal at it). Do:
/// on a store-backed shard whose forget task waits for the store, owe the store's forgetting all the changesets the
/// shard may, a dropped landing's the last of them, and one past them, pushing stock git's `create` to another
/// repository meanwhile; then let the task go with nothing run, and push twice more. Expect: the queue at its bound and
/// never past it, the one past it counted kept; each push meanwhile refused `Unlanded(AttemptsAtBound)` before anything
/// of it is homed; the next push refused too and everything owed forgotten after it, so the one after it lands. Red
/// before: the queue grew with every landing dropped and no landing was refused.
#[test]
fn git_push_forget_queue_stops_at_its_bound_and_refuses_landings_there() {
  // One client a shard, so the bound is one ring's slots: the store is asked to forget each in turn.
  let (store, daemon) =
    crate::test_store::audit_daemon_stored_configured(|config| config.clients_per_shard = 1);
  let repositories = (
    git_repository_on(&daemon, "bound-cut"),
    git_repository_on(&daemon, "bound-refused"),
  );
  let create = chain()[0].0.request.to_vec();
  let disk = store.handle();
  crate::test_store::run_on_first(
    &daemon,
    move || async move {
      super::FORGETTING.set(true);
      let waiting = super::ForgetTask;
      w13_2_e_owed_to_its_bound(&disk, repositories, &create).await;
      drop(waiting);
      w13_2_e_drained_by_a_push(&disk, repositories, &create).await;
    },
    HISTORY_PATIENCE,
  );
  daemon.stop();
}

/// Drops the landing of `request`, pushed to `repository` and landed, while the shard has no task to spare, then turns
/// the shard with every task free again. Asserts the task to forget it refused, counted, and the changeset owed and in
/// the store still.
async fn w13_2_e_stranded(
  disk: &slates_store::owner::StoreHandle,
  repository: RepositoryId,
  request: &[u8],
) {
  let (push, landing) = w13_2_e_asked_to_land(repository, request).await;
  let sequence = landing.sequence();
  let mut landing = w13_2_e_landing(W132ECut::Answered, landing);
  assert!(w13_2_e_polled_once(landing.as_mut()).await.is_none());
  w13_2_e_landed_unpublished(disk, (repository, sequence), landing.as_mut()).await;
  // Every task the shard has, each to end at its first turn, which is after this one.
  let taken = std::iter::repeat_with(|| slates_rt::futures::spawn_detached(async {}))
    .take_while(Result::is_ok)
    .count();
  drop(landing);
  w13_2_e_turned().await;
  dropped_in_a_step(push);
  let refused = w13_2_e_counts([super::PUSH_FORGET_TASK_REFUSED]);
  assert_eq!((refused, super::unnamed_len()), ([1], 1), "{taken} taken");
  let held = w13_2_e_changesets(disk, repository).await;
  assert!(held.contains(&sequence), "in the store still: {held:?}");
}

/// W13.2-E review R2, P2: what a dropped landing owes is never left owed for want of a task. Do: on a store-backed shard
/// push stock git's `create` up to its landing, its homes silent, and drop the landing once the store has landed it and
/// every task the shard has is taken; free them and turn the shard; then push to another repository, nothing in its way.
/// Expect: the task to forget it refused and counted, the changeset owed and in the store however long the shard turns;
/// the next push lands, and the changeset is forgotten, counted so, and gone from the store. Red before: it stayed until
/// another landing was dropped.
#[test]
fn git_push_forget_task_refused_to_a_drop_is_started_by_the_next_landing() {
  let (store, daemon) = crate::test_store::audit_daemon_of_stored(1);
  let stranded = git_repository_on(&daemon, "stranded-cut");
  let next = git_repository_on(&daemon, "stranded-next");
  let create = chain()[0].0.request.to_vec();
  let disk = store.handle();
  let (answered, counted, held, left) = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      let held = w13_2_e_changesets(&disk, stranded).await;
      w13_2_e_stranded(&disk, stranded, &create).await;
      let before = w13_2_e_unhomed();
      let received = pushed_awaited(next, &create).await;
      w13_2_e_unhomed_counted(&disk, stranded, before).await;
      let left = w13_2_e_changesets(&disk, stranded).await;
      (reasons(&received), w13_2_e_unhomed(), held, left)
    },
    HISTORY_PATIENCE,
  );
  daemon.stop();
  assert_eq!(answered, [b"ok"]);
  assert_eq!((counted, left), ([1, 0], held), "forgotten after all");
}

/// W13.2-E review R2, P2: a store whose owner is gone refuses at once, so forgetting what is owed it must give the shard
/// its turn back itself. Do: on a shard owe a stopped store's forgetting three changesets, and poll the task forgetting
/// them by hand. Expect: one changeset a poll, each counted kept, and the task ended once none is owed. Red before: its
/// first poll took all three.
#[test]
fn git_push_forget_task_gives_a_turn_back_after_each_changeset_of_a_gone_store() {
  let (_store, daemon) = crate::test_store::audit_daemon_of_stored(1);
  let repository = git_repository_on(&daemon, "gone-store");
  let mut stopped = crate::test_store::TestStore::start("gone");
  let gone = stopped.handle();
  stopped.stop_owner();
  let (left, counted) = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      super::FORGETTING.set(true);
      let mut forgetting = Box::pin(super::forget_owed(super::ForgetTask));
      assert!(on_state(super::landing_admitted));
      for sequence in 1..=3 {
        w13_2_e_owed(&gone, (repository, sequence));
      }
      let mut left = Vec::new();
      while w13_2_e_polled_once(forgetting.as_mut()).await.is_none() {
        left.push(super::unnamed_len());
      }
      (left, w13_2_e_unhomed())
    },
    HISTORY_PATIENCE,
  );
  daemon.stop();
  assert_eq!(left, [2, 1, 0], "what each poll left owed");
  assert_eq!(counted, [0, 3], "each kept, none forgotten");
}

/// W13.2-E review R2, P2: a shard's end leaves nothing of its pushes on its thread. Do: on a store-backed shard owe the
/// store's forgetting a changeset while its task is marked running, and note what a helper did for a seal; drain, as
/// `state::take` does; then drop a landing mid-way. Expect: nothing owed, and nothing left for the next seal to count
/// where, undrained, it counts the helper's; and the landing dropped after is forgotten as ever, the mark of the task
/// before gone with its shard.
#[test]
fn git_push_drain_on_shard_take_leaves_nothing_owed_or_uncounted() {
  let (store, daemon) = crate::test_store::audit_daemon_of_stored(1);
  let repository = git_repository_on(&daemon, "shard-ended");
  let create = chain()[0].0.request.to_vec();
  let disk = store.handle();
  let (undrained, owed, drained, cut) = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      let noted_and = |then: fn()| {
        let sorted = slates_vcs::index::HelperAnswer::Sorted(vec![0; 3]);
        super::parallel_write::note_sealed_beside(&sorted);
        then();
        let [before] = w13_2_e_counts([super::PARALLEL_SORTED_ENTRIES]);
        on_state(super::parallel_write::count_sealed_beside);
        w13_2_e_counts([super::PARALLEL_SORTED_ENTRIES])[0] - before
      };
      let undrained = noted_and(|| {});
      assert!(on_state(super::landing_admitted));
      super::FORGETTING.set(true);
      w13_2_e_owed(&disk, (repository, u64::MAX));
      let owed = super::unnamed_len();
      let drained = (noted_and(super::drain_on_shard_take), super::unnamed_len());
      let cut = w13_2_e_cut_landing(&disk, repository, &create, W132ECut::Asked).await;
      (undrained, owed, drained, cut)
    },
    HISTORY_PATIENCE,
  );
  daemon.stop();
  assert_eq!((undrained, owed), (3, 1), "what the drain had to let go");
  assert_eq!(drained, (0, 0));
  assert_eq!(cut, ([1, 0], Vec::new()), "forgotten as ever");
}

/// W13.2-E Tier-2 merge wiring + R3 P4 hardening: `state::take()` must drain `git_push` TLS state
/// unconditionally and zero `unnamed.bound` so an in-flight `UnpublishedLanding` dropped after
/// `state::take()` drops its `StoreHandle` immediately instead of re-populating `UNNAMED.owed`,
/// while a subsequent shard's `landing_admitted(state)` restores `unnamed.bound` cleanly.
#[test]
fn git_push_drain_on_shard_take_via_state_take_zeroes_bound_for_post_take_drop() {
  let (store, daemon) = crate::test_store::audit_daemon_of_stored(1);
  let ended = git_repository_on(&daemon, "take-ended");
  let reused = git_repository_on(&daemon, "take-reused");
  let create = chain()[0].0.request.to_vec();
  let disk = store.handle();
  let (expected_bound, pre_take, after_take, after_drop, leaked_sorted, restored_bound, cut) =
    crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let expected_bound = on_state(|state| super::forget_bound(state));
        let (push, landing) = w13_2_e_asked_to_land(ended, &create).await;
        dropped_in_a_step(push);
        let sorted = slates_vcs::index::HelperAnswer::Sorted(vec![0; 3]);
        super::parallel_write::note_sealed_beside(&sorted);
        super::FORGETTING.set(true);
        w13_2_e_owed(&disk, (ended, u64::MAX));
        let in_flight = super::UnpublishedLanding::of(&landing);
        let pre_take = (
          super::unnamed_len(),
          super::with_unnamed(|unnamed| (unnamed.landing, unnamed.bound)),
        );
        let taken = crate::state::take().expect("shard state installed");
        let after_take = (
          super::unnamed_len(),
          super::with_unnamed(|unnamed| unnamed.bound),
          super::FORGETTING.get(),
        );
        drop(in_flight);
        let after_drop = (
          super::unnamed_len(),
          super::with_unnamed(|unnamed| (unnamed.landing, unnamed.bound)),
          super::FORGETTING.get(),
        );
        crate::state::install(taken);
        let [before_sorted] = w13_2_e_counts([super::PARALLEL_SORTED_ENTRIES]);
        on_state(super::parallel_write::count_sealed_beside);
        let leaked_sorted = w13_2_e_counts([super::PARALLEL_SORTED_ENTRIES])[0] - before_sorted;
        let cut = w13_2_e_cut_landing(&disk, reused, &create, W132ECut::Asked).await;
        let restored_bound = super::with_unnamed(|unnamed| unnamed.bound);
        (
          expected_bound,
          pre_take,
          after_take,
          after_drop,
          leaked_sorted,
          restored_bound,
          cut,
        )
      },
      HISTORY_PATIENCE,
    );
  daemon.stop();
  assert!(expected_bound > 0);
  assert_eq!(
    (pre_take, after_take),
    ((1, Some((1, expected_bound))), (0, Some(0), false)),
    "state::take drains UNNAMED, zeroes unnamed.bound, and clears FORGETTING"
  );
  assert_eq!(
    (after_drop, leaked_sorted),
    ((0, Some((0, 0)), false), 0),
    "post-take UnpublishedLanding drop leaves UNNAMED.owed empty and SEALED_BESIDE drained"
  );
  assert_eq!(
    (restored_bound, cut),
    (Some(expected_bound), ([1, 0], Vec::new())),
    "subsequent shard landing_admitted restores unnamed.bound and forgets dropped landings cleanly"
  );
}

/// Opens a sliced landing of sequence 1 for `repository` on `disk`, all written but uncommitted.
async fn w13_2_e_open_sliced_landing(
  disk: &slates_store::owner::StoreHandle,
  repository: RepositoryId,
) -> slates_store::owner::SlicedLanding {
  use slates_store::log::{Header, SectionKind, Tool};
  let header = Header {
    tool: Tool::Git,
    repository: u128::from_be_bytes(repository.bytes),
    sequence: 1,
    judged_over: 0,
    grant: disk.grant(),
    work: 0,
    time_ns: slates_rt::futures::now_ns(),
    sections: 1,
  };
  let mut sliced = disk.begin(header).await.expect("sliced landing opens");
  sliced
    .section(SectionKind::Record, 4)
    .await
    .expect("sliced section");
  let _ = sliced.part(b"open".to_vec()).await.expect("sliced part");
  sliced
}

/// Waits until `forget_owed` finishes and nothing remains owed on this shard.
async fn w13_2_e_wait_forgetting_idle(
  disk: &slates_store::owner::StoreHandle,
  repository: RepositoryId,
) {
  for _ in 0..SETTLE_TURNS {
    if !super::FORGETTING.get() && super::unnamed_len() == 0 {
      return;
    }
    slates_rt::futures::yield_now().await;
    w13_2_e_changesets(disk, repository).await;
  }
}

/// Captures the shard's forgetting queue length, task flag, and unhomed counters.
fn w13_2_e_forget_snapshot() -> (usize, bool, [u64; 2]) {
  (
    super::unnamed_len(),
    super::FORGETTING.get(),
    w13_2_e_unhomed(),
  )
}

/// Returns the changeset sequences on `disk` for `repository` that were absent from `before`.
async fn w13_2_e_added_changesets(
  disk: &slates_store::owner::StoreHandle,
  repository: RepositoryId,
  before: &[u64],
) -> Vec<u64> {
  let mut added = w13_2_e_changesets(disk, repository).await;
  added.retain(|seq| !before.contains(seq));
  added
}

/// Pre-existing sequences and open sliced landing created before queuing a small push behind it.
struct W132EOpenBaseline {
  open_repo: RepositoryId,
  small_repo: RepositoryId,
  open_before: Vec<u64>,
  small_before: Vec<u64>,
  sliced: slates_store::owner::SlicedLanding,
}

/// Records pre-existing sequences for both repositories and opens an uncommitted sliced landing on
/// `open_repo`.
async fn w13_2_e_open_behind_baseline(
  disk: &slates_store::owner::StoreHandle,
  open_repo: RepositoryId,
  small_repo: RepositoryId,
) -> W132EOpenBaseline {
  let open_before = w13_2_e_changesets(disk, open_repo).await;
  let small_before = w13_2_e_changesets(disk, small_repo).await;
  let sliced = w13_2_e_open_sliced_landing(disk, open_repo).await;
  W132EOpenBaseline {
    open_repo,
    small_repo,
    open_before,
    small_before,
    sliced,
  }
}

/// Polls a small `git_push` landing once behind an open sliced landing, asserts `small_repo`
/// remains unchanged on `disk`, drops the landing to enqueue `Request::Forget`, and returns its
/// `SMALL_SINGLE_MESSAGE_LANDS` delta.
async fn w13_2_e_queue_and_drop_small_landing(
  disk: &slates_store::owner::StoreHandle,
  baseline: &W132EOpenBaseline,
  create: &[u8],
) -> u64 {
  let (push, landing) = w13_2_e_asked_to_land(baseline.small_repo, create).await;
  let [small_before] = w13_2_e_counts([super::SMALL_SINGLE_MESSAGE_LANDS]);
  let mut landing = w13_2_e_landing(W132ECut::Asked, landing);
  assert!(w13_2_e_polled_once(landing.as_mut()).await.is_none());
  let [small_after] = w13_2_e_counts([super::SMALL_SINGLE_MESSAGE_LANDS]);
  assert_eq!(
    w13_2_e_changesets(disk, baseline.small_repo).await,
    baseline.small_before
  );
  drop(landing);
  dropped_in_a_step(push);
  small_after - small_before
}

/// Turns the shard while the sliced landing remains open, asserts `small_repo` stays unchanged on
/// `disk`, and returns the shard's forgetting snapshot.
async fn w13_2_e_observe_while_sliced_open(
  disk: &slates_store::owner::StoreHandle,
  baseline: &W132EOpenBaseline,
) -> (usize, bool, [u64; 2]) {
  w13_2_e_turned().await;
  assert_eq!(
    w13_2_e_changesets(disk, baseline.small_repo).await,
    baseline.small_before
  );
  w13_2_e_turned().await;
  w13_2_e_forget_snapshot()
}

/// Commits `baseline.sliced`, waits for `forget_owed` to drain, and finishes assembling
/// [`W132EForgetBehindOpen`].
async fn w13_2_e_commit_sliced_and_collect(
  disk: &slates_store::owner::StoreHandle,
  baseline: W132EOpenBaseline,
  small_lands: u64,
  while_open: (usize, bool, [u64; 2]),
) -> W132EForgetBehindOpen {
  let _ = baseline
    .sliced
    .commit()
    .await
    .expect("sliced landing commits");
  w13_2_e_wait_forgetting_idle(disk, baseline.small_repo).await;
  let after_commit = w13_2_e_forget_snapshot();
  let open_added = w13_2_e_added_changesets(disk, baseline.open_repo, &baseline.open_before).await;
  let small_added =
    w13_2_e_added_changesets(disk, baseline.small_repo, &baseline.small_before).await;
  W132EForgetBehindOpen {
    small_lands,
    while_open,
    after_commit,
    open_added,
    small_added,
  }
}

/// Observable counts and added sequences from [`w13_2_e_drop_small_behind_open_sliced`].
struct W132EForgetBehindOpen {
  small_lands: u64,
  while_open: (usize, bool, [u64; 2]),
  after_commit: (usize, bool, [u64; 2]),
  open_added: Vec<u64>,
  small_added: Vec<u64>,
}

/// Drives a dropped small `git_push` landing behind an open sliced landing on `disk` and returns
/// observable before/after counts and added store sequences.
async fn w13_2_e_drop_small_behind_open_sliced(
  disk: &slates_store::owner::StoreHandle,
  open_repo: RepositoryId,
  small_repo: RepositoryId,
  create: &[u8],
) -> W132EForgetBehindOpen {
  let baseline = w13_2_e_open_behind_baseline(disk, open_repo, small_repo).await;
  let small_lands = w13_2_e_queue_and_drop_small_landing(disk, &baseline, create).await;
  let while_open = w13_2_e_observe_while_sliced_open(disk, &baseline).await;
  w13_2_e_commit_sliced_and_collect(disk, baseline, small_lands, while_open).await
}

/// W13.2-E + A-991 end-to-end FIFO guard: a small `git_push` landing dropped mid-homing while
/// another sliced landing is open on the same `StoreHandle` must exercise `A-991`'s
/// `Request::Forget` FIFO guard without bypassing the waiting `Request::Land` or wedging
/// `forget_owed`.
#[test]
fn git_push_forget_waits_behind_open_sliced_landing_without_bypassing_land() {
  let (store, daemon) = crate::test_store::audit_daemon_of_stored(1);
  let open_repo = git_repository_on(&daemon, "forget-open-sliced");
  let small_repo = git_repository_on(&daemon, "forget-small-held");
  let follow_up_repo = git_repository_on(&daemon, "forget-follow-up");
  let create = chain()[0].0.request.to_vec();
  let disk = store.handle();
  let (observed, follow_up, idle_after) = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      let observed =
        w13_2_e_drop_small_behind_open_sliced(&disk, open_repo, small_repo, &create).await;
      let follow_up = w13_2_e_cut_landing(&disk, follow_up_repo, &create, W132ECut::Answered).await;
      w13_2_e_wait_forgetting_idle(&disk, follow_up_repo).await;
      let idle_after = (super::unnamed_len(), super::FORGETTING.get());
      (observed, follow_up, idle_after)
    },
    HISTORY_PATIENCE,
  );
  daemon.stop();
  assert_eq!(
    (
      observed.small_lands,
      observed.while_open,
      observed.after_commit
    ),
    (1, (0, true, [0, 0]), (0, false, [0, 0])),
    "small Request::Land held behind open sliced landing; Request::Forget waits and drains cleanly"
  );
  assert_eq!(
    (observed.open_added, observed.small_added),
    (vec![1], Vec::new()),
    "sliced landing commits while waiting Request::Land is cancelled unwritten behind Forget"
  );
  assert_eq!(
    (follow_up, idle_after),
    (([1, 0], Vec::new()), (0, false)),
    "forget_owed remains unwedged and returns to idle for subsequent dropped landings"
  );
}

/// W13.2-E review R1, P3 (R1 of the budget: nothing a push holds is uncounted). Do: hash a push's names of several
/// windows on the bulk helpers ([`super::parallel_write::hash_windows`]), looking at the shard's room once the first
/// wave of copies is out; then again with the shard's budget all but a window taken. Expect: the copies out of the
/// shard's room while they hash, and all of it back after; and the second hashed too, in this task, its room never
/// touched; both to the identity of the bytes.
#[test]
fn hash_windows_charges_its_copies_and_hashes_in_place_without_room() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let seen = crate::test_store::run_on_first(
    &daemon,
    || async {
      let window = on_state(|state| state.store.content.chunk_bytes());
      let room = || on_state(|state| state.store.admittable());
      let names = crate::vcs_store::tests::incompressible(3 * window + 5);
      let before = room();
      let mut hashing = Box::pin(super::parallel_write::hash_windows(names.clone(), window));
      let first = w13_2_e_polled_once(hashing.as_mut()).await;
      let out = before.saturating_sub(room());
      let beside = match first {
        Some(hashed) => hashed,
        None => hashing.await,
      };
      let after = room();
      let one = u64::try_from(window).unwrap() - 1;
      let taken = on_state(|state| state.store.reserve(state.store.admittable() - one));
      let mut hashing = Box::pin(super::parallel_write::hash_windows(names.clone(), window));
      let first = w13_2_e_polled_once(hashing.as_mut()).await;
      let left = room();
      let here = match first {
        Some(hashed) => hashed,
        None => hashing.await,
      };
      on_state(|state| state.store.budget.release(taken.expect("the room taken")));
      let identity = slates_vcs::ContentId::of(&names);
      let is_named = |hashed: Option<slates_vcs::content::HashedWindows>| {
        hashed.is_some_and(|hashed| hashed.identity() == identity)
      };
      (
        crate::bulk_pool::batch_worker_slots(),
        (
          out,
          before.saturating_sub(after),
          before.saturating_sub(room()),
        ),
        left == one,
        is_named(beside) && is_named(here),
        u64::try_from(window).unwrap(),
      )
    },
    HISTORY_PATIENCE,
  );
  daemon.stop();
  let (workers, (out, owed, owed_at_last), untouched, named, window) = seen;
  assert!(named, "both the bytes' own identity");
  assert!(untouched, "no copy charged where none fits");
  assert!(
    owed < window && owed_at_last < window,
    "every copy's room given back: {owed} and {owed_at_last} bytes short"
  );
  if workers > 0 {
    assert!(
      out >= window,
      "{out} bytes of copies charged while they hash"
    );
  }
}

/// W13.2-E review R1, P1: a landing the store refuses is answered at once, whatever its homes do. Do: push stock git's
/// `create` up to its landing with the shard's publications refused, and land it naming a pack its shard does not hold.
/// Expect: the refusal answered at the landing's first turn, typed. Red before: it waited out its homes' whole budget
/// for a publication that could no longer matter.
#[test]
fn a_landing_the_store_refuses_is_answered_without_its_homes() {
  let (_store, daemon) = crate::test_store::audit_daemon_of_stored(1);
  let repository = git_repository_on(&daemon, "refused-at-once");
  let create = chain()[0].0.request.to_vec();
  let ended = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      crate::verbs::PUBLICATIONS_LEFT.with(|left| left.set(Some(0)));
      let (push, mut landing) = w13_2_e_asked_to_land(repository, &create).await;
      landing.pack.0 = slates_vcs::ContentId::of(b"no pack of this shard's");
      let (origin, shards) = on_state(|state| (state.shard, state.shards.clone()));
      let mut landing = Box::pin(super::carry(origin, &shards, super::Carry::Land(landing)));
      let ended = w13_2_e_polled_once(landing.as_mut()).await;
      crate::verbs::PUBLICATIONS_LEFT.with(|left| left.set(None));
      drop(landing);
      dropped_in_a_step(push);
      ended.map(|carried| format!("{carried:?}"))
    },
    HISTORY_PATIENCE,
  );
  daemon.stop();
  assert_eq!(ended.as_deref(), Some("Landed(Err(Store(NotStaged)))"));
}

/// A push to `repository`, read whole, of a commit of one file with [`W13_2_E_WAITING_OBJECTS`] small blobs in its pack.
fn w13_2_e_many_objects_read(repository: RepositoryId) -> ReceivePack {
  use slates_git::object_name::{Kind, name_of};
  let named = |kind, bytes: &[u8]| name_of(ObjectFormat::Sha1, kind, bytes).unwrap();
  let mut objects: Vec<(Kind, Vec<u8>)> = (0..W13_2_E_WAITING_OBJECTS)
    .map(|at| (Kind::Blob, format!("waits {at}\n").into_bytes()))
    .collect();
  let mut tree = b"100644 f.txt\0".to_vec();
  tree.extend_from_slice(named(Kind::Blob, &objects[0].1).as_bytes());
  let (commit, commit_bytes) = w13_2_e_commit(named(Kind::Tree, &tree), &[], "waits");
  objects.push((Kind::Tree, tree));
  objects.push((Kind::Commit, commit_bytes));
  let create = request(
    &[("", &commit.to_string(), b"refs/heads/main")],
    CAPABILITIES,
    &pack_of_objects(&objects),
  );
  let (_, mut push) = on_state(|state| started(state, repository));
  on_state(|state| push.input(state, &create)).expect("taken");
  on_state(|state| push.end(state)).expect("ended");
  push
}

/// Steps `push`'s answer until its seal has only the bulk helpers to wait for.
fn w13_2_e_stepped_until_it_waits(push: &mut ReceivePack, answer: &mut Vec<u8>) {
  let waits = |push: &ReceivePack| matches!(&push.answer, super::AnswerState::Sealing(sealing) if sealing.sealing.is_waiting());
  while !waits(push) {
    let step = on_state(|state| push.answer_step(state, answer)).expect("a step");
    assert!(
      matches!(step, Answering::Turned),
      "sealed without its helpers"
    );
  }
}

/// `push`'s answer stepped to its end as an edge steps it.
async fn w13_2_e_answered(push: &mut ReceivePack, answer: &mut Vec<u8>) -> Received {
  loop {
    match on_state(|state| push.answer_step(state, answer)).expect("a step") {
      Answering::Answered(received) => return *received,
      Answering::Turned => {
        push.bring_back_waited().await;
        carry_awaited(push).await.expect("carried");
        slates_rt::futures::yield_now().await;
      }
      #[cfg(unix)]
      step @ Answering::Hook(_) => panic!("no hook runs here: {step:?}"),
    }
  }
}

/// W13.2-E review R1, P3 (R9): a push whose seal waits for the bulk helpers leaves its shard to others. Do: push more
/// objects than the sort has buckets with every helper held in a job of the test's, stepping its answer as an edge does
/// until its seal has only the helpers to wait for; step it once more; then let the helpers go. Expect: that step runs
/// one turn and hands the shard back; the edge's wait between steps lasts while the helpers are held and ends once they
/// are not; and the push lands. Red before: the step asked the seal turn after turn until the step's ceiling, 32,308
/// turns on 2026-12-10.
#[test]
fn a_push_waiting_for_its_helpers_hands_its_shard_back_at_once() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let repository = git_repository_on(&daemon, "waits-for-helpers");
  let waited = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      let workers = crate::bulk_pool::batch_worker_slots();
      if workers == 0 {
        return None;
      }
      let mut push = w13_2_e_many_objects_read(repository);
      let held = w13_2_e_hold_helpers(workers).await;
      let mut answer = Vec::new();
      w13_2_e_stepped_until_it_waits(&mut push, &mut answer);
      let turns = || super::phase_longest(repository).steps.iter().sum::<u64>();
      let before = turns();
      let step = on_state(|state| push.answer_step_paced(state, &mut answer, None));
      let taken = (matches!(step, Ok(Answering::Turned)), turns() - before);
      let woken = w13_2_e_polled_once(Box::pin(push.bring_back_waited()).as_mut()).await;
      drop(held);
      push.bring_back_waited().await;
      let received = w13_2_e_answered(&mut push, &mut answer).await;
      dropped_in_a_step(push);
      Some((taken, woken.is_some(), reasons(&received)))
    },
    HISTORY_PATIENCE,
  );
  daemon.stop();
  let Some((taken, woken, answered)) = waited else {
    eprintln!("SKIPPED: this host leaves no CPU for a bulk helper, so no seal waits for one");
    return;
  };
  assert_eq!(taken, (true, 1), "one turn, then the shard is handed back");
  assert!(!woken, "the edge waits while the helpers are held");
  assert_eq!(answered, [b"ok"]);
}

/// Shape: the objects of [`a_push_waiting_for_its_helpers_hands_its_shard_back_at_once`]'s pack beside its commit and
/// tree: more than the sort has buckets, fewer than fill a table.
const W13_2_E_WAITING_OBJECTS: usize = 600;

/// Holds each of the shard's `workers` bulk helpers in a job that ends once what this answers is dropped.
async fn w13_2_e_hold_helpers(workers: usize) -> Vec<std::sync::mpsc::Sender<()>> {
  let mut held = Vec::new();
  for _ in 0..workers {
    let (release, released) = std::sync::mpsc::channel::<()>();
    let (begun, beginning) = std::sync::mpsc::channel::<()>();
    let job = crate::bulk_pool::spawn_job(move || {
      let _ = begun.send(());
      let _ = released.recv();
    });
    assert!(job.is_offloaded(), "a helper took it");
    // The jobs go to the helpers in turn, so each begins at once on a helper of its own.
    while beginning.try_recv().is_err() {
      slates_rt::futures::yield_now().await;
    }
    held.push(release);
  }
  held
}

/// Shape: the commits of each push of [`W132E2aHistory`]: more than the sort has buckets, so a helper numbers them.
const W13_2_E2A_COMMITS: usize = 300;

/// Shape: the small blobs beside them in each pack: enough that its object rows fill tables of a 256 KiB window.
const W13_2_E2A_BLOBS: usize = 4_000;

/// Format: the committer's date [`w13_2_e_commit`] writes.
const W13_2_E2A_DATE: u64 = 1_700_000_000;

/// Objects as a pack brings them: each one's type and bytes.
type W132E2aObjects = Vec<(slates_git::object_name::Kind, Vec<u8>)>;

/// Shape: the commit of each of [`W132E2aHistory`]'s lines that merges three others besides the one before it.
const W13_2_E2A_OCTOPUS: usize = 50;

/// Shape: how far before it those three are.
const W13_2_E2A_OCTOPUS_BACK: [usize; 3] = [20, 30, 40];

/// The blob an entry of [`W132E2aHistory`]'s packs is a delta against, and how the entry names it.
struct W132E2aBase {
  /// Its bytes.
  bytes: Vec<u8>,
  /// Whether the entry names it by its place in the same pack (an OFS_DELTA), or by its id (a REF_DELTA).
  by_place: bool,
}

/// A history pushed in two, and the rows its store must hold of it, worked out here from the objects as they are
/// written: an oracle that asks nothing of the store's own code.
struct W132E2aHistory {
  /// The format its objects are named in.
  format: ObjectFormat,
  /// What each blob a pack brings as a delta is one against.
  deltas: BTreeMap<ObjectId, W132E2aBase>,
  /// Each commit's tree, parents and generation number, one more than its parents' greatest, made as the commit is.
  commits: BTreeMap<ObjectId, (ObjectId, Vec<ObjectId>, u64)>,
  /// What each annotated tag names.
  tags: BTreeMap<ObjectId, ObjectId>,
  /// Each object's row.
  rows: BTreeMap<ObjectId, slates_git::store::rows::ObjectRow>,
  /// Each ref and its value.
  refs: BTreeMap<Vec<u8>, ObjectId>,
  /// What each ref's tree holds: the bytes of its one file, none for a ref that peels to a blob.
  files: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
}

/// The CRC-32 git's pack index keeps of an entry (IEEE 802.3, reflected), a bit at a time.
fn w13_2_e2a_crc(bytes: &[u8]) -> u32 {
  !bytes.iter().fold(u32::MAX, |crc, byte| {
    (0..u8::BITS).fold(crc ^ u32::from(*byte), |crc, _| {
      (crc >> 1) ^ (0xedb8_8320 * (crc & 1))
    })
  })
}

/// `bytes` named as a `kind` of object of a SHA-1 repository.
fn w13_2_e2a_named(kind: slates_git::object_name::Kind, bytes: &[u8]) -> ObjectId {
  slates_git::object_name::name_of(ObjectFormat::Sha1, kind, bytes).unwrap()
}

/// A blob of many lines ended by `end`: long enough that a delta between two is shorter than either.
fn w13_2_e2a_lines(end: &str) -> Vec<u8> {
  let lines: String = (0..64).map(|at| format!("line {at} of a blob\n")).collect();
  format!("{lines}{end}\n").into_bytes()
}

/// The request of `commands` with `pack`, as stock git writes one to a repository of `format`.
fn w13_2_e2a_request(
  format: ObjectFormat,
  commands: &[(String, String, Vec<u8>)],
  pack: &[u8],
) -> Vec<u8> {
  let none = "0".repeat(format.raw_len() * 2);
  let capabilities: &[u8] = match format {
    ObjectFormat::Sha1 => CAPABILITIES,
    ObjectFormat::Sha256 => b" report-status-v2 side-band-64k quiet object-format=sha256",
  };
  let mut out = Vec::new();
  for (at, (old, new, name)) in commands.iter().enumerate() {
    let old = if old.is_empty() { &none } else { old };
    let mut line = format!("{old} {new} ").into_bytes();
    line.extend_from_slice(name);
    if at == 0 {
      line.push(0);
      line.extend_from_slice(capabilities);
    }
    pktline::write(Packet::Data(&line), &mut out).unwrap();
  }
  pktline::write(Packet::Flush, &mut out).unwrap();
  out.extend_from_slice(pack);
  out
}

impl W132E2aHistory {
  /// Nothing pushed yet, its objects to be named in `format`.
  fn of(format: ObjectFormat) -> W132E2aHistory {
    W132E2aHistory {
      format,
      deltas: BTreeMap::new(),
      commits: BTreeMap::new(),
      tags: BTreeMap::new(),
      rows: BTreeMap::new(),
      refs: BTreeMap::new(),
      files: BTreeMap::new(),
    }
  }

  /// `bytes` named as a `kind` of object.
  fn named(&self, kind: slates_git::object_name::Kind, bytes: &[u8]) -> ObjectId {
    slates_git::object_name::name_of(self.format, kind, bytes).unwrap()
  }

  /// A tree of one file `f.txt` holding `file`: its id and bytes.
  fn tree(&self, file: &[u8]) -> (ObjectId, Vec<u8>) {
    use slates_git::object_name::Kind;
    let mut tree = b"100644 f.txt\0".to_vec();
    tree.extend_from_slice(self.named(Kind::Blob, file).as_bytes());
    (self.named(Kind::Tree, &tree), tree)
  }

  /// The blob ended by `end` put in `objects`, its entry a delta against the one ended by `base`, named by its place in
  /// the pack where `by_place`.
  fn delta(&mut self, objects: &mut W132E2aObjects, (base, end): (&str, &str), by_place: bool) {
    use slates_git::object_name::Kind;
    let bytes = w13_2_e2a_lines(end);
    let base = W132E2aBase {
      bytes: w13_2_e2a_lines(base),
      by_place,
    };
    self.deltas.insert(self.named(Kind::Blob, &bytes), base);
    objects.push((Kind::Blob, bytes));
  }

  /// How the entry at `at` of a pack of the objects `ids` names brings its object, of `kind` and `bytes`, and its data.
  fn entry(
    &self,
    ids: &[ObjectId],
    (at, kind, bytes): (usize, slates_git::object_name::Kind, &[u8]),
  ) -> (Entry, Vec<u8>) {
    use slates_git::object_name::Kind;
    let Some(base) = self.deltas.get(&ids[at]) else {
      return (Entry::Whole(kind), bytes.to_vec());
    };
    let delta = slates_git::store::delta_of(&base.bytes, bytes).expect("a delta shorter than it");
    let named = self.named(Kind::Blob, &base.bytes);
    let entry = if base.by_place {
      let place = ids.iter().position(|id| *id == named);
      Entry::Ofs(at - place.expect("its base is in the pack"))
    } else {
      Entry::Ref(named)
    };
    (entry, delta)
  }

  /// A commit over `parents` of one file saying `word`: its id, its blob and tree put in `objects`, itself in `late`.
  fn commit(
    &mut self,
    (objects, late): (&mut W132E2aObjects, &mut W132E2aObjects),
    word: &str,
    parents: &[ObjectId],
  ) -> ObjectId {
    use slates_git::object_name::Kind;
    let file = format!("{word}\n").into_bytes();
    let (tree, tree_bytes) = self.tree(&file);
    let (id, bytes) = w13_2_e_commit(tree, parents, word);
    let above = parents.iter().map(|parent| self.commits[parent].2).max();
    let generation = above.unwrap_or(0) + 1;
    self
      .commits
      .insert(id, (tree, parents.to_vec(), generation));
    objects.extend([(Kind::Blob, file), (Kind::Tree, tree_bytes)]);
    late.push((Kind::Commit, bytes));
    id
  }

  /// [`W13_2_E2A_COMMITS`] commits from `from` on, every seventh a merge of one thirteen before it, one a merge of four
  /// ([`W13_2_E2A_OCTOPUS`]), and the first over `also` too: their ids, oldest first.
  fn line(
    &mut self,
    into: (&mut W132E2aObjects, &mut W132E2aObjects),
    word: &str,
    (from, also): (Option<ObjectId>, Option<ObjectId>),
  ) -> Vec<ObjectId> {
    let (objects, late) = into;
    let mut made: Vec<ObjectId> = Vec::new();
    for at in 0..W13_2_E2A_COMMITS {
      let mut parents: Vec<ObjectId> = made.last().copied().or(from).into_iter().collect();
      if at == 0 {
        parents.extend(also);
      }
      if at % 7 == 0 {
        parents.extend(at.checked_sub(13).map(|back| made[back]));
      }
      if at == W13_2_E2A_OCTOPUS {
        parents.extend(W13_2_E2A_OCTOPUS_BACK.map(|back| made[at - back]));
      }
      made.push(self.commit(
        (&mut *objects, &mut *late),
        &format!("{word} {at}"),
        &parents,
      ));
    }
    made
  }

  /// An annotated tag `name` of `target`, put in `objects`: its id.
  fn tag(
    &mut self,
    objects: &mut W132E2aObjects,
    name: &str,
    target: (ObjectId, &str),
  ) -> ObjectId {
    let (id, bytes) = tag_object(name, target);
    self.tags.insert(id, target.0);
    objects.push((slates_git::object_name::Kind::Tag, bytes));
    id
  }

  /// Notes that the push sets `name` to `value`, whose tree holds `file`: the command that does.
  fn sets(&mut self, name: &str, value: ObjectId, file: Option<&str>) -> (String, String, Vec<u8>) {
    let held = file.map(|word| format!("{word}\n").into_bytes());
    self.files.insert(name.as_bytes().to_vec(), held);
    let old = self.refs.insert(name.as_bytes().to_vec(), value);
    let old = old.map(|old| old.to_string()).unwrap_or_default();
    (old, value.to_string(), name.as_bytes().to_vec())
  }

  /// The request that pushes `objects` with `commands`, each object's row noted: positions go to its objects by type and
  /// then id, after those given before (A-639).
  fn request(
    &mut self,
    objects: &W132E2aObjects,
    commands: &[(String, String, Vec<u8>)],
  ) -> Vec<u8> {
    use slates_git::object_name::Kind;
    let ids: Vec<ObjectId> = objects
      .iter()
      .map(|(kind, bytes)| self.named(*kind, bytes))
      .collect();
    let entries: Vec<(Entry, Vec<u8>)> = objects
      .iter()
      .enumerate()
      .map(|(at, (kind, bytes))| self.entry(&ids, (at, *kind, bytes)))
      .collect();
    let (pack, offsets) = entries_pack_in(self.format, &entries);
    let order = [Kind::Commit, Kind::Tree, Kind::Blob, Kind::Tag];
    let mut placed: Vec<(usize, ObjectId)> = objects
      .iter()
      .zip(&ids)
      .map(|((kind, _), id)| (order.iter().position(|of| of == kind).unwrap(), *id))
      .collect();
    placed.sort_unstable();
    let base = self.rows.len();
    let given: BTreeMap<ObjectId, u64> = placed
      .iter()
      .enumerate()
      .map(|(at, (_, id))| (*id, u64::try_from(base + at).unwrap()))
      .collect();
    let end = u64::try_from(pack.len() - self.format.raw_len()).unwrap();
    for (at, ((kind, bytes), id)) in objects.iter().zip(&ids).enumerate() {
      let entry = (offsets[at], offsets.get(at + 1).copied().unwrap_or(end));
      let row = self.row((*id, *kind, bytes.len()), (&pack, entry), &given);
      self.rows.insert(*id, row);
    }
    w13_2_e2a_request(self.format, commands, &pack)
  }

  /// The row of the object `id`, whose entry lies from `entry.0` to `entry.1` in `pack`, the push's objects at `given`.
  fn row(
    &self,
    (id, kind, len): (ObjectId, slates_git::object_name::Kind, usize),
    (pack, entry): (&[u8], (u64, u64)),
    given: &BTreeMap<ObjectId, u64>,
  ) -> slates_git::store::rows::ObjectRow {
    use slates_git::object_name::Kind;
    use slates_git::store::rows::{CommitRow, ObjectRow, PackedRow};
    let at = |id: &ObjectId| match given.get(id) {
      Some(position) => *position,
      None => self.rows[id].position,
    };
    let raw = &pack[usize::try_from(entry.0).unwrap()..usize::try_from(entry.1).unwrap()];
    ObjectRow {
      kind,
      len: u64::try_from(len).unwrap(),
      position: at(&id),
      pack: Some(PackedRow {
        offset: entry.0,
        len: entry.1 - entry.0,
        crc: w13_2_e2a_crc(raw),
        base: self
          .deltas
          .get(&id)
          .map(|base| at(&self.named(Kind::Blob, &base.bytes))),
      }),
      commit: self
        .commits
        .get(&id)
        .map(|(tree, parents, generation)| CommitRow {
          tree: at(tree),
          date: W13_2_E2A_DATE,
          generation: *generation,
          parents: parents.iter().map(at).collect(),
        }),
      tag_target: self.tags.get(&id).map(at),
    }
  }

  /// The first push, to an empty repository: its blobs and trees, its tags, then every commit, the newest first, so the
  /// pack ends with the commits. One blob is a delta named by its base's place and one, against that, by its base's
  /// name. A branch, an annotated tag, a tag of a tag of a tag, and a tag of a commit, a tree and a blob each; with the
  /// oldest commit and the chain's tag, for the second push to name.
  fn first(&mut self) -> (Vec<u8>, (ObjectId, ObjectId)) {
    use slates_git::object_name::Kind;
    let mut objects: W132E2aObjects = (0..W13_2_E2A_BLOBS)
      .map(|at| (Kind::Blob, format!("first beside {at}\n").into_bytes()))
      .collect();
    objects.push((Kind::Blob, w13_2_e2a_lines("whole")));
    self.delta(&mut objects, ("whole", "by place"), true);
    self.delta(&mut objects, ("by place", "by name"), false);
    let mut late = Vec::new();
    let line = self.line((&mut objects, &mut late), "first", (None, None));
    let (tree, _) = self.tree(b"first 9\n");
    let blob = self.named(Kind::Blob, b"first 9\n");
    let one = self.tag(&mut objects, "one", (line[30], "commit"));
    let inner = self.tag(&mut objects, "inner", (line[40], "commit"));
    let middle = self.tag(&mut objects, "middle", (inner, "tag"));
    let chain = self.tag(&mut objects, "chain", (middle, "tag"));
    let of_tree = self.tag(&mut objects, "of-tree", (tree, "tree"));
    let of_blob = self.tag(&mut objects, "of-blob", (blob, "blob"));
    objects.extend(late.into_iter().rev());
    let commands = [
      self.sets("refs/heads/main", *line.last().unwrap(), Some("first 299")),
      self.sets("refs/tags/one", one, Some("first 30")),
      self.sets("refs/tags/chain", chain, Some("first 40")),
      self.sets("refs/tags/light", line[50], Some("first 50")),
      self.sets("refs/tags/of-tree", of_tree, Some("first 9")),
      self.sets("refs/tags/of-blob", of_blob, None),
    ];
    (self.request(&objects, &commands), (line[5], chain))
  }

  /// The second push, over the first: its line begins with a merge of the branch's head and `old`, so two parents of
  /// different generations are the repository's; a blob a delta against one the first push brought as a delta; a tag of
  /// a new commit, one of `old`, and one of `chain`, the first push's tag of a tag of a tag.
  fn second(&mut self, (old, chain): (ObjectId, ObjectId)) -> Vec<u8> {
    use slates_git::object_name::Kind;
    let mut objects: W132E2aObjects = (0..W13_2_E2A_BLOBS)
      .map(|at| (Kind::Blob, format!("second beside {at}\n").into_bytes()))
      .collect();
    self.delta(&mut objects, ("by name", "over the first push"), false);
    let mut late = Vec::new();
    let head = self.refs[b"refs/heads/main".as_slice()];
    let line = self.line((&mut objects, &mut late), "second", (Some(head), Some(old)));
    let two = self.tag(&mut objects, "two", (line[30], "commit"));
    let back = self.tag(&mut objects, "back", (old, "commit"));
    let above = self.tag(&mut objects, "above", (chain, "tag"));
    objects.extend(late.into_iter().rev());
    let commands = [
      self.sets("refs/heads/main", *line.last().unwrap(), Some("second 299")),
      self.sets("refs/tags/two", two, Some("second 30")),
      self.sets("refs/tags/back", back, Some("first 5")),
      self.sets("refs/tags/above", above, Some("first 40")),
    ];
    self.request(&objects, &commands)
  }
}

/// Runs `pushing` on this shard with `workers` bulk helpers of the test's own, or none, each ended after it.
async fn w13_2_e2a_beside<T>(workers: usize, pushing: impl Future<Output = T>) -> T {
  let own = crate::bulk_pool::TestInlineGuard::disable();
  let mut pool = (workers > 0).then(|| {
    crate::bulk_pool::BulkPool::start_with(
      slates_machine::derived!(workers, "the width under test", ["test"]),
      slates_machine::derived!(8usize, "more than one push waits for", ["test"]),
    )
  });
  crate::bulk_pool::install(pool.as_ref().and_then(crate::bulk_pool::BulkPool::end));
  let answer = pushing.await;
  crate::bulk_pool::install(None);
  if let Some(pool) = &mut pool {
    pool.stop();
  }
  drop(own);
  answer
}

/// `request` pushed to `repository` from this shard as an edge drives it, with `workers` bulk helpers of the test's own,
/// or none: what it was answered, and what it counted of commits numbered and rows encoded by helpers and of tags peeled
/// as they settled.
async fn w13_2_e2a_pushed_beside(
  repository: RepositoryId,
  request: &[u8],
  workers: usize,
) -> (Vec<Vec<u8>>, [u64; 3]) {
  let counted = || {
    w13_2_e_counts([
      crate::vcs_store::HELPER_GENERATIONS_COMMITS,
      super::HELPER_ENCODED_OBJECT_ROWS,
      super::PEELED_TAG_CACHE_HITS,
    ])
  };
  let before = counted();
  let received = w13_2_e2a_beside(workers, homed_drive(repository, request))
    .await
    .expect("pushed");
  let after = counted();
  (
    reasons(&received),
    core::array::from_fn(|at| after[at] - before[at]),
  )
}

/// Each row `repository` holds of the objects `ids` names.
fn w13_2_e2a_rows(
  repository: RepositoryId,
  ids: &[ObjectId],
) -> BTreeMap<ObjectId, slates_git::store::rows::ObjectRow> {
  on_state(|state| {
    let (content, store) = state.vcs_stores.git_ref(repository).expect("its store");
    ids
      .iter()
      .filter_map(|id| Some((*id, store.repository.object(content, id)?)))
      .collect()
  })
}

/// The file the green of each ref of `repository` in `names` holds.
fn w13_2_e2a_files(
  repository: RepositoryId,
  names: &[Vec<u8>],
) -> BTreeMap<Vec<u8>, Option<Vec<u8>>> {
  let file = |state: &mut ShardState, name: &[u8]| {
    let name = core::str::from_utf8(name).unwrap();
    let mut held = files(
      state,
      repository,
      name.strip_prefix("refs/heads/").unwrap_or(name),
    );
    assert!(held.len() < 2, "one file at most: {held:?}");
    held.pop().map(|(_, bytes)| bytes)
  };
  on_state(|state| {
    names
      .iter()
      .map(|name| (name.clone(), file(state, name)))
      .collect()
  })
}

/// What one repository shows of [`W132E2aHistory`], pushed with helpers of one width.
struct W132E2aShown {
  answers: [(Vec<Vec<u8>>, [u64; 3]); 2],
  rows: BTreeMap<ObjectId, slates_git::store::rows::ObjectRow>,
  refs: Vec<(ObjectId, Vec<u8>)>,
  files: BTreeMap<Vec<u8>, Option<Vec<u8>>>,
  /// The tables the shard's content store keeps once it is pushed.
  tables: u64,
}

/// Both `pushes` to `repository`, with `workers` helpers: what it then shows of the objects `ids` and the refs `names`.
async fn w13_2_e2a_shown(
  repository: RepositoryId,
  pushes: &[Vec<u8>; 2],
  (ids, names): (&[ObjectId], &[Vec<u8>]),
  workers: usize,
) -> W132E2aShown {
  let first = w13_2_e2a_pushed_beside(repository, &pushes[0], workers).await;
  let second = w13_2_e2a_pushed_beside(repository, &pushes[1], workers).await;
  W132E2aShown {
    answers: [first, second],
    rows: w13_2_e2a_rows(repository, ids),
    refs: on_state(|state| super::advertised_refs(state, repository)),
    files: w13_2_e2a_files(repository, names),
    tables: on_state(|state| {
      let (content, _) = state.vcs_stores.git_ref(repository).expect("its store");
      content.census().tables
    }),
  }
}

/// Asserts that each of the pushes with `workers` helpers was answered `ok`, its tags peeled as they settled, and that
/// the helpers, where there are any, numbered its every commit and encoded rows of its objects.
fn assert_w13_2_e2a_counted(shown: &W132E2aShown, workers: usize) {
  let commits = u64::try_from(W13_2_E2A_COMMITS).unwrap();
  // The tags each push peels through its own objects: a chain counts each of its own.
  for ((answers, [numbered, encoded, peeled]), tags) in shown.answers.iter().zip([6, 3]) {
    assert!(
      answers.iter().all(|answer| answer == b"ok"),
      "{workers} helpers: {answers:?}"
    );
    assert_eq!(
      (*numbered, *encoded > 0),
      (if workers > 0 { commits } else { 0 }, workers > 0),
      "{workers} helpers: commits numbered, rows encoded"
    );
    assert!(*peeled >= tags, "{workers} helpers: {peeled} tags");
  }
}

/// Asserts that what the pushes with `workers` helpers left is what `history` says they must.
fn assert_w13_2_e2a_held(shown: &W132E2aShown, history: &W132E2aHistory, workers: usize) {
  for (id, row) in &history.rows {
    assert_eq!(
      shown.rows.get(id),
      Some(row),
      "{workers} helpers: the row of {id}"
    );
  }
  let refs: Vec<(ObjectId, Vec<u8>)> = history
    .refs
    .iter()
    .map(|(name, value)| (*value, name.clone()))
    .collect();
  assert_eq!(shown.refs, refs, "{workers} helpers");
  assert_eq!(shown.files, history.files, "{workers} helpers");
}

/// W13.2-E2a (A-1000; §4.17.1 "Objects" item 3, A-614, A-639, A-850): what the bulk helpers take of a push's answer
/// leaves the store its shard alone would, in a repository of either format. Do: push a history in two, each pack ending
/// with its commits, the newest first, with sixteen helpers, with one and with none, to a repository each: merges
/// throughout, one of four; the second push over the first, one of its commits merging two of the repository's of
/// different generations; blobs brought as deltas, against one of the same pack by its place and by its name, and against
/// one the first push left; annotated tags of commits, a tree, a blob, tags of tags, and in the second push tags of what
/// the first left. Expect: every push `ok`; every object's row, its position, its entry, CRC-32 and delta base, a
/// commit's generation number and parents and a tag's target, what the objects say; every ref where it was pushed and its
/// green holding the files of what it peels to; the three stores' tables the same bytes, so the second and third add
/// none; and the helpers counted numbering every commit and encoding rows where there are any, and neither where there
/// are none, the tags peeled as they settled in each.
#[test]
fn git_push_helper_generations_object_rows_peeled_tags_match_serial_oracle_with_late_commits() {
  w13_2_e2a_matches_its_oracle((ObjectFormat::Sha1, WireFormat::Sha1));
}

/// [`git_push_helper_generations_object_rows_peeled_tags_match_serial_oracle_with_late_commits`], of SHA-256 objects.
#[test]
fn git_push_helper_generations_object_rows_peeled_tags_match_serial_oracle_in_sha256() {
  w13_2_e2a_matches_its_oracle((ObjectFormat::Sha256, WireFormat::Sha256));
}

/// [`git_push_helper_generations_object_rows_peeled_tags_match_serial_oracle_with_late_commits`] in repositories of
/// `format`.
fn w13_2_e2a_matches_its_oracle((format, wire): (ObjectFormat, WireFormat)) {
  const WIDTHS: [usize; 3] = [16, 1, 0];
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  crate::test_store::keep_landed(&daemon);
  let repositories = ["sixteen-beside", "one-beside", "none-beside"].map(|name| {
    crate::test_store::create_on(&daemon, 0, &owner(), (name, VcsTool::Git, wire, "main")).0
  });
  let mut history = W132E2aHistory::of(format);
  let (first, held) = history.first();
  let pushes = [first, history.second(held)];
  let ids: Vec<ObjectId> = history.rows.keys().copied().collect();
  let names: Vec<Vec<u8>> = history.refs.keys().cloned().collect();
  let shown = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      let mut shown = Vec::new();
      for (repository, workers) in repositories.into_iter().zip(WIDTHS) {
        shown.push(w13_2_e2a_shown(repository, &pushes, (&ids, &names), workers).await);
      }
      shown
    },
    HISTORY_PATIENCE,
  );
  daemon.stop();
  for (shown, workers) in shown.iter().zip(WIDTHS) {
    assert_w13_2_e2a_counted(shown, workers);
    assert_w13_2_e2a_held(shown, &history, workers);
  }
  let tables: Vec<u64> = shown.iter().map(|shown| shown.tables).collect();
  assert!(tables[0] > 4, "object rows fill tables: {tables:?}");
  assert_eq!(
    tables, [tables[0]; 3],
    "the same tables, however many helpers"
  );
}

/// Shape: what both first pushes of
/// [`git_push_concurrent_first_pushes_sharing_object_replay_cleanly_without_diverged`] hold.
const W13_2_E2A_SHARED: &[u8] = b"a file both first pushes bring\n";

/// A first push creating `name` at a commit of the shared file and one of its own saying `word`: its request and the
/// ids of its objects.
fn w13_2_e2a_first_push(name: &[u8], word: &str) -> (Vec<u8>, Vec<ObjectId>) {
  use slates_git::object_name::Kind;
  let own = format!("{word}\n").into_bytes();
  let mut tree = b"100644 own.txt\0".to_vec();
  tree.extend_from_slice(w13_2_e2a_named(Kind::Blob, &own).as_bytes());
  tree.extend_from_slice(b"100644 shared.txt\0");
  tree.extend_from_slice(w13_2_e2a_named(Kind::Blob, W13_2_E2A_SHARED).as_bytes());
  let (commit, bytes) = w13_2_e_commit(w13_2_e2a_named(Kind::Tree, &tree), &[], word);
  let objects = [
    (Kind::Commit, bytes),
    (Kind::Tree, tree),
    (Kind::Blob, own),
    (Kind::Blob, W13_2_E2A_SHARED.to_vec()),
  ];
  let ids = objects
    .iter()
    .map(|(kind, bytes)| w13_2_e2a_named(*kind, bytes))
    .collect();
  let create = [("", commit.to_string())];
  let create: Vec<(&str, &str, &[u8])> = create
    .iter()
    .map(|(old, new)| (*old, new.as_str(), name))
    .collect();
  (
    request(&create, CAPABILITIES, &pack_of_objects(&objects)),
    ids,
  )
}

/// Lands `landing`, which `push` asked its edge for, and steps `push` to its answer.
async fn w13_2_e2a_landed((mut push, landing): (ReceivePack, Box<super::Landing>)) -> Vec<Vec<u8>> {
  let (origin, shards) = on_state(|state| (state.shard, state.shards.clone()));
  let carried = super::carry(origin, &shards, super::Carry::Land(landing)).await;
  on_state(|state| push.homed(state, carried));
  let received = w13_2_e_answered(&mut push, &mut Vec::new()).await;
  dropped_in_a_step(push);
  reasons(&received)
}

/// What a repository holds of two first pushes: its refs, and the row of each of their objects it holds.
type W132E2aHeld = (
  Vec<(ObjectId, Vec<u8>)>,
  BTreeMap<ObjectId, slates_git::store::rows::ObjectRow>,
);

/// Two first pushes to one repository, as they ended.
struct W132E2aOverlapped {
  /// What the first was answered, then the second, then the second sent again where it was refused.
  answers: Vec<Vec<Vec<u8>>>,
  /// The writings of names that asked nothing of the index until the first was answered, then until the second was.
  skips: [u64; 2],
  /// What the repository held, then what its store held made again from its log.
  held: [W132E2aHeld; 2],
}

/// Pushes `one` and `two` to the empty `repository`, the second read whole, and where `named` its names homed and
/// landed too, before the first lands; then sends the second again where it was refused, and makes the store again from
/// its log.
async fn w13_2_e2a_overlapped(
  repository: RepositoryId,
  (one, two): (&[u8], &[u8]),
  named: bool,
  ids: &[ObjectId],
) -> W132E2aOverlapped {
  let skips = || w13_2_e_counts([crate::vcs_store::EMPTY_REPO_NAMES_SKIPS])[0];
  let held = || {
    (
      on_state(|state| super::advertised_refs(state, repository)),
      w13_2_e2a_rows(repository, ids),
    )
  };
  let began = skips();
  let first = w13_2_e_asked_to_land(repository, one).await;
  let (_, mut second) = on_state(|state| started(state, repository));
  on_state(|state| second.input(state, two)).expect("taken");
  on_state(|state| second.end(state)).expect("ended");
  let landing = if named {
    Some(w13_2_e_asks_to_land(&mut second).await)
  } else {
    None
  };
  let first = w13_2_e2a_landed(first).await;
  let between = skips();
  let second = match landing {
    Some(landing) => w13_2_e2a_landed((second, landing)).await,
    None => {
      let received = w13_2_e_answered(&mut second, &mut Vec::new()).await;
      dropped_in_a_step(second);
      reasons(&received)
    }
  };
  let ended = skips();
  let mut answers = vec![first, second];
  if answers[1] != [b"ok"] {
    answers.push(reasons(&pushed_awaited(repository, two).await));
  }
  let before = held();
  on_state(|state| {
    crate::vcs_store::rebuild(state, repository);
    while crate::vcs_store::rebuild_turn_once_within(state, repository, 0) {}
    crate::vcs_store::paths::whole_build::settle(state);
  });
  W132E2aOverlapped {
    answers,
    skips: [between - began, ended - between],
    held: [before, held()],
  }
}

/// Asserts that `ended` holds both refs and each of `objects` objects once, and the same made again from its log.
fn assert_w13_2_e2a_replayed(ended: &W132E2aOverlapped, objects: usize) {
  let [before, after] = &ended.held;
  assert_eq!((before.0.len(), before.1.len()), (2, objects));
  assert_eq!(after, before, "the store made again is the live one");
}

/// W13.2-E2a (A-1000; the replay's own comparison, §4.16): a push's names are asked of the repository as it stands at
/// each writing, never as it stood when the push began. Do: push two creates to an empty repository, each bringing a
/// shared file, the second read whole before the first lands; to another, the second's names homed and landed before
/// then too; send a refused push again; make each store again from its log. Expect: the first `ok`, both its writings
/// of its names asking nothing of the index; the second, its names first written after, `ok` too, the shared file left
/// out of them; the second whose names were written before refused at its append, since they are no longer what it
/// brings, and `ok` sent again, its first writing the only one that asked nothing; and every ref and every object's row
/// after the replay as before it. Red with a push's first answer kept: the second's record names the shared file too,
/// its replay is refused as diverged, and its ref is lost.
#[test]
fn git_push_concurrent_first_pushes_sharing_object_replay_cleanly_without_diverged() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  crate::test_store::keep_landed(&daemon);
  let repositories = [("named-after", false), ("named-before", true)]
    .map(|(name, named)| (git_repository_on(&daemon, name), named));
  let (one, mut ids) = w13_2_e2a_first_push(b"refs/heads/main", "one");
  let (two, more) = w13_2_e2a_first_push(b"refs/heads/other", "two");
  ids.extend(more);
  // The shared file is named by both.
  let objects = ids.len() - 1;
  let [after, before] = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      let pushes = (one.as_slice(), two.as_slice());
      let [(after, late), (before, early)] = repositories;
      [
        w13_2_e2a_overlapped(after, pushes, late, &ids).await,
        w13_2_e2a_overlapped(before, pushes, early, &ids).await,
      ]
    },
    HISTORY_PATIENCE,
  );
  daemon.stop();
  let ok = vec![b"ok".to_vec()];
  assert_eq!(after.answers, [ok.clone(), ok.clone()]);
  assert_eq!(after.skips, [2, 0], "the second's names looked up");
  assert_w13_2_e2a_replayed(&after, objects);
  let moved = vec![FAILED_TO_UPDATE.to_vec()];
  assert_eq!(before.answers, [ok.clone(), moved, ok]);
  assert_eq!(
    before.skips,
    [3, 0],
    "the second's append looked its names up"
  );
  assert_w13_2_e2a_replayed(&before, objects);
}

/// Pushes a commit over `tip`, its one file saying `word`, to `main` of `repository`: the commit is then `tip`.
async fn w13_2_e2a_moved(repository: RepositoryId, tip: &mut Option<ObjectId>, word: &str) {
  let (commit, objects) = flat_commit(1, word, *tip);
  let old = tip.map(|tip| tip.to_string()).unwrap_or_default();
  let new = commit.to_string();
  let pushed = request(
    &[(&old, &new, b"refs/heads/main")],
    CAPABILITIES,
    &pack_of_objects(&objects),
  );
  assert_eq!(reasons(&pushed_awaited(repository, &pushed).await), [b"ok"]);
  *tip = Some(commit);
}

/// W13.2-E2a review R1, P2 (A-1000): a push's writing of its names with no look in its repository's index is counted as
/// it is made, so no other push of the shard is told of it. Do: on one shard, push to an empty repository; then delete a
/// ref of a second, empty too; drop a push to a third once its names and pack are homed; and make a fourth's first commit
/// as a submit does; with a push to the first, by then holding objects, after each. Expect: two writings counted for the
/// first push and for the server's commit, their homing's and their record's; one for the push dropped before its
/// record; none for the delete, which names nothing; and none for any push to the repository that holds objects. Red
/// before: the delete's, the dropped push's and the server's commit's record were counted by the next push.
#[test]
fn a_writing_of_names_is_counted_by_the_push_that_made_it_and_never_by_the_next() {
  let (_store, daemon) = crate::test_store::audit_daemon_of_stored(1);
  crate::test_store::keep_landed(&daemon);
  let [held, deleted, dropped] =
    ["names-held", "names-deleted", "names-dropped"].map(|name| git_repository_on(&daemon, name));
  let create = chain()[0].0.request.to_vec();
  let (answered, made, counted) = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      use crate::vcs_store::paths::tests::{create as file, git_made, version_awaited};
      let skips = || w13_2_e_counts([crate::vcs_store::EMPTY_REPO_NAMES_SKIPS])[0];
      let mut tip = None;
      let mut counted = vec![skips()];
      w13_2_e2a_moved(held, &mut tip, "first").await;
      counted.push(skips());
      let delete = request(&[(FIRST, "", b"refs/heads/gone")], CAPABILITIES, &[]);
      let answered = reasons(&pushed_awaited(deleted, &delete).await);
      counted.push(skips());
      w13_2_e2a_moved(held, &mut tip, "after the delete").await;
      counted.push(skips());
      let (push, landing) = w13_2_e_asked_to_land(dropped, &create).await;
      drop((push, landing));
      counted.push(skips());
      w13_2_e2a_moved(held, &mut tip, "after the dropped push").await;
      counted.push(skips());
      let (_, green) = git_made("names-made").await;
      let made = version_awaited(green, 1, vec![file("a.txt", b"one\n")]).await;
      counted.push(skips());
      w13_2_e2a_moved(held, &mut tip, "after the server's commit").await;
      counted.push(skips());
      (answered, made, counted)
    },
    HISTORY_PATIENCE,
  );
  daemon.stop();
  let each: Vec<u64> = counted.windows(2).map(|pair| pair[1] - pair[0]).collect();
  assert_eq!(made, 1, "the server's commit is its green's first version");
  assert_eq!(
    each,
    [2, 0, 0, 1, 0, 2, 0],
    "the delete answered {answered:?}"
  );
}

/// What the shard's content store holds, as its objects, the bytes they take and the bytes charged.
fn w13_2_e2a_store_held(repository: RepositoryId) -> (u64, u64, u64) {
  on_state(|state| {
    let (content, _) = state.vcs_stores.git_ref(repository).expect("its store");
    let objects = u64::try_from(content.len()).unwrap();
    (objects, content.used(), content.charged())
  })
}

/// `request` pushed to `repository` from this shard, its one helper held before its seal begins, as far as its seal goes
/// without it, then dropped as an edge's ended task drops it; then the helper let go and ended. Whether the helper had
/// its commits to number, with what the store held before the push and after it.
async fn w13_2_e2a_dropped_mid_seal(
  repository: RepositoryId,
  request: &[u8],
) -> (bool, [(u64, u64, u64); 2]) {
  let before = w13_2_e2a_store_held(repository);
  let numbered = w13_2_e2a_beside(1, async {
    let (_, mut push) = on_state(|state| started(state, repository));
    on_state(|state| push.input(state, request)).expect("taken");
    on_state(|state| push.end(state)).expect("ended");
    let held = w13_2_e_hold_helpers(1).await;
    w13_2_e_stepped_until_it_waits(&mut push, &mut Vec::new());
    let super::AnswerState::Sealing(answer) = &push.answer else {
      panic!("past its seal");
    };
    let numbered = answer.sealing.is_numbered_beside();
    drop(push);
    drop(held);
    numbered
  })
  .await;
  (numbered, [before, w13_2_e2a_store_held(repository)])
}

/// W13.2-E2a review R1, P3 (A-1000; bounded by §3's cancellation rule). Do: drop a push of more commits than the sort has
/// buckets while a bulk helper has its commits to number and not begun, the helper held in a job of the test's; let the
/// helper go and end it; then push the same again beside a helper. Expect: the content store holding and charging what it
/// did before the push; the helper ended, whoever wanted its numbers gone; and the second push `ok`, its every commit
/// numbered by the helper.
#[test]
fn a_push_dropped_while_its_commits_are_numbered_leaves_nothing_and_holds_no_helper() {
  let (_store, daemon) = crate::test_store::audit_daemon_of_stored(1);
  crate::test_store::keep_landed(&daemon);
  let repository = git_repository_on(&daemon, "dropped-mid-seal");
  let mut history = W132E2aHistory::of(ObjectFormat::Sha1);
  let (mut objects, mut late) = (Vec::new(), Vec::new());
  let line = history.line((&mut objects, &mut late), "dropped", (None, None));
  objects.extend(late);
  let commands = [history.sets("refs/heads/main", line[line.len() - 1], None)];
  let request = history.request(&objects, &commands);
  let (first, (answered, [numbered, ..])) = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      (
        w13_2_e2a_dropped_mid_seal(repository, &request).await,
        w13_2_e2a_pushed_beside(repository, &request, 1).await,
      )
    },
    HISTORY_PATIENCE,
  );
  daemon.stop();
  let (had, [before, after]) = first;
  assert!(had, "the helper had the commits as the push was dropped");
  assert_eq!(after, before, "nothing of the dropped push is held");
  assert_eq!(answered, [b"ok"]);
  assert_eq!(numbered, u64::try_from(W13_2_E2A_COMMITS).unwrap());
}

/// `objects` admitted to a push to `repository`, each held whole, no pack bringing them, and sealed from this shard
/// beside `workers` bulk helpers of the test's own: the commits the helpers numbered, and the generation number the
/// sealed push gives each of `commits`. The push is then given back.
async fn w13_2_e2a_sealed_whole(
  repository: RepositoryId,
  (objects, commits): (&W132E2aObjects, &[ObjectId]),
  workers: usize,
) -> (u64, Vec<u64>) {
  use crate::vcs_store::{GitPush, HELPER_GENERATIONS_COMMITS, SealTurn};
  let numbered = || w13_2_e_counts([HELPER_GENERATIONS_COMMITS])[0];
  let before = numbered();
  let sealed = w13_2_e2a_beside(workers, async {
    let mut sealing = on_state(|state| {
      let mut push = GitPush::begin(&state.vcs_stores, repository).expect("a store");
      push.admit_whole_for_test(state, objects).expect("admitted");
      push.sealing(state).expect("begun")
    });
    loop {
      let turned = on_state(|state| sealing.turn(state, state.config.step_quantum_ns()));
      match turned.expect("a turn") {
        SealTurn::Sealed(sealed) => break sealed,
        SealTurn::More(more) => sealing = *more,
      }
      core::future::poll_fn(|waiting| sealing.poll_helped(waiting)).await;
      slates_rt::futures::yield_now().await;
    }
  })
  .await;
  let counted = numbered() - before;
  let generations = on_state(|state| {
    let each = commits.iter().map(|id| sealed.rank(state, *id)).collect();
    sealed.abandon(state);
    each
  });
  (counted, generations)
}

/// W13.2-E2a review R1, P2 (A-1000): a push no pack brought is numbered beside its turns as a pack's is. Do: seal a line
/// of more commits than the sort has buckets, each object held whole, over a commit the repository holds, beside sixteen
/// helpers and beside none; and the line alone to an empty repository. Expect: every commit numbered by a helper where
/// there are any and none where there are none; and each commit one more than its parents' greatest every way. Red
/// before: the turn that read the last parent went on to number them itself, the helpers never asked.
#[test]
fn commits_no_pack_brought_are_numbered_beside_the_turns_over_a_repository_that_holds_objects() {
  let (_store, daemon) = crate::test_store::audit_daemon_of_stored(1);
  crate::test_store::keep_landed(&daemon);
  let [holding, empty] = ["whole-over", "whole-first"].map(|name| git_repository_on(&daemon, name));
  let mut history = W132E2aHistory::of(ObjectFormat::Sha1);
  let (mut objects, mut late) = (Vec::new(), Vec::new());
  let seed = history.commit((&mut objects, &mut late), "seed", &[]);
  objects.extend(late);
  let commands = [history.sets("refs/heads/main", seed, None)];
  let request = history.request(&objects, &commands);
  let mut brought = |word: &str, from: Option<ObjectId>| {
    let (mut objects, mut late) = (Vec::new(), Vec::new());
    let line = history.line((&mut objects, &mut late), word, (from, None));
    objects.extend(late);
    (objects, line)
  };
  let (over, first) = (brought("over", Some(seed)), brought("first", None));
  let expected = [&over, &first]
    .map(|(_, line)| -> Vec<u64> { line.iter().map(|id| history.commits[id].2).collect() });
  let seen = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      assert_eq!(reasons(&pushed_awaited(holding, &request).await), [b"ok"]);
      [
        w13_2_e2a_sealed_whole(holding, (&over.0, &over.1), 16).await,
        w13_2_e2a_sealed_whole(holding, (&over.0, &over.1), 0).await,
        w13_2_e2a_sealed_whole(empty, (&first.0, &first.1), 16).await,
      ]
    },
    HISTORY_PATIENCE,
  );
  daemon.stop();
  let every = u64::try_from(W13_2_E2A_COMMITS).unwrap();
  let [over, first] = expected;
  assert_eq!(
    seen.each_ref().map(|(counted, _)| *counted),
    [every, 0, every]
  );
  assert_eq!(
    seen.map(|(_, generations)| generations),
    [over.clone(), over, first]
  );
}
