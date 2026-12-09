//! A-657's server tests: Mercurial pushes landed on a daemon's owning shard through A-635's append, held to what stock
//! 7.2 answered (`crates/hg/fixtures/push`, made by `make-push-fixtures.sh`): the fixtures' repository rebuilt from its
//! texts in a new Mercurial repository (every node 7.2's), then each stock push landed on it and its reply compared
//! byte for byte with 7.2's.

use std::collections::BTreeSet;

use proptest::prelude::*;
use slates_db::catalog::{Principal, RepositoryId, StateLog, VolumeId as DbVolumeId};
use slates_hg::bundle2::Bundle2;
use slates_hg::changegroup::{Changegroup, Group, Revision, Version};
use slates_hg::index::Log;
use slates_hg::phases::{Phase, PhaseHead};
use slates_hg::push::check::HeadsArgument;
use slates_hg::push::reply::{Refused, Reply};
use slates_hg::push::{Asks, BookmarkAt, ChangegroupPart, Outcome, Taken, Unbundle, read};
use slates_hg::{Admission, NULL_NODE, Node, delta, node};
use slates_ipc::protocol::{ObjectFormat, ReplyBody, RequestBody, VcsTool};

use super::{
  BOOKMARK_TAG, LINE_TAG, bookmark_name, bookmark_of, branch_prefix, line_name, line_of,
  transaction_id,
};
use crate::state::ShardState;
use crate::verbs::dispatch;

/// Shape: how long a test waits for a shard's task (a rebuild) to end before it fails, as the import tests wait.
const TASK_WAIT: std::time::Duration = std::time::Duration::from_secs(60);
/// Shape: the push's name every test work's identity begins with.
const NAME: [u8; 32] = [7; 32];

/// A fixture file of `crates/hg/fixtures/push`.
macro_rules! fixture {
  ($name:literal) => {
    include_bytes!(concat!("../../../../hg/fixtures/push/", $name))
  };
}

fn owner() -> Principal {
  Principal::Uid {
    host: slates_db::HostId(0),
    uid: 1234,
  }
}

/// Room enough for anything a test holds.
fn room() -> Admission {
  Admission::new(u64::MAX)
}

/// A node's forty lower-case hexadecimal digits, as 7.2's `hex` writes them.
fn hex(node: &Node) -> String {
  crate::verbs::hex_of(node)
}

/// A changeset of the fixtures' repository as `make-push-fixtures.sh` made it with stock 7.2 (user `test`, date `0
/// 0`): its description, the one file it adds and that file's bytes, its parent among those made before it, and its
/// branch.
pub(crate) type Commit = (
  &'static str,
  &'static str,
  &'static [u8],
  Option<usize>,
  &'static str,
);

/// `base`, `second`, then another client's `other` and the stock push's `plain`, each on `second`; then two changesets
/// of a `stable` branch this repository's tests add, the first on `second`.
const COMMITS: [Commit; 6] = [
  ("base", "a", b"a\n", None, "default"),
  ("second", "b", b"b\n", Some(0), "default"),
  ("other", "e", b"e\n", Some(1), "default"),
  ("plain", "d", b"d\n", Some(1), "default"),
  ("on stable", "s", b"s\n", Some(1), "stable"),
  ("stable again", "t", b"t\n", Some(4), "stable"),
];

/// One changeset rebuilt: its node, first parent and text; its manifest's node, first parent and text; its file's
/// path, node and text.
#[derive(Clone, Debug)]
pub(crate) struct Made {
  pub(crate) node: Node,
  pub(crate) p1: Node,
  pub(crate) text: Vec<u8>,
  pub(crate) manifest: (Node, Node, Vec<u8>),
  pub(crate) file: (Vec<u8>, Node, Vec<u8>),
  /// The file's revision it changes and that revision's text, where it changes a file its parent holds ([`edited`]):
  /// what a changegroup sends its file revision as a delta over. None for a file it adds.
  pub(crate) file_base: Option<(Node, Vec<u8>)>,
}

/// The fixtures' repository rebuilt from its texts as 7.2's `commit` writes them (§4.17.3 decision 7's fields).
fn history() -> Vec<Made> {
  history_of(&COMMITS)
}

/// `commits` rebuilt from their texts as 7.2's `commit` writes them, each adding its one file to its parent's.
pub(crate) fn history_of(commits: &[Commit]) -> Vec<Made> {
  let mut made: Vec<Made> = Vec::new();
  let mut manifests: Vec<Vec<(Vec<u8>, Node)>> = Vec::new();
  for &(description, path, bytes, parent, branch) in commits {
    let file = node::compute(&NULL_NODE, &NULL_NODE, bytes).unwrap();
    let mut entries = parent.map(|at| manifests[at].clone()).unwrap_or_default();
    entries.push((path.as_bytes().to_vec(), file));
    entries.sort();
    let text: Vec<u8> = entries
      .iter()
      .flat_map(|(path, node)| [path.as_slice(), b"\0", hex(node).as_bytes(), b"\n"].concat())
      .collect();
    let parent_manifest = parent.map_or(NULL_NODE, |at| made[at].manifest.0);
    let manifest = node::compute(&parent_manifest, &NULL_NODE, &text).unwrap();
    let p1 = parent.map_or(NULL_NODE, |at| made[at].node);
    let extras = if branch == "default" {
      String::new()
    } else {
      format!(" branch:{branch}")
    };
    let changeset = format!(
      "{}\ntest\n0 0{extras}\n{path}\n\n{description}",
      hex(&manifest)
    )
    .into_bytes();
    made.push(Made {
      node: node::compute(&p1, &NULL_NODE, &changeset).unwrap(),
      p1,
      text: changeset,
      manifest: (manifest, parent_manifest, text),
      file: (path.as_bytes().to_vec(), file, bytes.to_vec()),
      file_base: None,
    });
    manifests.push(entries);
  }
  made
}

/// A changeset on `made[parent]` that changes `path`, a file the parent's manifest holds, to `bytes`, described
/// `description`, on `default`: its file revision's first parent the parent's revision of `path`, so a changegroup
/// sends it as a delta over that revision's text, `base` ([`changegroup`]), as most real pushes carry their files:
/// what a push's intake meets as a delta on a base that may have landed and been let go (A-767 C1).
pub(crate) fn edited(
  made: &[Made],
  parent: usize,
  (path, bytes, base): (&str, &[u8], &[u8]),
  description: &str,
) -> Made {
  let at = &made[parent];
  let mut entries = manifest_entries(&at.manifest.2);
  let held = entries
    .iter()
    .position(|(name, _)| name.as_slice() == path.as_bytes())
    .expect("the parent's manifest holds the path");
  let base_node = entries[held].1;
  let file = node::compute(&base_node, &NULL_NODE, bytes).unwrap();
  entries[held].1 = file;
  let text: Vec<u8> = entries
    .iter()
    .flat_map(|(path, node)| [path.as_slice(), b"\0", hex(node).as_bytes(), b"\n"].concat())
    .collect();
  let manifest = node::compute(&at.manifest.0, &NULL_NODE, &text).unwrap();
  let changeset = format!("{}\ntest\n0 0\n{path}\n\n{description}", hex(&manifest)).into_bytes();
  Made {
    node: node::compute(&at.node, &NULL_NODE, &changeset).unwrap(),
    p1: at.node,
    text: changeset,
    manifest: (manifest, at.manifest.0, text),
    file: (path.as_bytes().to_vec(), file, bytes.to_vec()),
    file_base: Some((base_node, base.to_vec())),
  }
}

/// A manifest's text as its entries, each a path and its file node, in its order.
fn manifest_entries(text: &[u8]) -> Vec<(Vec<u8>, Node)> {
  text
    .split(|byte| *byte == b'\n')
    .filter(|line| !line.is_empty())
    .map(|line| {
      let split = line
        .iter()
        .position(|byte| *byte == 0)
        .expect("a manifest line names its path");
      let digits = std::str::from_utf8(&line[split + 1..]).expect("its node in hex");
      let mut node = [0u8; 20];
      for (at, byte) in node.iter_mut().enumerate() {
        let pair = digits.get(2 * at..2 * at + 2).expect("two hex digits");
        *byte = u8::from_str_radix(pair, 16).expect("a hex digit pair");
      }
      (line[..split].to_vec(), node)
    })
    .collect()
}

/// A revision sent as its full text against the null node, its second parent none.
fn full_text(node: Node, p1: Node, link: Node, data: &[u8]) -> Revision<'_> {
  Revision {
    node,
    p1,
    p2: NULL_NODE,
    base: NULL_NODE,
    link,
    flags: 0,
    info: None,
    protocol_flags: 0,
    data,
    sidedata: None,
  }
}

/// A changegroup 03 of the changesets `which`, every revision a full text against the null node but a file revision
/// that changes a file its parent holds ([`Made::file_base`]), sent as a delta over that base.
pub(crate) fn changegroup(made: &[Made], which: &[usize]) -> ChangegroupPart {
  let mut deltas: Vec<Vec<u8>> = Vec::new();
  for at in which {
    for (kind, text) in [&made[*at].text, &made[*at].manifest.2, &made[*at].file.2]
      .into_iter()
      .enumerate()
    {
      let mut encoded = Vec::new();
      match (&made[*at].file_base, kind) {
        (Some((_, base)), 2) => delta::encode_lines(base, text, &mut encoded).unwrap(),
        _ => delta::encode_full_text(text, &mut encoded).unwrap(),
      }
      deltas.push(encoded);
    }
  }
  let mut revisions = Vec::new();
  for (index, at) in which.iter().enumerate() {
    let made = &made[*at];
    revisions.push(full_text(made.node, made.p1, made.node, &deltas[3 * index]));
  }
  for (index, at) in which.iter().enumerate() {
    let made = &made[*at];
    revisions.push(full_text(
      made.manifest.0,
      made.manifest.1,
      made.node,
      &deltas[3 * index + 1],
    ));
  }
  let mut files = Vec::new();
  for (index, at) in which.iter().enumerate() {
    let made = &made[*at];
    let start = revisions.len();
    let mut revision = full_text(made.file.1, NULL_NODE, made.node, &deltas[3 * index + 2]);
    if let Some((base, _)) = &made.file_base {
      revision.p1 = *base;
      revision.base = *base;
    }
    revisions.push(revision);
    files.push(Group {
      name: made.file.0.as_slice(),
      revisions: start..start + 1,
    });
  }
  let count = which.len();
  let group = Changegroup {
    version: Version::V03,
    revisions,
    changelog: 0..count,
    manifests: count..2 * count,
    trees: Vec::new(),
    files,
  };
  let mut payload = Vec::new();
  group.encode(&mut payload).unwrap();
  ChangegroupPart {
    version: Version::V03,
    changesets: None,
    target_phase: None,
    tree_manifests: false,
    payload,
  }
}

/// A mandatory part.
pub(super) fn taken(id: u32, asks: Asks) -> Taken {
  Taken {
    id,
    mandatory: true,
    asks,
  }
}

/// A stock push as 7.2's client sent it.
fn stock(bytes: &[u8]) -> Unbundle {
  let bundle = Bundle2::decode(bytes, &mut room()).unwrap();
  read(&bundle, &mut room()).unwrap()
}

/// A reply's bytes.
fn encoded(reply: &Reply) -> Vec<u8> {
  let mut out = Vec::new();
  reply.encode(&mut out).unwrap();
  out
}

/// A Mercurial repository on the shard, whose pushes keep their revisions in its store there (A-662's Mercurial arm).
#[derive(Clone, Copy, Debug)]
struct Hg {
  repository: RepositoryId,
  root: DbVolumeId,
}

impl Hg {
  /// The green a name binds.
  fn bound(&self, state: &ShardState, name: &str) -> Option<DbVolumeId> {
    state
      .db
      .partition()
      .repositories()
      .branch(self.repository, name)
  }

  /// The draft roots the register holds.
  fn roots(&self, state: &ShardState) -> BTreeSet<Node> {
    state
      .db
      .partition()
      .repositories()
      .phase_roots(self.repository)
      .filter(|(phase, _)| *phase == 1)
      .map(|(_, node)| Node::try_from(node).unwrap())
      .collect()
  }

  /// The phases log's position.
  fn phases(&self, state: &ShardState) -> u64 {
    state
      .db
      .partition()
      .repositories()
      .log_position(self.repository, StateLog::Phases)
      .unwrap()
  }

  /// How many changesets the repository's index in its store holds.
  fn changesets(&self, state: &ShardState) -> u32 {
    let (content, store) = state.vcs_stores.mercurial_ref(self.repository).unwrap();
    store.index.len(content, Log::Changelog)
  }

  /// Whether the repository's index in its store holds changeset `node`.
  fn holds(&self, state: &ShardState, node: &Node) -> bool {
    let (content, store) = state.vcs_stores.mercurial_ref(self.repository).unwrap();
    store.index.rev(content, Log::Changelog, node).is_some()
  }
}

impl Hg {
  /// A new Mercurial repository `name`, its first line `default`'s, empty, made from a task on the shard: the creation
  /// awaited, as a client's is answered (`test_store::created`), never waited for on the shard's thread.
  async fn made(name: &str) -> Hg {
    let line = line_name(b"default", 0);
    let asked = (name, VcsTool::Mercurial, ObjectFormat::Sha1, line.as_str());
    let (repository, root) = crate::test_store::created(&owner(), asked).await;
    Hg { repository, root }
  }
}

impl Hg {
  /// [`Hg::made`], its policy then set not to publish (`hg_publishing` false, policy version 1), as the tests' own
  /// prepared pushes judged it (`Terms`' publishing false): a push's changesets stay drafts unless its parts publish
  /// them.
  async fn made_non_publishing(name: &str) -> Hg {
    let hg = Hg::made(name).await;
    let owned = name.to_owned();
    crate::repository::svn_commit::tests::on(move |state| {
      set_policy(state, (&owned, 0), Vec::new())
    });
    hg
  }
}

/// One part as [`bundled`] lays it out before encoding: its id, its kind, its parameters and its payload.
type BundledPart = (
  u32,
  &'static [u8],
  Vec<slates_hg::bundle2::Param<'static>>,
  Vec<u8>,
);

/// `unbundle`'s parts as the bundle2 a client sends: its replycaps, check:heads, changegroup, phase-heads and bookmarks
/// parts, each mandatory, in order, each under its own id (a reply names a part by it). A part of another kind is no push these tests send whole.
pub(super) fn bundled(unbundle: &Unbundle) -> Vec<u8> {
  use slates_hg::bundle2::{Event, Param, Part};
  let mut payloads: Vec<BundledPart> = Vec::new();
  for part in &unbundle.parts {
    match &part.asks {
      Asks::ReplyCaps(caps) => payloads.push((part.id, b"REPLYCAPS", Vec::new(), caps.clone())),
      Asks::CheckHeads(heads) => {
        let mut payload = Vec::new();
        slates_hg::heads::encode(heads, &mut payload);
        payloads.push((part.id, b"CHECK:HEADS", Vec::new(), payload));
      }
      Asks::Changegroup(group) => {
        assert_eq!(group.version, Version::V03, "a version-03 changegroup");
        let version = Param {
          key: b"version",
          value: b"03",
        };
        payloads.push((
          part.id,
          b"CHANGEGROUP",
          vec![version],
          group.payload.clone(),
        ));
      }
      Asks::PhaseHeads(heads) => {
        let mut payload = Vec::new();
        slates_hg::phases::encode(heads, &mut payload);
        payloads.push((part.id, b"PHASE-HEADS", Vec::new(), payload));
      }
      Asks::Bookmarks(marks) => {
        let marks: Vec<_> = marks
          .iter()
          .map(|mark| slates_hg::bookmarks::Bookmark {
            name: &mark.name,
            node: mark.node,
          })
          .collect();
        let mut payload = Vec::new();
        slates_hg::bookmarks::encode(&marks, &mut payload).expect("a bookmarks payload");
        payloads.push((part.id, b"BOOKMARKS", Vec::new(), payload));
      }
      other => panic!("no bundle2 written for {other:?}"),
    }
  }
  let parts = payloads
    .iter()
    .map(|(id, kind, params, _)| Part {
      kind,
      id: *id,
      mandatory_params: params.len(),
      params: params.clone(),
      depth: 0,
    })
    .collect();
  let events = payloads
    .iter()
    .enumerate()
    .flat_map(|(at, (_, _, _, payload))| [Event::Open(at), Event::Chunk(payload), Event::Close])
    .collect();
  let bundle = Bundle2 {
    params: Vec::new(),
    parts,
    events,
  };
  let mut out = Vec::new();
  bundle.encode(&mut out).expect("a bundle2");
  out
}

/// `unbundle` pushed to `hg`'s repository through the daemon's driver from a task on its shard
/// ([`super::unbundle`]): every store wait awaited, never the shard's thread blocked. What it came to.
async fn pushed(hg: &Hg, unbundle: &Unbundle) -> Outcome {
  pushed_bytes(hg, &bundled(unbundle)).await
}

/// `bundle`, a bundle2 as a client sends it, pushed as [`pushed`] pushes one.
async fn pushed_bytes(hg: &Hg, bundle: &[u8]) -> Outcome {
  pushed_bytes_to(hg.repository, bundle).await
}

/// `bundle` pushed to repository `id` by the tests' owner through the daemon's driver ([`super::unbundle`]), from a
/// task on its shard: what it came to.
async fn pushed_bytes_to(id: RepositoryId, bundle: &[u8]) -> Outcome {
  super::unbundle(id, (&owner(), &HeadsArgument::Force, bundle), &mut room())
    .await
    .expect("a served view")
}

/// `part` pushed alone to repository `id` ([`pushed_bytes_to`]), from a task on its shard, accepted: as a client's push of
/// the changegroup lands it, every store wait awaited.
pub(crate) async fn pushed_changegroup(id: RepositoryId, part: ChangegroupPart) {
  let unbundle = Unbundle {
    parts: vec![taken(0, Asks::Changegroup(part))],
  };
  let outcome = pushed_bytes_to(id, &bundled(&unbundle)).await;
  assert!(
    matches!(outcome, Outcome::Accepted(_)),
    "the push was refused: {outcome:?}"
  );
}

/// Ruling R, piece (i) (main 01a20182's ruling of 2026-11-26: a push's changeset is homed in the region, its record
/// naming one homed list, and no record names content not durable at its homes, A-727's rule). Do: start a daemon over
/// an anchor segment that holds no content object, so no shard of it can publish an image (`verbs::publish_shard`
/// refuses `RecoveryIncomplete`) and no home can make what it keeps durable; push two changesets to a Mercurial
/// repository there. Expect: the push refused in slates' words that its changeset was not made durable at its homes
/// (`HOMED_SHORT`), its homing counted short (`vcs.hg.push_homed_short`), nothing of it in the repository's register,
/// and nothing held for the region once its attempt's holds are settled. Red before: the push landed and its entry
/// committed, naming segments no home held.
#[test]
fn a_push_whose_changeset_is_not_durable_at_its_homes_is_refused_and_records_nothing() {
  use crate::repository::store_tests::{anchor_of, daemon_over};
  let profile = crate::daemon::test_profile();
  let instance = format!("hg-unhomed-{}", std::process::id());
  let store = crate::test_store::TestStore::start("hg-unhomed");
  let anchor = anchor_of(&instance);
  let daemon = daemon_over(&instance, (&anchor.0, &anchor.1), &store);
  daemon.bootstrap(true).unwrap();
  let hg = made_on(&daemon, "unhomed");
  crate::daemon::observe_first(&daemon, |state| {
    crate::verbs::publish_shard(state).unwrap();
  });
  daemon.stop();
  // Its successor over the same segment, its anchor's content object gone: its shards keep no recovery image.
  let mut config = crate::DaemonConfig::derive(&profile, &instance, Some(1));
  config.vcs_disk = Some(store.handle());
  let (handoff, len) = anchor.0.handoff().unwrap();
  let source = crate::daemon::SegmentSource::Handoff {
    handoff,
    len,
    content: None,
    rendezvous: anchor.1.adoption(),
  };
  let daemon = crate::Daemon::start(&profile, config, source).unwrap();

  let repository = hg.repository;
  let made = history_of(&[
    ("one", "one", b"one\n", None, "default"),
    ("two", "two", b"two\n", Some(0), "default"),
  ]);
  let bundle = crate::vcs_http::daemon_edge_tests::history_bundle(&made, &[0, 1]);
  let outcome = crate::test_store::run_on_first(
    &daemon,
    move || async move { pushed_bytes_to(repository, &bundle).await },
    NAMED_PATIENCE,
  );
  let settled = until(&daemon, |_| {
    crate::vcs_store::homes::region_held_here().is_empty()
  });
  let (records, short) = crate::daemon::observe_first(&daemon, move |state| {
    let records = (0..)
      .map_while(|index| {
        state
          .db
          .partition()
          .repositories()
          .object_record(repository, index)
      })
      .count();
    let short = state
      .refusals
      .get(super::super::hg_run::HOMED_SHORT)
      .copied()
      .unwrap_or(0);
    (records, short)
  });
  daemon.stop();
  let words = match &outcome {
    Outcome::Refused(reply) => encoded(reply),
    other => panic!("the push was not refused: {other:?}"),
  };
  assert!(
    words
      .windows(super::HOMED_SHORT.len())
      .any(|at| at == super::HOMED_SHORT),
    "refused in slates' words for a changeset not durable at its homes: {}",
    String::from_utf8_lossy(&words)
  );
  assert!(short > 0, "its homing counted short");
  assert_eq!(records, 0, "nothing of the push in the register");
  assert!(
    settled,
    "nothing held for the region once its holds settled"
  );
}

/// Unit 43 (main 01a20182's r42 of 2026-11-26: a restart's one unit applied a whole tree's chain entry in one step,
/// 329.6 ms of CPU at 6a4dcbc6a, 952.7 ms at 20a49642c). Do: on a stored shard push a line of [`WIDE_TREE`] changesets
/// each adding a file, so `default`'s green records one entry naming every file; replay that green's chain as a
/// restart does with each apply step given one nanosecond (`verbs::TEST_REPLAY_APPLY_BUDGET_NS`). Expect: the replay
/// ends, its one entry applied in more steps than one. Red before: an entry's apply was one `apply_recorded` call, a
/// step an entry.
#[test]
fn a_restarts_replay_applies_a_whole_trees_entry_a_slice_at_a_time() {
  let (made, all) = wide_history(WIDE_TREE, 0);
  let bundle = crate::vcs_http::daemon_edge_tests::history_bundle(&made, &all);
  let steps = crate::test_store::run_on_stored_shard(move || async move {
    let hg = Hg::made("sliced-apply").await;
    let outcome = pushed_bytes_to(hg.repository, &bundle).await;
    assert!(matches!(outcome, Outcome::Accepted(_)), "{outcome:?}");
    crate::repository::svn_commit::tests::on(|state| {
      crate::verbs::TEST_REPLAY_APPLY_BUDGET_NS.with(|budget| budget.set(Some(1)));
      let steps = crate::verbs::replay_apply_steps_for_test(state, hg.root);
      crate::verbs::TEST_REPLAY_APPLY_BUDGET_NS.with(|budget| budget.set(None));
      (steps, state.db.partition().green_head(hg.root))
    })
  });
  let (steps, entries) = steps;
  let steps = steps.expect("the green's replay ended");
  println!("unit 43: {entries} entries applied in {steps} steps");
  assert!(
    steps > entries,
    "the entry's apply sliced: {steps} steps for {entries} entries"
  );
}

/// Ruling R piece (ii)'s oracle (main 01a20182's ruling of 2026-11-26: the segment homed as it landed, and a holder's
/// landed segment the owner's byte for byte, by identity). Do: on a stored shard, cut a push's segments at one byte and
/// push four changesets; then make its run whole on a second node's store that holds none of it, as a holder's rebuild
/// does (`vcs_store::homed_run_on_store`), and again. Expect: the list and every segment fetched from the region once
/// (`vcs_store.hg_run_fetched` the segments and the list), the second pass fetching nothing; and on the second store
/// the list and each segment's `Record`, `Payload` and `Texts`, read by identity, the owner's byte for byte. Red before:
/// a holder's rebuild read its own store alone and was refused `Unlanded`.
#[test]
fn a_holders_run_lands_the_owners_segments_byte_for_byte_by_identity() {
  let holder = crate::test_store::TestStore::start("hg-holder-store");
  let theirs = holder.handle();
  let (fetched, again, entries, differing) =
    crate::test_store::run_on_stored_shard(move || async move {
      let hg = Hg::made("fetched").await;
      let made = history_of(&[
        ("one", "one", b"one\n", None, "default"),
        ("two", "two", b"two\n", Some(0), "default"),
        ("three", "three", b"three\n", Some(1), "default"),
        ("four", "four", b"four\n", Some(2), "default"),
      ]);
      super::super::hg_run::TEST_SEGMENT_BYTES.with(|bound| bound.set(1));
      let outcome = pushed_bytes_to(
        hg.repository,
        &crate::vcs_http::daemon_edge_tests::history_bundle(&made, &[0, 1, 2, 3]),
      )
      .await;
      super::super::hg_run::TEST_SEGMENT_BYTES.with(|bound| bound.set(0));
      assert!(matches!(outcome, Outcome::Accepted(_)), "{outcome:?}");
      let (homed, ours) = crate::repository::svn_commit::tests::on(|state| {
        let records = state.db.partition().repositories();
        let homed = (0..)
          .map_while(|index| records.object_record(hg.repository, index))
          .filter_map(slates_hg::import::record::homed_run_of)
          .last();
        (
          homed.expect("the push's homed run"),
          state.vcs_disk.clone().expect("a store"),
        )
      });
      let count = || {
        crate::repository::svn_commit::tests::on(|state| {
          state
            .refusals
            .get(crate::vcs_store::HG_RUN_FETCHED)
            .copied()
            .unwrap_or(0)
        })
      };
      let before = count();
      let ran = crate::vcs_store::homed_run_on_store(&theirs, hg.repository, homed).await;
      let fetched = count() - before;
      assert!(ran.is_some(), "the run made whole on the second store");
      let again = crate::vcs_store::homed_run_on_store(&theirs, hg.repository, homed).await;
      let again = (again.is_some(), count() - before - fetched);
      let read = async |disk: &slates_store::owner::StoreHandle,
                        (identity, len): ([u8; 32], u64)| {
        crate::vcs_store::keyed_bytes(disk, identity, len).await
      };
      let list = read(&ours, (homed.list, homed.len))
        .await
        .expect("the owner's list");
      let mut differing = Vec::new();
      if read(&theirs, (homed.list, homed.len)).await.as_deref() != Some(&list[..]) {
        differing.push("the list".to_owned());
      }
      let entries = slates_hg::import::record::segment_list_of(&list).expect("a list");
      for entry in &entries {
        for (name, section) in [
          ("record", entry.record),
          ("payload", entry.payload),
          ("texts", entry.texts),
        ] {
          let owners = read(&ours, section).await;
          if owners.is_none() || read(&theirs, section).await != owners {
            differing.push(format!("segment {}'s {name}", entry.sequence));
          }
        }
      }
      (fetched, again, entries.len(), differing)
    });
  drop(holder);
  assert!(entries >= 3, "several segments: {entries}");
  assert_eq!(
    fetched,
    u64::try_from(entries).unwrap() + 1,
    "each segment and the list fetched once"
  );
  assert_eq!(again, (true, 0), "a second pass fetches nothing");
  assert!(
    differing.is_empty(),
    "the holder's sections differ from the owner's: {differing:?}"
  );
}

/// A crash after a push's answer: on a two-shard daemon over a retained segment and a store, push six changesets cut at
/// one byte, its settles held unsent where `settles_held`; stop it without publishing anything more and start a successor
/// over the same segment, waiting for its recovery (and, settles held, its resolution pass). The objects its record names,
/// and those of them the successor's region read could not read back.
fn crash_after_a_push(name: &'static str, settles_held: bool) -> (usize, Vec<[u8; 32]>) {
  use slates_anchor::AnchorSegment;
  let profile = crate::daemon::test_profile();
  let instance = format!("{name}-{}", std::process::id());
  let store = crate::test_store::TestStore::start(name);
  let mut config = crate::DaemonConfig::derive(&profile, &instance, Some(2));
  config.vcs_disk = Some(store.handle());
  let segment = AnchorSegment::create(&instance, &profile.facts.identity, config.geometry)
    .unwrap()
    .with_content(&format!("{instance}-con"), config.content_bytes())
    .unwrap();
  let rendezvous = slates_ipc::HeldRendezvous::hold(&instance).unwrap();
  let source = || {
    let (handoff, len) = segment.handoff().unwrap();
    crate::daemon::SegmentSource::Handoff {
      handoff,
      len,
      content: segment.content_handoff().unwrap(),
      rendezvous: rendezvous.adoption(),
    }
  };
  let first = crate::Daemon::start(&profile, config.clone(), source()).unwrap();
  first.bootstrap(true).unwrap();
  let hg = made_on(&first, name);
  let repository = hg.repository;
  let made = history_of(&[
    ("one", "one", b"one\n", None, "default"),
    ("two", "two", b"two\n", Some(0), "default"),
    ("three", "three", b"three\n", Some(1), "default"),
    ("four", "four", b"four\n", Some(2), "default"),
    ("five", "five", b"five\n", Some(3), "default"),
    ("six", "six", b"six\n", Some(4), "default"),
  ]);
  let bundle = crate::vcs_http::daemon_edge_tests::history_bundle(&made, &[0, 1, 2, 3, 4, 5]);
  let named = crate::test_store::run_on_first(
    &first,
    move || async move {
      // Where asked, the shard's settles wait unsent, so the stop leaves the attempt's moves to its records unsent, as a
      // crash between the entry and its settle does (A-727 (d1a-3)).
      crate::vcs_store::homes::hold_settles(settles_held);
      super::super::hg_run::TEST_SEGMENT_BYTES.with(|bound| bound.set(1));
      let outcome = pushed_bytes_to(repository, &bundle).await;
      super::super::hg_run::TEST_SEGMENT_BYTES.with(|bound| bound.set(0));
      assert!(matches!(outcome, Outcome::Accepted(_)), "{outcome:?}");
      let (homed, disk) = crate::repository::svn_commit::tests::on(|state| {
        let records = state.db.partition().repositories();
        let homed = (0..)
          .map_while(|index| records.object_record(repository, index))
          .filter_map(slates_hg::import::record::homed_run_of)
          .last();
        (
          homed.expect("the push's homed run"),
          state.vcs_disk.clone().expect("a store"),
        )
      });
      let list = crate::vcs_store::keyed_bytes(&disk, homed.list, homed.len)
        .await
        .expect("its list");
      let mut named = vec![homed.list];
      for entry in slates_hg::import::record::segment_list_of(&list).expect("a list") {
        named.extend([entry.record.0, entry.payload.0, entry.texts.0]);
      }
      named
    },
    NAMED_PATIENCE,
  );
  // The crash: nothing more published.
  first.stop();
  let second = crate::Daemon::start(&profile, config, source()).unwrap();
  let count = named.len();
  let lost = crate::test_store::run_on_first(
    &second,
    move || async move {
      // The successor's recovery of the repository first, its event, not a time: its stores made, its images' holds
      // and notes restored with them.
      loop {
        let recovered = crate::repository::svn_commit::tests::on(|state| {
          state.vcs_stores.unrecovered(repository).is_none()
            && !state.vcs_stores.rebuilding(repository)
            && state.vcs_stores.holds(repository)
        });
        if recovered {
          break;
        }
        slates_rt::futures::yield_now().await;
      }
      let (origin, shards) =
        crate::repository::svn_commit::tests::on(|state| (state.shard, state.shards.clone()));
      // Where the settles were held, the successor's start owes a resolution of the earlier process's attempt (A-727
      // (d1a-3)): run here, as the region's period turn runs it, before anything is read.
      if settles_held {
        crate::vcs_store::homes::resolve_owed();
        crate::vcs_store::homes::resolve_ended(origin, &shards, crate::fleet::live_budget()).await;
      }
      let mut lost = Vec::new();
      for identity in named {
        let read = crate::vcs_store::homes::read_in_region(
          origin,
          &shards,
          slates_vcs::ContentId(identity),
          crate::fleet::live_budget(),
        )
        .await;
        if read.is_none() {
          lost.push(identity);
        }
      }
      lost
    },
    NAMED_PATIENCE,
  );
  second.stop();
  drop(segment);
  (count, lost)
}

/// The one barrier keeps A-727's rule (main 01a20182's order of 2026-11-26: no entry names an object not durable at its
/// homes). Do: [`crash_after_a_push`] with its settles sent: its segments' sections and its list homed on both shards, the
/// crash after its answer. Expect every object its record names (the list and each segment's three sections) read back
/// from the region on the successor (`homes::read_in_region`, brought back from the node's store by its home's landed
/// note). Red with the barrier taken out: 29 of 55 lost, those kept on the shard the entry's own publication did not
/// cover.
#[test]
fn a_crash_after_a_pushs_answer_loses_no_object_its_record_names() {
  let (count, lost) = crash_after_a_push("hg-one-barrier", false);
  assert!(count > 10, "many objects named: {count}");
  assert!(
    lost.is_empty(),
    "{} of {count} named objects lost by the crash",
    lost.len()
  );
}

/// A-727 (d1a-3) for Mercurial (record v13 names its push's attempt: the record names its segments only through its
/// list). Do: [`crash_after_a_push`] with its settles held unsent, so the successor finds every homed object held for an
/// attempt of the earlier process and resolves it by the repository's records. Expect every object its record names read
/// back from the region after the pass. Red before v13: no Mercurial record named a hold, so the pass let every
/// segment's hold go.
#[test]
fn a_crash_between_a_pushs_entry_and_its_settle_resolves_every_hold_by_the_attempt_its_record_names()
 {
  let (count, lost) = crash_after_a_push("hg-resolved", true);
  assert!(count > 10, "many objects named: {count}");
  assert!(
    lost.is_empty(),
    "{} of {count} named objects lost to the resolution",
    lost.len()
  );
}

/// The homing's barrier, once a home shard (main 01a20182's order of 2026-11-26 after r42 at 20a49642c: a push 89 to 123
/// s and a restart's CPU 48.0 to 57.7 s, each homed object waiting for its own home's publication; homes.rs: "One
/// barrier serves every window kept before it: group commit per shard"). Do: on a stored shard, cut a push's segments at
/// one byte and push six changesets, each of its segments homing three sections, then its list. Expect: the push accepted
/// and its homes' publications made for its tickets (`vcs_store.homes.published_for_ticket`) at most the node's shards,
/// one barrier a home shard. Red before: one an object homed.
#[test]
fn a_many_segment_pushs_homing_publishes_once_a_home_shard() {
  crate::test_store::run_on_stored_shard(|| async move {
    let hg = Hg::made("one-barrier").await;
    let made = history_of(&[
      ("one", "one", b"one\n", None, "default"),
      ("two", "two", b"two\n", Some(0), "default"),
      ("three", "three", b"three\n", Some(1), "default"),
      ("four", "four", b"four\n", Some(2), "default"),
      ("five", "five", b"five\n", Some(3), "default"),
      ("six", "six", b"six\n", Some(4), "default"),
    ]);
    super::super::hg_run::TEST_SEGMENT_BYTES.with(|bound| bound.set(1));
    let count = |name: &str| {
      crate::repository::svn_commit::tests::on(|state| {
        state.refusals.get(name).copied().unwrap_or(0)
      })
    };
    let published = count(crate::vcs_store::homes::HOME_PUBLISHED);
    let homed = count(super::super::hg_run::OBJECTS_HOMED);
    let outcome = pushed_bytes_to(
      hg.repository,
      &crate::vcs_http::daemon_edge_tests::history_bundle(&made, &[0, 1, 2, 3, 4, 5]),
    )
    .await;
    super::super::hg_run::TEST_SEGMENT_BYTES.with(|bound| bound.set(0));
    assert!(matches!(outcome, Outcome::Accepted(_)), "{outcome:?}");
    let shards = crate::repository::svn_commit::tests::on(|state| state.shards.len());
    let published = count(crate::vcs_store::homes::HOME_PUBLISHED) - published;
    let homed = count(super::super::hg_run::OBJECTS_HOMED) - homed;
    assert!(homed > 10, "many objects homed: {homed}");
    assert!(
      published <= u64::try_from(shards).unwrap(),
      "{published} publications for {homed} objects on {shards} shards"
    );
  });
}

/// The settle queue's shape (main 01a20182's order of 2026-11-26 after ruling R piece (i): an unbounded queue is CLAUDE.md
/// §2 item 8). Do: on a stored shard, cut a push's segments at one byte so each of its six changesets lands as segments
/// of their own, and push it. Expect: the push accepted, landed as several segments (each homing its `Record` and its
/// `Payload`, and its list), and its attempt's end owed the region as one settle carrying every object it homed
/// (`vcs_store.homes.settles_queued` 1). Red before: one settle an object homed, two a segment and one the list.
#[test]
fn a_many_segment_pushs_attempt_settles_its_homed_objects_as_one() {
  crate::test_store::run_on_stored_shard(|| async move {
    let hg = Hg::made("settled-once").await;
    let made = history_of(&[
      ("one", "one", b"one\n", None, "default"),
      ("two", "two", b"two\n", Some(0), "default"),
      ("three", "three", b"three\n", Some(1), "default"),
      ("four", "four", b"four\n", Some(2), "default"),
      ("five", "five", b"five\n", Some(3), "default"),
      ("six", "six", b"six\n", Some(4), "default"),
    ]);
    super::super::hg_run::TEST_SEGMENT_BYTES.with(|bound| bound.set(1));
    let count = |name: &str| {
      crate::repository::svn_commit::tests::on(|state| {
        state.refusals.get(name).copied().unwrap_or(0)
      })
    };
    let queued = count(crate::vcs_store::homes::SETTLES_QUEUED);
    let landed = count(super::super::hg_run::SEGMENTS_LANDED);
    let outcome = pushed_bytes_to(
      hg.repository,
      &crate::vcs_http::daemon_edge_tests::history_bundle(&made, &[0, 1, 2, 3, 4, 5]),
    )
    .await;
    super::super::hg_run::TEST_SEGMENT_BYTES.with(|bound| bound.set(0));
    assert!(matches!(outcome, Outcome::Accepted(_)), "{outcome:?}");
    let segments = count(super::super::hg_run::SEGMENTS_LANDED) - landed;
    assert!(segments >= 3, "landed as several segments: {segments}");
    assert_eq!(
      count(crate::vcs_store::homes::SETTLES_QUEUED) - queued,
      1,
      "one settle for the attempt's {segments} segments and its list"
    );
  });
}

/// The settle queue's bound (main 01a20182's order of 2026-11-26: a derived bound, a typed refusal at it, a counter).
/// Do: on a stored shard, begin as many attempts as the shard holds at once (`homes::settle_bound`), then push a
/// changeset; end those attempts and push it again. Expect: the first push refused in slates' words that the server has
/// as many pushes in flight as it holds (`PUSHES_AT_BOUND`), counted (`vcs_store.homes.attempts_at_bound`), nothing of
/// it in the register; the second accepted. Red before: no bound, so the attempts and the settles they owe grew without
/// one.
#[test]
fn a_push_past_the_shards_attempts_bound_is_refused_typed_and_the_next_lands() {
  crate::test_store::run_on_stored_shard(|| async move {
    let hg = Hg::made("at-bound").await;
    let made = history_of(&[("one", "one", b"one\n", None, "default")]);
    let bundle = crate::vcs_http::daemon_edge_tests::history_bundle(&made, &[0]);
    let held: Vec<slates_cluster::homes::HomeOwner> =
      crate::repository::svn_commit::tests::on(|state| {
        let bound = crate::vcs_store::homes::settle_bound(state);
        (0..bound)
          .map_while(|_| crate::vcs_store::homes::attempt_owner(state, hg.repository.bytes).ok())
          .collect()
      });
    let refused = pushed_bytes_to(hg.repository, &bundle).await;
    let (counted, records) = crate::repository::svn_commit::tests::on(|state| {
      let counted = state
        .refusals
        .get(crate::vcs_store::homes::ATTEMPTS_AT_BOUND)
        .copied()
        .unwrap_or(0);
      let records = (0..)
        .map_while(|index| {
          state
            .db
            .partition()
            .repositories()
            .object_record(hg.repository, index)
        })
        .count();
      (counted, records)
    });
    for owner in &held {
      crate::vcs_store::homes::attempt_ended(owner);
    }
    let accepted = pushed_bytes_to(hg.repository, &bundle).await;
    let words = match &refused {
      Outcome::Refused(reply) => encoded(reply),
      other => panic!("the push past the bound was not refused: {other:?}"),
    };
    assert!(
      words
        .windows(super::PUSHES_AT_BOUND.len())
        .any(|at| at == super::PUSHES_AT_BOUND),
      "{}",
      String::from_utf8_lossy(&words)
    );
    assert!(counted > 0, "the refusal counted");
    assert_eq!(records, 0, "nothing of the refused push recorded");
    assert!(matches!(accepted, Outcome::Accepted(_)), "{accepted:?}");
  });
}

/// Ruling R, its first piece's counter (main's order of 2026-11-26: a segment's bytes by section, read from the status
/// report). Do: on a stored shard push three changesets, each adding a file. Expect: the push accepted and its segments'
/// landed bytes counted by section: the `Payload` bytes exactly the bytes its deltas' chunks took
/// (`vcs.hg.segment_compress_stored_bytes`, counted as the chunks were made), and the `Record` and `Texts` bytes moved.
/// Red before: nothing counted a landed segment's sections.
#[test]
fn a_pushs_landed_segments_are_counted_by_section() {
  crate::test_store::run_on_stored_shard(|| async move {
    let hg = Hg::made("sections").await;
    let made = history_of(&[
      ("base", "a", b"alpha\n", None, "default"),
      ("second", "b", b"beta\n", Some(0), "default"),
      ("third", "c", b"gamma\n", Some(1), "default"),
    ]);
    let outcome = pushed_bytes_to(
      hg.repository,
      &crate::vcs_http::daemon_edge_tests::history_bundle(&made, &[0, 1, 2]),
    )
    .await;
    assert!(matches!(outcome, Outcome::Accepted(_)), "{outcome:?}");
    let counted = crate::repository::svn_commit::tests::on(|state| {
      let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
      (
        count(crate::repository::hg_run::LANDED_RECORD_BYTES),
        count(crate::repository::hg_run::LANDED_PAYLOAD_BYTES),
        count(crate::repository::hg_run::LANDED_TEXTS_BYTES),
        count(super::COMPRESS_STORED_BYTES),
      )
    });
    let (record, payload, texts, chunked) = counted;
    assert_eq!(payload, chunked, "the payload is its chunks: {counted:?}");
    assert!(
      record > 0 && payload > 0 && texts > 0,
      "each section counted: {counted:?}"
    );
  });
}

/// Shape: the files [`a_push_of_deltas_over_bases_a_push_before_let_go_brings_each_base_back`] pushes and then changes.
const DELTA_FILES: usize = 8;

/// A-767 C1, the delta fixture's use ([`edited`]): most real pushes carry a file changed as a delta over the revision a
/// push before landed. Do: push [`DELTA_FILES`] files of a window each (their texts let go once their segments are
/// durable), then a push changing each by a line, sent as deltas over those revisions. Expect both pushes accepted and
/// every base brought back from the node's store (`vcs.hg.push_base_store_reads`).
#[test]
fn a_push_of_deltas_over_bases_a_push_before_let_go_brings_each_base_back() {
  let (added, changed, brought) = crate::test_store::run_on_stored_shard(|| async move {
    let hg = Hg::made("deltas").await;
    let window =
      crate::repository::svn_commit::tests::on(|state| state.store.content.chunk_bytes());
    let text = |file: usize, changed: bool| -> Vec<u8> {
      let mut text = Vec::new();
      let mut line = 0usize;
      while text.len() < window {
        let edit = if changed && line == 0 { " changed" } else { "" };
        text.extend_from_slice(format!("file {file} line {line}{edit}\n").as_bytes());
        line += 1;
      }
      text
    };
    let commits: Vec<Commit> = (0..DELTA_FILES)
      .map(|at| -> Commit {
        let path: &'static str = Box::leak(format!("file-{at}").into_boxed_str());
        let bytes: &'static [u8] = Box::leak(text(at, false).into_boxed_slice());
        ("add", path, bytes, at.checked_sub(1), "default")
      })
      .collect();
    let mut made = history_of(&commits);
    let first: Vec<usize> = (0..DELTA_FILES).collect();
    let added = pushed_bytes_to(
      hg.repository,
      &crate::vcs_http::daemon_edge_tests::history_bundle(&made, &first),
    )
    .await;
    for at in 0..DELTA_FILES {
      let parent = made.len() - 1;
      let next = edited(
        &made,
        parent,
        (&format!("file-{at}"), &text(at, true), &text(at, false)),
        "change",
      );
      made.push(next);
    }
    let second: Vec<usize> = (DELTA_FILES..2 * DELTA_FILES).collect();
    let changed = pushed_bytes_to(
      hg.repository,
      &crate::vcs_http::daemon_edge_tests::history_bundle(&made, &second),
    )
    .await;
    let brought = crate::repository::svn_commit::tests::on(|state| {
      state
        .refusals
        .get(super::BASE_STORE_READS)
        .copied()
        .unwrap_or(0)
    });
    (added, changed, brought)
  });
  assert!(
    matches!(added, Outcome::Accepted(_)),
    "the first push: {added:?}"
  );
  assert!(
    matches!(changed, Outcome::Accepted(_)),
    "the second push: {changed:?}"
  );
  assert_eq!(
    brought,
    u64::try_from(DELTA_FILES).unwrap(),
    "every base brought back from the node's store"
  );
}

/// Bookmark `mark` pushed to repository `id` at `node` alone (a `bookmarks` part, as `hg push -B` sends one for a
/// changeset the server holds): the push's answer.
pub(crate) async fn pushed_bookmark(id: RepositoryId, mark: &[u8], node: Node) -> Outcome {
  let unbundle = Unbundle {
    parts: vec![taken(
      0,
      Asks::Bookmarks(vec![BookmarkAt {
        name: mark.to_vec(),
        node: Some(node),
      }]),
    )],
  };
  pushed_bytes_to(id, &bundled(&unbundle)).await
}

/// Mercurial repository `name` made on `daemon`'s first shard and `unbundle` pushed to it ([`pushed`]), from a task
/// there, accepted: the repository.
fn made_and_pushed_on(daemon: &crate::Daemon, name: &'static str, unbundle: Unbundle) -> Hg {
  let (hg, outcome) = crate::test_store::run_on_first(
    daemon,
    move || async move {
      let hg = Hg::made(name).await;
      let outcome = pushed(&hg, &unbundle).await;
      (hg, outcome)
    },
    NAMED_PATIENCE,
  );
  assert!(
    matches!(outcome, Outcome::Accepted(_)),
    "the push was refused: {outcome:?}"
  );
  hg
}

/// Mercurial repository `name` made on `daemon`'s first shard, not publishing ([`Hg::made_non_publishing`]), and
/// `unbundle` pushed to it as a client pushes it ([`pushed`]), from a task there, every store wait awaited, accepted:
/// the repository's id. For another module's daemon test that needs a history landed draft before its own steps.
pub(crate) fn made_non_publishing_and_pushed_on(
  daemon: &crate::Daemon,
  name: &'static str,
  unbundle: Unbundle,
) -> RepositoryId {
  let (hg, outcome) = crate::test_store::run_on_first(
    daemon,
    move || async move {
      let hg = Hg::made_non_publishing(name).await;
      let outcome = pushed(&hg, &unbundle).await;
      (hg, outcome)
    },
    NAMED_PATIENCE,
  );
  assert!(
    matches!(outcome, Outcome::Accepted(_)),
    "the push was refused: {outcome:?}"
  );
  hg.repository
}

/// Mercurial repository `name` made on `daemon`'s first shard from a task there (`test_store::created`).
fn made_on(daemon: &crate::Daemon, name: &'static str) -> Hg {
  crate::test_store::run_on_first(
    daemon,
    move || async move { Hg::made(name).await },
    NAMED_PATIENCE,
  )
}

/// `bundle`, a bundle2 as a client sends it, pushed to `hg` from a task on `daemon`'s first shard ([`pushed_bytes_to`]),
/// accepted.
fn pushed_bundle_on(daemon: &crate::Daemon, hg: &Hg, bundle: Vec<u8>) {
  let repository = hg.repository;
  let outcome = crate::test_store::run_on_first(
    daemon,
    move || async move { pushed_bytes_to(repository, &bundle).await },
    NAMED_PATIENCE,
  );
  assert!(
    matches!(outcome, Outcome::Accepted(_)),
    "the push was refused: {outcome:?}"
  );
}

/// `unbundle` pushed to `hg` ([`pushed`]) from a task on `daemon`'s first shard, accepted.
fn pushed_unbundle_on(daemon: &crate::Daemon, hg: Hg, unbundle: Unbundle) {
  let outcome = crate::test_store::run_on_first(
    daemon,
    move || async move { pushed(&hg, &unbundle).await },
    NAMED_PATIENCE,
  );
  assert!(
    matches!(outcome, Outcome::Accepted(_)),
    "the push was refused: {outcome:?}"
  );
}

/// Shape: how long a race history waits for a push it spawned to reach its held landing or to answer.
const RACE_PATIENCE_NS: u64 = 60_000_000_000;

/// `bundle` pushed to `hg` from a task of its own on this shard ([`pushed_bytes`]): its answer arrives on the receiver.
fn spawned_push(hg: Hg, bundle: Vec<u8>) -> std::sync::mpsc::Receiver<Outcome> {
  let (sent, answer) = std::sync::mpsc::sync_channel(1);
  let task = slates_rt::futures::spawn(async move {
    let _ = sent.send(pushed_bytes(&hg, &bundle).await);
  })
  .expect("the push's task");
  slates_rt::futures::detach(task).expect("detached");
  answer
}

/// The answer `answer` brings, waited for a turn at a time within [`RACE_PATIENCE_NS`].
async fn answered(answer: &std::sync::mpsc::Receiver<Outcome>) -> Outcome {
  let deadline = slates_rt::futures::now_ns().saturating_add(RACE_PATIENCE_NS);
  loop {
    if let Ok(outcome) = answer.try_recv() {
      return outcome;
    }
    assert!(
      slates_rt::futures::now_ns() < deadline,
      "the push never answered"
    );
    slates_rt::futures::yield_now().await;
  }
}

/// Waits a turn at a time, within [`RACE_PATIENCE_NS`], until a push holds at its landing (`hg_push::landing_held`).
async fn until_held() {
  let deadline = slates_rt::futures::now_ns().saturating_add(RACE_PATIENCE_NS);
  while !super::landing_held() {
    assert!(
      slates_rt::futures::now_ns() < deadline,
      "no push reached its landing"
    );
    slates_rt::futures::yield_now().await;
  }
}

/// [`pushed_bytes`] from a task on `daemon`'s first shard, accepted.
fn pushed_on(daemon: &crate::Daemon, hg: Hg, bundle: &'static [u8]) {
  let outcome = crate::test_store::run_on_first(
    daemon,
    move || async move { pushed_bytes(&hg, bundle).await },
    NAMED_PATIENCE,
  );
  assert!(matches!(outcome, Outcome::Accepted(_)), "{outcome:?}");
}

/// [`rebuild`] through the daemon's driver ([`pushed`]): the fixtures' history, accepted.
async fn rebuilt(hg: &Hg, (public, mark): (&[usize], usize)) -> Vec<Made> {
  let (made, unbundle) = rebuilding((public, mark));
  let outcome = pushed(hg, &unbundle).await;
  assert!(
    matches!(outcome, Outcome::Accepted(_)),
    "the rebuild was refused: {outcome:?}"
  );
  made
}

/// Mercurial repository `name` made on `daemon`'s first shard and the fixtures' history pushed to it
/// ([`rebuilt`]), from a task there: the repository and the history.
fn rebuilt_on(
  daemon: &crate::Daemon,
  name: &'static str,
  (public, mark): (&'static [usize], usize),
) -> (Hg, Vec<Made>) {
  crate::test_store::run_on_first(
    daemon,
    move || async move {
      let hg = Hg::made(name).await;
      let made = rebuilt(&hg, (public, mark)).await;
      (hg, made)
    },
    NAMED_PATIENCE,
  )
}

/// A line's head as the server reads it (`hg_made::head_of`): its root's attribute, or the head the push a new line owes
/// sets (P2), read without making it.
fn head(state: &ShardState, green: DbVolumeId) -> Option<Node> {
  crate::vcs_store::hg_made::head_of(state, green)
}

/// A green's file at its head.
fn file(state: &ShardState, green: DbVolumeId, path: &str) -> Option<Vec<u8>> {
  crate::vcs_store::named_objects::read_file(state, green, path)
}

/// [`rebuild`]'s push: the fixtures' history and the unbundle that makes it.
fn rebuilding((public, mark): (&[usize], usize)) -> (Vec<Made>, Unbundle) {
  let made = history();
  let heads = public
    .iter()
    .map(|at| PhaseHead {
      phase: Phase::Public,
      node: made[*at].node,
    })
    .collect();
  let unbundle = Unbundle {
    parts: vec![
      taken(0, Asks::Changegroup(changegroup(&made, &[0, 1]))),
      taken(1, Asks::PhaseHeads(heads)),
      taken(
        2,
        Asks::Bookmarks(vec![BookmarkAt {
          name: b"main".to_vec(),
          node: Some(made[mark].node),
        }]),
      ),
    ],
  };
  (made, unbundle)
}

/// The rebuilt repository against 7.2's: every node 7.2's, `default`'s first line at `second`, and the index holding both
/// changesets ([`assert_rebuilt_awaited`] reads its files).
fn assert_rebuilt(state: &ShardState, hg: &Hg, made: &[Made]) {
  assert_eq!(
    hex(&made[0].node),
    "ad120869acf0c6c266f1293ca5da567d8b382f1d"
  );
  assert_eq!(
    hex(&made[1].node),
    "59d5dc23f8786c06d0fae53e625be1cdd640a783"
  );
  assert_eq!(
    hex(&made[1].manifest.0),
    "a539ce0c1a22b0ecf34498f9f5ce8ea56df9ecb7"
  );
  assert_eq!(
    hex(&made[2].node),
    "f2563910228049a7bcbc2f7ea79337803edcbcaa"
  );
  assert_eq!(hg.bound(state, &line_name(b"default", 0)), Some(hg.root));
  assert_eq!(head(state, hg.root), Some(made[1].node));
  assert!(hg.holds(state, &made[0].node) && hg.holds(state, &made[1].node));
}

/// [`assert_rebuilt`] from a task on the shard, and the root's `b` read through its name as a mount reads it
/// (`named_objects::read_file_brought`): its text let go once its push landed, as production lets one go.
async fn assert_rebuilt_awaited(hg: &Hg, made: &[Made]) {
  crate::repository::svn_commit::tests::on(|state| assert_rebuilt(state, hg, made));
  let read = crate::vcs_store::named_objects::read_file_brought(hg.root, "b").await;
  assert_eq!(read.as_deref(), Some(&b"b\n"[..]));
}

/// A-887 (main 01a20182's order of 2026-11-23 on the greens' 56 MB: the 57k push's `Green::make_mapped` bytes, live at
/// its end). Do: rebuild the fixtures' repository as one push to its empty first line, then look at every file of its
/// root green's head. Expect: each file whose bytes the repository's content store holds whole (by their identity) held
/// by that name (`Content::Named`), none of them as bytes, and some such files (non-vacuity). Failing first: every one
/// held as bytes, the green's second copy of what the store holds.
#[test]
fn a_pushed_file_the_content_store_holds_whole_is_held_by_its_name() {
  crate::test_store::run_on_stored_shard(|| async move {
    let hg = Hg::made_non_publishing("named").await;
    let _ = rebuilt(&hg, (&[1], 1)).await;
    crate::repository::svn_commit::tests::on(|state| {
      let content = state.vcs_stores.content().unwrap();
      let engine = state.greens.get(&hg.root).unwrap();
      let (mut named, mut as_bytes) = (0usize, Vec::new());
      for (path, held) in engine.files() {
        match held {
          slates_merge::engine::Content::Named(_) => named += 1,
          slates_merge::engine::Content::Bytes(bytes) => {
            if content.contains(&content.object_id(bytes)) {
              as_bytes.push(path);
            }
          }
        }
      }
      assert!(
        named + as_bytes.len() > 0,
        "the push's files are in the content store (non-vacuity)"
      );
      assert!(
        as_bytes.is_empty(),
        "held as bytes though the content store holds them whole: {as_bytes:?} ({named} named)"
      );
    });
  });
}

/// A-887 (main 01a20182's ruling (a), its red for a mount's read). Do: on a store-backed daemon, rebuild the fixtures'
/// repository as one push to its empty first line; check its root green holds file `b` by its object's name, that
/// object let go from the content store, as a push's texts are once kept; then read `b` through its name on the shard,
/// as a mount's read does (`named_objects::read_file_brought`). Expect: `b`'s bytes, `b\n`, its windows brought back by
/// the revision the green's changeset names for `b` (`hg_named`, main's ruling (B) of 2026-11-24). Failing first: none,
/// the read-through finding no object of that identity on the node's store (a Mercurial file revision's bytes lie there
/// as a delta, by its text's name).
#[test]
fn a_named_pushed_file_let_go_is_read_back_through_its_name() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let (named_away, served) = crate::test_store::run_on_first(
    &daemon,
    || async move {
      let hg = Hg::made("named-read").await;
      let _ = rebuilt(&hg, (&[1], 1)).await;
      let named_away = crate::state::with_state(|state| named_away_at(state, hg.root, "b"));
      let served = crate::vcs_store::named_objects::read_file_brought(hg.root, "b").await;
      (named_away.flatten(), served)
    },
    NAMED_PATIENCE,
  );
  daemon.stop();
  assert_eq!(
    named_away,
    Some(true),
    "`b` held by its name, its object let go"
  );
  assert_eq!(
    served.as_deref(),
    Some(&b"b\n"[..]),
    "read back through its name"
  );
}

/// Whether green `green` holds `path` by its object's name with that object let go of the content store; none where it
/// holds no such file.
fn named_away_at(state: &ShardState, green: DbVolumeId, path: &str) -> Option<bool> {
  let content = state.vcs_stores.content()?;
  state
    .greens
    .get(&green)?
    .content(path)
    .map(|held| match held {
      slates_merge::engine::Content::Named(identity) => {
        content.is_away(&slates_vcs::ContentId(identity.hash))
      }
      slates_merge::engine::Content::Bytes(_) => false,
    })
}

/// The reply recorded for request `id` of `origin`, waited for a step at a time within [`NAMED_PATIENCE`]. A parked
/// request whose bring-back was refused is answered unrecorded (`verbs::park_on_away`), so the wait fails at once on
/// one (`verbs.bring_back_refused`).
async fn recorded_answer(origin: u64, id: slates_wire::request::RequestId) -> ReplyBody {
  use crate::repository::svn_commit::tests::on;
  let deadline = slates_rt::futures::now_ns()
    .saturating_add(u64::try_from(NAMED_PATIENCE.as_nanos()).unwrap_or(u64::MAX));
  loop {
    let seen = on(|state| {
      state
        .db
        .partition()
        .completion(origin, id.client, id.sequence)
    });
    if let slates_wire::request::Seen::Completed(bytes) = seen {
      return <ReplyBody as slates_wire::Wire>::from_bytes(&bytes).expect("a reply");
    }
    let refused = on(|state| {
      state
        .refusals
        .get("verbs.bring_back_refused")
        .copied()
        .unwrap_or(0)
    });
    assert_eq!(refused, 0, "request {id:?}'s bring-back was refused");
    assert!(
      slates_rt::futures::now_ns() < deadline,
      "request {id:?} never answered"
    );
    slates_rt::futures::yield_now().await;
  }
}

/// Shape: how long a named-file test's history may run on its shard.
const NAMED_PATIENCE: std::time::Duration = std::time::Duration::from_secs(120);

/// Over a work on green `green`, `x` inserted at offset 1 of `b`, then the work submitted as a client's recorded request
/// (A-887's in-place edit of a named file): the submit's answer, and how many requests parked on a let-go window meanwhile
/// (`verbs.parked_on_away`), and the work.
async fn edited_named(green: DbVolumeId) -> (ReplyBody, u64, slates_ipc::protocol::VolumeId) {
  edited_named_as(green, ("edit-named", 1)).await
}

/// [`edited_named`] by a work named `name`, its submit request `sequence` of client 7.
async fn edited_named_as(
  green: DbVolumeId,
  (name, sequence): (&str, u32),
) -> (ReplyBody, u64, slates_ipc::protocol::VolumeId) {
  use crate::repository::svn_commit::tests::on;
  let parked = || {
    on(|state| {
      state
        .refusals
        .get("verbs.parked_on_away")
        .copied()
        .unwrap_or(0)
    })
  };
  let made = on(|state| {
    crate::vcs_store::paths::tests::ask(
      state,
      RequestBody::CreateWork {
        green: slates_ipc::protocol::VolumeId { bytes: green.bytes },
        name: name.to_owned(),
      },
    )
  });
  let ReplyBody::WorkCreated { id: work, .. } = made else {
    panic!("no work: {made:?}")
  };
  let edited = on(|state| {
    crate::vcs_store::paths::tests::ask(
      state,
      RequestBody::Edit {
        work,
        path: "b".to_owned(),
        at: 1,
        delete_len: 0,
        bytes: b"x".to_vec(),
      },
    )
  });
  assert!(!matches!(edited, ReplyBody::Refused { .. }), "{edited:?}");
  let before = parked();
  let submit = slates_wire::request::RequestId {
    client: 7,
    sequence,
  };
  let _ = on(|state| {
    crate::verbs::run_recorded_for_test(
      state,
      (7, submit),
      &owner(),
      crate::identities::authored(work, "edit a named file"),
    )
  });
  let submitted = recorded_answer(7, submit).await;
  (submitted, parked().saturating_sub(before), work)
}

/// A-887's owed gap (main 01a20182's order of 2026-11-24 04:40: a takeover's re-adoption of a Mercurial green brings back
/// the named bases its replay reads, by the planner a recovery runs). Do: on a store-backed daemon, rebuild the fixtures'
/// repository as one push, its root green holding `b` by its object's name; edit `b` in place over a work and submit it
/// (`edited_named`); let `b`'s base go again and leave the green as a restart leaves an adopted one (its engine gone,
/// awaiting its re-adoption through version 0, its repository's lineage gone with its every member, as a boot leaves it),
/// as `a_readopted_green_brings_back_the_texts_its_checkpoint_names_first`
/// leaves a Subversion one; re-adopt it over a fresh engine (`green_adopt::readopt_with`); then read `b` through its name
/// and edit it again over a second work. Expect: re-adopted, the base brought back by the planner
/// (`vcs.hg.named_recovery_brought_back` 1); `b` `bx\n`; the second edit landed, `b` `bxx\n`. Failing first: not
/// re-adopted, the replay of the edit fencing the green `ContentMissing`, the splice's base unread (`readopt_with` ran
/// Subversion's pre-pass alone). Failing second (main's order of 2026-11-24 05:51): the second edit refused `NotHead`,
/// its changeset not made (since 946484875).
#[test]
fn a_readopted_green_brings_back_the_named_base_its_chain_splices_first() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let (hg, _) = rebuilt_on(&daemon, "named-readopt", (&[1], 1));
  let (green, base, repository) = crate::daemon::observe_first(&daemon, move |state| {
    let base = match state.greens.get(&hg.root).unwrap().content("b") {
      Some(slates_merge::engine::Content::Named(identity)) => identity.hash,
      other => panic!("`b` not named: {other:?}"),
    };
    (hg.root, base, hg.repository)
  });
  let (submitted, _, _) = crate::test_store::run_on_first(
    &daemon,
    move || async move { edited_named(green).await },
    NAMED_PATIENCE,
  );
  assert!(
    !matches!(submitted, ReplyBody::Refused { .. }),
    "{submitted:?}"
  );
  crate::daemon::observe_first(&daemon, move |state| {
    crate::vcs_store::name_holds::let_go_landed_texts(state, &[base]);
    assert!(
      state
        .vcs_stores
        .content()
        .is_some_and(|content| !content.holds_whole(&slates_vcs::ContentId(base))),
      "the base let go again"
    );
    // As a boot leaves the repository whose root awaits its re-adoption: no lineage, since each member is rebuilt over
    // the one it was made from, and one made from the root is fenced (`verbs::rebuild_member_sliced`).
    retire_lineage(state, repository);
    assert!(!state.greens.has_lineage(repository), "no lineage left");
    state.greens.remove(&green);
    state.merge.awaiting_adoption.insert(
      green,
      crate::green_adopt::AwaitingAdoption {
        through: 0,
        identity: None,
        replay: None,
      },
    );
  });
  let (readopted, brought, read, edited, after) = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      let shard = crate::state::with_state(|state| state.shard).unwrap();
      let readopted =
        crate::green_adopt::readopt_with(shard, shard, green, slates_merge::engine::Green::new())
          .await;
      let brought = crate::repository::svn_commit::tests::on(|state| {
        state
          .refusals
          .get(crate::vcs_store::hg_named::RECOVERY_BROUGHT_BACK)
          .copied()
          .unwrap_or(0)
      });
      if readopted != Some(true) {
        return (readopted, brought, None, None, None);
      }
      let read = crate::vcs_store::named_objects::read_file_brought(green, "b").await;
      let (edited, _, _) = edited_named_as(green, ("edit-named-again", 2)).await;
      let after = crate::vcs_store::named_objects::read_file_brought(green, "b").await;
      (readopted, brought, read, Some(edited), after)
    },
    NAMED_PATIENCE,
  );
  daemon.stop();
  assert_eq!(readopted, Some(true), "re-adopted");
  assert_eq!(brought, 1, "the splice's base brought back first");
  assert_eq!(read.as_deref(), Some(&b"bx\n"[..]), "the edited file");
  let edited = edited.expect("the second edit submitted");
  assert!(!matches!(edited, ReplyBody::Refused { .. }), "{edited:?}");
  assert_eq!(after.as_deref(), Some(&b"bxx\n"[..]), "edited again");
}

/// Main's ruling of 2026-11-24 on write-path bring-backs (w-hg's sweep: `hg_named::bring_back_named`'s group refused
/// partway left what it had brought out of its let-go). Do: on a store-backed daemon, rebuild the fixtures' repository
/// as one push, its root green holding `b` by its object's name; edit `b` in place over a work; let `b`'s base go; then
/// run the re-adoption's pre-pass (`hg_named::bring_back_named_live`) with the group refused once its base came back (a
/// store that gave it back short), and let go what it returns, as the re-adoption does. Expect the base among what it
/// returns, and not held after the let-go. Red before: nothing returned for the refused group, the base held for good.
#[test]
fn a_named_group_refused_partway_lets_go_what_it_brought_back() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let (hg, _) = rebuilt_on(&daemon, "named-partial", (&[1], 1));
  let (green, base) = crate::daemon::observe_first(&daemon, move |state| {
    let base = match state.greens.get(&hg.root).unwrap().content("b") {
      Some(slates_merge::engine::Content::Named(identity)) => identity.hash,
      other => panic!("`b` not named: {other:?}"),
    };
    (hg.root, base)
  });
  let (submitted, _, _) = crate::test_store::run_on_first(
    &daemon,
    move || async move { edited_named(green).await },
    NAMED_PATIENCE,
  );
  assert!(
    !matches!(submitted, ReplyBody::Refused { .. }),
    "{submitted:?}"
  );
  crate::daemon::observe_first(&daemon, move |state| {
    crate::vcs_store::name_holds::let_go_landed_texts(state, &[base]);
  });
  let (brought, held_after) = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      crate::vcs_store::hg_named::NOT_WHOLE.with(|refuse| refuse.set(true));
      let brought = crate::vcs_store::hg_named::bring_back_named_live(green).await;
      let held_after = crate::repository::svn_commit::tests::on(|state| {
        crate::vcs_store::name_holds::let_go_landed_texts(state, &brought);
        state
          .vcs_stores
          .content()
          .is_some_and(|content| content.holds_whole(&slates_vcs::ContentId(base)))
      });
      (brought, held_after)
    },
    NAMED_PATIENCE,
  );
  daemon.stop();
  assert!(
    brought.contains(&base),
    "the base returned for its let-go: {brought:?}"
  );
  assert!(!held_after, "the base let go again after the refused group");
}

/// Retires every member of `repository`'s lineage, the latest joined first, their engines and arenas released.
fn retire_lineage(state: &mut ShardState, repository: RepositoryId) {
  let members: Vec<DbVolumeId> = state
    .db
    .partition()
    .repositories()
    .members_of(repository)
    .map(|member| member.green)
    .collect();
  for member in members.into_iter().rev() {
    if let Some((lineage, Ok(mut release))) = state.greens.retire(&member) {
      state.greens.release_whole(lineage, &mut release);
    }
  }
}

/// A green re-adopted at its boot's ledger, as a test leaves one (a restart's takeover, A-333): its engine gone and its
/// lineage slot released, awaiting its re-adoption through version 0.
fn awaiting_readoption(state: &mut ShardState, green: DbVolumeId) {
  if let Some((lineage, Ok(mut release))) = state.greens.retire(&green) {
    state.greens.release_whole(lineage, &mut release);
  }
  state.greens.remove(&green);
  state.merge.awaiting_adoption.insert(
    green,
    crate::green_adopt::AwaitingAdoption {
      through: 0,
      identity: None,
      replay: None,
    },
  );
}

/// A re-adoption's branch member (main 01a20182's order of 2026-11-24 08:52, item (1), from w-hg's sweep for 259b0db84):
/// a branch re-adopted while its source stands in the lineage is rebuilt over that source, as a recovery rebuilds one
/// (`verbs::rebuild_member_sliced`), not installed alone over the replica's arenas. Do: on a store-backed daemon,
/// rebuild the fixtures' repository as one push (its root green, and bookmark `main`'s green branched from it); leave
/// `main` awaiting its re-adoption, its root in the lineage; re-adopt `main` over a fresh engine
/// (`green_adopt::readopt_with`); read `b` on it and edit `b` over a work on it. Expect: re-adopted, none installed
/// outside its lineage (`merge.readoption.outside_lineage` 0); `b` `b\n`; the edit landed (its changeset made over the
/// lineage's preview). Failing first: installed alone, counted outside its lineage, the edit refused.
#[test]
fn a_readopted_branch_member_is_rebuilt_over_its_source_and_takes_a_made_commit() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let (hg, _) = rebuilt_on(&daemon, "branch-readopt", (&[1], 1));
  let branch = crate::daemon::observe_first(&daemon, move |state| {
    let branch = hg
      .bound(state, &bookmark_name(b"main"))
      .expect("`main`'s green");
    assert_ne!(branch, hg.root, "a branch of its own");
    awaiting_readoption(state, branch);
    branch
  });
  let (readopted, outside, read, edited) = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      let shard = crate::state::with_state(|state| state.shard).unwrap();
      let readopted =
        crate::green_adopt::readopt_with(shard, shard, branch, slates_merge::engine::Green::new())
          .await;
      let outside = crate::repository::svn_commit::tests::on(|state| {
        state
          .refusals
          .get(crate::verbs::READOPTED_OUTSIDE_LINEAGE)
          .copied()
          .unwrap_or(0)
      });
      if readopted != Some(true) {
        return (readopted, outside, None, None);
      }
      let read = crate::vcs_store::named_objects::read_file_brought(branch, "b").await;
      let (edited, _, _) = edited_named_as(branch, ("edit-branch", 1)).await;
      (readopted, outside, read, Some(edited))
    },
    NAMED_PATIENCE,
  );
  daemon.stop();
  assert_eq!(readopted, Some(true), "re-adopted");
  assert_eq!(outside, 0, "none installed outside its lineage");
  assert_eq!(read.as_deref(), Some(&b"b\n"[..]), "`b` on the branch");
  assert!(
    matches!(&edited, Some(reply) if !matches!(reply, ReplyBody::Refused { .. })),
    "{edited:?}"
  );
}

/// A boot's branch member whose root awaits its re-adoption (main 01a20182's order of 2026-11-24 08:52, item (2), from
/// w-hg's sweep for 259b0db84): it waits for its source rather than being fenced, and is rebuilt over it once the root is
/// re-adopted. Do: on a store-backed daemon, rebuild the fixtures' repository as one push (its root, and bookmark
/// `main`'s green branched from it); leave the root awaiting its re-adoption and `main` as a boot finds it, its engine
/// gone; rebuild `main` from its records as a boot does (`verbs::rebuild_member`); re-adopt the root
/// (`green_adopt::readopt_with`); read `b` on `main`. Expect: `main` not fenced by its rebuild; after the root's
/// re-adoption, `main` served, `b` `b\n`. Failing first: `main` fenced `SourceUnavailable` at its rebuild, its source not
/// yet standing, and never served.
#[test]
fn a_branch_whose_root_awaits_readoption_waits_and_is_rebuilt_over_it() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let (hg, _) = rebuilt_on(&daemon, "branch-waits", (&[1], 1));
  let (root, branch, fenced) = crate::daemon::observe_first(&daemon, move |state| {
    let branch = hg
      .bound(state, &bookmark_name(b"main"))
      .expect("`main`'s green");
    // As a boot finds them: the branch's engine gone first, then the root's, which awaits its re-adoption.
    if let Some((lineage, Ok(mut release))) = state.greens.retire(&branch) {
      state.greens.release_whole(lineage, &mut release);
    }
    state.greens.remove(&branch);
    awaiting_readoption(state, hg.root);
    let record = state.db.partition().volume(branch).cloned().unwrap();
    let _ = crate::verbs::rebuild_member(state, &record);
    let fenced = state.fenced_greens.get(&branch).cloned();
    (hg.root, branch, fenced)
  });
  let (readopted, read) = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      let shard = crate::state::with_state(|state| state.shard).unwrap();
      let readopted =
        crate::green_adopt::readopt_with(shard, shard, root, slates_merge::engine::Green::new())
          .await;
      let read = crate::vcs_store::named_objects::read_file_brought(branch, "b").await;
      (readopted, read)
    },
    NAMED_PATIENCE,
  );
  daemon.stop();
  assert_eq!(fenced, None, "not fenced while its source awaits");
  assert_eq!(readopted, Some(true), "the root re-adopted");
  assert_eq!(read.as_deref(), Some(&b"b\n"[..]), "`main` rebuilt over it");
}

/// A green taken over before its repository is rebuilt (main 01a20182's rulings of 2026-11-24 09:26 and 09:46, item
/// (2)'s second half, from w-hg's sweep for 259b0db84): between a takeover's adoption of a repository's green and the
/// repository's rebuild (`takeover::rebuild_repository`, which joins its members and makes its store), no membership names
/// it a repository's here, its record pending (`ShardState::pending_repositories`). Do: on a store-backed daemon,
/// rebuild the fixtures' repository as one push; leave it awaiting its rebuild, its store and texts gone as a successor
/// holds none (`test_store::awaiting_rebuild`); edit `b` over a work on its root and submit it as a client's recorded
/// request; then rebuild the repository (`test_store::rebuilt_after_takeover`) and send the same request again, as a
/// client resends one answered `Overloaded`. Expect: the first refused `Overloaded`, counted `merge.made.unbuilt`, the
/// root's head unmoved; the rebuild asked the node's changeset store for the texts its content store never knew
/// (`vcs_store.hg_replay_unknown_asked`, A-636 part 2c-2); the resend accepted, a changeset made of it (the root's
/// Mercurial head moved). Failing first: the first submit committed a version with no changeset made of it; then, its
/// store gone, the rebuild refused `Unheld` at the changelog's revision 0 and the resend `ContentUnavailable`.
#[test]
fn a_submit_over_a_green_whose_repository_awaits_its_rebuild_is_refused_until_it_is_rebuilt() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  // Its texts kept resident: the submit's own commit is what is judged here, not a read back of a let-go base.
  crate::test_store::keep_landed(&daemon);
  // The state logs' parts as the partition makes them, kept as they come, as a successor's acceptors hold them: what
  // its rebuild keeps (A-636 part 2c-2).
  crate::daemon::observe_first(&daemon, crate::state_log::keep_for_test);
  let (hg, _) = rebuilt_on(&daemon, "pending-rebuild", (&[1], 1));
  let (root, record, head, node) = crate::daemon::observe_first(&daemon, move |state| {
    let parts = crate::state_log::kept_for_test(state);
    let node = crate::vcs_store::hg_made::head_of(state, hg.root);
    // Its store gone too: a successor holds none, nor any of its texts, until its rebuild makes them from the log.
    let record = crate::test_store::awaiting_rebuild(state, hg.repository, true);
    (
      hg.root,
      (record, parts),
      state.db.partition().green_head(hg.root),
      node,
    )
  });
  let submit = slates_wire::request::RequestId {
    client: 7,
    sequence: 1,
  };
  let (first, unbuilt, after_first) = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      use crate::repository::svn_commit::tests::on;
      let work = edited_work(root, "edit-pending").await;
      let first = on(|state| {
        crate::verbs::run_recorded_for_test(
          state,
          (7, submit),
          &owner(),
          crate::identities::authored(work, "edit a file"),
        )
      });
      let counted = on(|state| {
        state
          .refusals
          .get(crate::made_commit::MADE_UNBUILT)
          .copied()
          .unwrap_or(0)
      });
      let head = on(|state| state.db.partition().green_head(root));
      let repository = record.0.id;
      on(|state| crate::test_store::rebuilt_after_takeover(state, record));
      // Its store made from the log by the shard's own task, a step a turn: the resend comes once it stands, as a
      // client's does after its backoff.
      let deadline = slates_rt::futures::now_ns()
        .saturating_add(u64::try_from(NAMED_PATIENCE.as_nanos()).unwrap_or(u64::MAX));
      while on(|state| state.vcs_stores.rebuilding(repository)) {
        assert!(
          slates_rt::futures::now_ns() < deadline,
          "the store never stood"
        );
        slates_rt::futures::yield_now().await;
      }
      let unknown = on(|state| {
        state
          .refusals
          .get(crate::vcs_store::HG_REPLAY_UNKNOWN_ASKED)
          .copied()
          .unwrap_or(0)
      });
      let _ = on(|state| {
        crate::verbs::run_recorded_for_test(
          state,
          (7, submit),
          &owner(),
          crate::identities::authored(work, "edit a file"),
        )
      });
      let again = recorded_answer(7, submit).await;
      (first, counted, (head, again, unknown))
    },
    NAMED_PATIENCE,
  );
  let (moved, node_after) = crate::daemon::observe_first(&daemon, move |state| {
    (
      state.db.partition().green_head(root),
      crate::vcs_store::hg_made::head_of(state, root),
    )
  });
  daemon.stop();
  assert!(
    matches!(
      first,
      Some(ReplyBody::Refused {
        refusal: slates_ipc::protocol::Refusal::Overloaded { .. }
      })
    ),
    "the first refused Overloaded, retryable: {first:?}"
  );
  assert_eq!(unbuilt, 1, "counted merge.made.unbuilt");
  let (head_after_first, again, unknown) = after_first;
  assert_eq!(head_after_first, head, "nothing committed while it awaited");
  assert!(
    unknown > 0,
    "the rebuild asked for the texts its store never knew"
  );
  assert!(
    !matches!(again, ReplyBody::Refused { .. }),
    "the resend after the rebuild: {again:?}"
  );
  assert!(moved > head, "the resend committed");
  assert_ne!(node_after, node, "a changeset made of it");
}

/// A-636 part 2c-2's let-go (main 01a20182's ruling of 2026-11-24 13:12, w-hg's review note (c)): what a takeover's
/// successor's rebuild brings back from the node's changeset store goes once the rebuild lands, as a landed push's texts
/// go (goal 93, C1 (1) P5), through the same let-go. Do: on a store-backed daemon whose landings let go (no
/// `keep_landed`), rebuild the fixtures' repository as one push; leave it awaiting its rebuild, its store and texts gone
/// (`test_store::awaiting_rebuild`); rebuild it as its successor does (`test_store::rebuilt_after_takeover`) and wait for
/// the store to stand and its let-go to end. Expect: texts asked for identities the store never knew
/// (`vcs_store.hg_replay_unknown_asked`), as many revisions let go again (`vcs_store.hg_brought_back_let_go`), zero
/// file texts and zero non-tip changelog objects held whole after, and only the active open branch-head changelog and
/// manifest delta chain retained within `segment_resident_bytes` (W12-A1a). Failing first: every one the rebuild brought
/// back held, nothing let go.
#[test]
fn a_successors_rebuild_lets_go_the_texts_it_brought_back_once_it_lands() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  crate::daemon::observe_first(&daemon, crate::state_log::keep_for_test);
  let (hg, _) = rebuilt_on(&daemon, "let-go-rebuild", (&[1], 1));
  let record = crate::daemon::observe_first(&daemon, move |state| {
    let parts = crate::state_log::kept_for_test(state);
    (
      crate::test_store::awaiting_rebuild(state, hg.repository, true),
      parts,
    )
  });
  let repository = record.0.id;
  let (unknown, let_go, bytes_let_go, pinned, held) = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      use crate::repository::svn_commit::tests::on;
      let count =
        |name: &'static str| on(move |state| state.refusals.get(name).copied().unwrap_or(0));
      on(|state| crate::test_store::rebuilt_after_takeover(state, record));
      let deadline = slates_rt::futures::now_ns()
        .saturating_add(u64::try_from(NAMED_PATIENCE.as_nanos()).unwrap_or(u64::MAX));
      while on(|state| state.vcs_stores.rebuilding(repository))
        || count(crate::vcs_store::HG_BROUGHT_BACK_LET_GO) == 0
      {
        if slates_rt::futures::now_ns() >= deadline {
          break;
        }
        slates_rt::futures::yield_now().await;
      }
      let held = on(|state| held_whole(state, repository));
      (
        count(crate::vcs_store::HG_REPLAY_UNKNOWN_ASKED),
        count(crate::vcs_store::HG_BROUGHT_BACK_LET_GO),
        count(crate::vcs_store::HG_BROUGHT_BACK_BYTES_LET_GO),
        count(crate::vcs_store::HG_BROUGHT_BACK_PINNED),
        held,
      )
    },
    NAMED_PATIENCE,
  );
  daemon.stop();
  assert!(
    unknown > 0,
    "the rebuild asked for texts its store never knew"
  );
  assert_eq!(let_go, unknown, "every revision it brought back let go");
  assert!(
    bytes_let_go > 0,
    "non-tip changelog and file texts brought back must free bytes"
  );
  assert_eq!(pinned, 0, "zero brought-back windows leaked pinned");
  assert!(
    held.iter().all(|(path, _)| {
      path.as_slice() == slates_hg::push::intake::CHANGELOG_PATH
        || path.as_slice() == slates_hg::push::intake::MANIFEST_PATH
    }),
    "zero file texts may stay held whole: {held:?}"
  );
  assert!(
    !held.contains(&(slates_hg::push::intake::CHANGELOG_PATH.to_vec(), 0)),
    "non-tip changelog rev 0 must be evicted: {held:?}"
  );
  assert_eq!(
    held,
    vec![
      (slates_hg::push::intake::CHANGELOG_PATH.to_vec(), 1),
      (slates_hg::push::intake::MANIFEST_PATH.to_vec(), 0),
      (slates_hg::push::intake::MANIFEST_PATH.to_vec(), 1),
    ],
    "only active open head changelog and manifest delta chain remain resident (W12-A1a)"
  );
}

/// Every replay lets go what it brought back (main 01a20182's ruling of 2026-11-24 13:22): a restart's, which asks the
/// node's changeset store for the texts its predecessor let go once landed (goal 93, C1 (1) P5), as a successor's asks
/// for those it never knew. Do: on a daemon over a segment and a store whose landings let go, rebuild the fixtures'
/// repository as one push and wait until its non-tip changelog and file texts are let go, then publish the shard's
/// image; stop the daemon and the store's owner, start both again over the same segment and store, and wait for the
/// recovery's let-go to end. Expect: the replay asked for texts (`vcs_store.hg_replay_texts_asked` and
/// `vcs_store.hg_replay_unknown_asked`), as many revisions let go again (`vcs_store.hg_brought_back_let_go`), bytes
/// freed (`vcs_store.hg_brought_back_bytes_let_go > 0`), zero pinned (`vcs_store.hg_brought_back_pinned == 0`), and
/// only the active open head changelog (`rev 1`) and manifest chain (`rev 0, 1`) remaining resident (`W12-A1a`).
/// Failing first: every text the replay brought back held, nothing let go.
#[test]
fn a_restarts_replay_lets_go_the_texts_it_brought_back() {
  use crate::repository::store_tests::{anchor_of, daemon_over};
  let instance = format!("vcs-store-hg-let-go-{}", std::process::id());
  let mut store = crate::test_store::TestStore::start("hg-let-go-restart");
  let anchor = anchor_of(&instance);
  let daemon = daemon_over(&instance, (&anchor.0, &anchor.1), &store);
  daemon.bootstrap(true).unwrap();
  let (hg, _) = rebuilt_on(&daemon, "let-go-restart", (&[1], 1));
  let repository = hg.repository;
  let non_tip_or_file_held = |daemon: &crate::Daemon| {
    crate::daemon::observe_first(daemon, move |state| {
      held_whole(state, repository)
        .into_iter()
        .filter(|(path, rev)| {
          (path.as_slice() == slates_hg::push::intake::CHANGELOG_PATH && *rev == 0)
            || (path.as_slice() != slates_hg::push::intake::CHANGELOG_PATH
              && path.as_slice() != slates_hg::push::intake::MANIFEST_PATH)
        })
        .count()
    })
  };
  let began = std::time::Instant::now();
  while non_tip_or_file_held(&daemon) > 0 {
    assert!(
      began.elapsed() < NAMED_PATIENCE,
      "the push's non-tip changelog and file texts never let go"
    );
  }
  // The let-go carried by the shard's image, so the restart finds the texts away, as a period's publication leaves them.
  crate::daemon::observe_first(&daemon, |state| {
    crate::verbs::publish_shard(state).unwrap();
  });
  daemon.stop();
  store.restart_owner();
  let daemon = daemon_over(&instance, (&anchor.0, &anchor.1), &store);
  let count = |daemon: &crate::Daemon, name: &'static str| {
    crate::daemon::observe_first(daemon, move |state| {
      state.refusals.get(name).copied().unwrap_or(0)
    })
  };
  let began = std::time::Instant::now();
  while count(&daemon, crate::vcs_store::HG_BROUGHT_BACK_LET_GO) == 0
    && began.elapsed() < NAMED_PATIENCE
  {}
  let asked = count(&daemon, crate::vcs_store::HG_REPLAY_TEXTS_ASKED)
    + count(&daemon, crate::vcs_store::HG_REPLAY_UNKNOWN_ASKED);
  let let_go = count(&daemon, crate::vcs_store::HG_BROUGHT_BACK_LET_GO);
  let bytes_let_go = count(&daemon, crate::vcs_store::HG_BROUGHT_BACK_BYTES_LET_GO);
  let pinned = count(&daemon, crate::vcs_store::HG_BROUGHT_BACK_PINNED);
  let held = crate::daemon::observe_first(&daemon, move |state| held_whole(state, repository));
  daemon.stop();
  assert!(asked > 0, "the replay asked for the texts let go");
  assert_eq!(let_go, asked, "every revision it brought back let go");
  assert!(
    bytes_let_go > 0,
    "non-tip changelog and file texts brought back on restart must free bytes"
  );
  assert_eq!(pinned, 0, "zero brought-back windows leaked pinned");
  assert_eq!(
    held,
    vec![
      (slates_hg::push::intake::CHANGELOG_PATH.to_vec(), 1),
      (slates_hg::push::intake::MANIFEST_PATH.to_vec(), 0),
      (slates_hg::push::intake::MANIFEST_PATH.to_vec(), 1),
    ],
    "only active open head changelog and manifest delta chain remain resident after restart (W12-A1a)"
  );
}

/// Repository `repository`'s changelog, manifest and file objects its content store holds whole, the empty window aside
/// (never let go): each by its log's path and number.
fn held_whole(state: &mut ShardState, repository: RepositoryId) -> Vec<(Vec<u8>, u32)> {
  use slates_hg::push::intake::{CHANGELOG_PATH, MANIFEST_PATH};
  let lent = crate::vcs_store::Lent::new(&mut state.store, &mut state.vcs_stores);
  let (content, store) = lent.stores.mercurial(repository).expect("the store");
  let content: &slates_vcs::ContentStore = content;
  let index = &store.index;
  let whole = |id: &slates_vcs::ContentId| {
    content.len_of(id).is_some_and(|len| len > 0) && content.holds_whole(id)
  };
  let mut held = Vec::new();
  for rev in 0..index.len(content, Log::Changelog) {
    if index
      .changeset(content, rev)
      .is_some_and(|row| whole(&row.text))
    {
      held.push((CHANGELOG_PATH.to_vec(), rev));
    }
  }
  let paths: Vec<Vec<u8>> = index.file_logs(content).map(<[u8]>::to_vec).collect();
  let logs = std::iter::once((MANIFEST_PATH.to_vec(), Log::Manifest))
    .chain(paths.iter().map(|path| (path.clone(), Log::File(path))));
  for (path, log) in logs {
    for rev in 0..index.len(content, log) {
      let row = index.revision(content, log, rev);
      if row.is_some_and(|row| whole(&row.bytes) || row.block.as_ref().is_some_and(whole)) {
        held.push((path.clone(), rev));
      }
    }
  }
  held
}

/// A work over green `green` named `name`, `x` inserted at offset 1 of `b`: the work.
async fn edited_work(green: DbVolumeId, name: &str) -> slates_ipc::protocol::VolumeId {
  use crate::repository::svn_commit::tests::on;
  let made = on(|state| {
    crate::vcs_store::paths::tests::ask(
      state,
      RequestBody::CreateWork {
        green: slates_ipc::protocol::VolumeId { bytes: green.bytes },
        name: name.to_owned(),
      },
    )
  });
  let ReplyBody::WorkCreated { id: work, .. } = made else {
    panic!("no work: {made:?}")
  };
  let edited = on(|state| {
    crate::vcs_store::paths::tests::ask(
      state,
      RequestBody::Edit {
        work,
        path: "b".to_owned(),
        at: 1,
        delete_len: 0,
        bytes: b"x".to_vec(),
      },
    )
  });
  assert!(!matches!(edited, ReplyBody::Refused { .. }), "{edited:?}");
  work
}

/// A daemon over `instance`'s segment and `store`, the anchor's, with a Mercurial repository rebuilt from the fixtures by
/// one push to its empty first line: the daemon and the repository's root green.
fn named_restart_daemon(
  instance: &str,
  anchor: &(slates_anchor::AnchorSegment, slates_ipc::HeldRendezvous),
  store: &crate::test_store::TestStore,
) -> (crate::Daemon, DbVolumeId) {
  let daemon = crate::repository::store_tests::daemon_over(instance, (&anchor.0, &anchor.1), store);
  daemon.bootstrap(true).unwrap();
  let (hg, _) = rebuilt_on(&daemon, "named-restart", (&[1], 1));
  (daemon, hg.root)
}

/// A-923 (main's rulings of 2026-11-25: an image written before the aways carried their let-go numbers is migrated at
/// its restore, since a refused away loses a Mercurial named file, brought back by its bytes). Do: on a daemon over a
/// segment and a store, rebuild the fixtures' repository as one push, its root green holding `b` by its object's name and
/// that object let go; write the image's Aways family in the form before A-923 and publish; stop the daemon and the
/// store's owner, start both again over the same segment and store; read every file the green names through its name.
/// Expect: aways written in the old form, every one taken back numbered (`vcs_store::AWAYS_RENUMBERED`), and every
/// named file read back as the push held it, `b` `b\n`. Red with the old form refused: `b` unread, its windows absent.
#[test]
fn a_restart_on_an_image_written_before_a923_reads_every_named_pushed_file() {
  let instance = format!("vcs-store-hg-a923-{}", std::process::id());
  let mut store = crate::test_store::TestStore::start("hg-a923");
  let anchor = crate::repository::store_tests::anchor_of(&instance);
  let (daemon, green) = named_restart_daemon(&instance, &anchor, &store);
  let (old, named) = crate::daemon::observe_first(&daemon, move |state| {
    let named: Vec<String> = state
      .greens
      .get(&green)
      .map(|engine| {
        engine
          .files()
          .filter(|(_, content)| matches!(content, slates_merge::engine::Content::Named(_)))
          .map(|(path, _)| path)
          .collect()
      })
      .unwrap_or_default();
    (crate::content_holder::write_aways_before_a923(state), named)
  });
  daemon.publish_every_shard().unwrap();
  daemon.stop();
  store.restart_owner();
  let daemon =
    crate::repository::store_tests::daemon_over(&instance, (&anchor.0, &anchor.1), &store);
  let renumbered = crate::daemon::observe_first(&daemon, |state| {
    state
      .refusals
      .get(crate::vcs_store::AWAYS_RENUMBERED)
      .copied()
      .unwrap_or(0)
  });
  let paths = named.clone();
  let files = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      let mut files = Vec::new();
      for path in &paths {
        files.push(crate::vcs_store::named_objects::read_file_brought(green, path).await);
      }
      files
    },
    NAMED_PATIENCE,
  );
  daemon.stop();
  println!("a923 hg: {old} aways in the old form, {renumbered} renumbered, named {named:?}");
  assert!(old > 0, "the image held windows let go");
  assert!(named.iter().any(|path| path == "b"), "`b` named: {named:?}");
  for (path, file) in named.iter().zip(&files) {
    assert!(file.is_some(), "`{path}` read back through its name");
  }
  let b = named
    .iter()
    .position(|path| path == "b")
    .and_then(|at| files[at].clone());
  assert_eq!(b.as_deref(), Some(&b"b\n"[..]), "`b` as the push held it");
  assert_eq!(renumbered, old as u64, "every old away taken back numbered");
}

/// A-887 (main 01a20182's ruling of 2026-11-24 02:17, A-760's replay: a run its apply names whole is never read). Do: on
/// a daemon over a segment and a store, rebuild the fixtures' repository as one push, its root green holding `b` by its
/// object's name and that object let go; stop the daemon and the store's owner, start both again over the same segment
/// and store; then read `b` through its name. Expect: the green recovered at the push's version, unfenced, its chain
/// replayed with no text brought back for it (`merge.name_read.brought_back` 0 before the read); `b` then `b\n`.
/// Failing first: the green fenced `ContentMissing { version: 1 }`, the replay reading the push's named runs from the
/// content store before applying its entry, their windows let go.
#[test]
fn a_restart_replays_a_push_naming_its_files_without_reading_their_texts() {
  let instance = format!("vcs-store-hg-replay-{}", std::process::id());
  let mut store = crate::test_store::TestStore::start("hg-named-replay");
  let anchor = crate::repository::store_tests::anchor_of(&instance);
  let (daemon, green) = named_restart_daemon(&instance, &anchor, &store);
  let version =
    crate::daemon::observe_first(&daemon, move |state| state.db.partition().green_head(green));
  daemon.stop();
  store.restart_owner();
  let daemon =
    crate::repository::store_tests::daemon_over(&instance, (&anchor.0, &anchor.1), &store);
  let recovered = crate::daemon::observe_first(&daemon, move |state| {
    let head = state.greens.get(&green).map(|engine| engine.head());
    let brought = state
      .refusals
      .get(crate::vcs_store::named_objects::READ_BROUGHT_BACK)
      .copied()
      .unwrap_or(0);
    (head, state.fenced_greens.get(&green).cloned(), brought)
  });
  let file = crate::test_store::run_on_first(
    &daemon,
    move || async move { crate::vcs_store::named_objects::read_file_brought(green, "b").await },
    NAMED_PATIENCE,
  );
  daemon.stop();
  assert_eq!(
    recovered,
    (Some(version), None, 0),
    "recovered at the push's version, unfenced, nothing brought back"
  );
  assert_eq!(file.as_deref(), Some(&b"b\n"[..]), "`b` read by its name");
}

/// A-887 (main 01a20182's rulings (B) of 2026-11-24 00:16 and (A) of 03:00: a restart's recovery, in dependency order).
/// Do: on a daemon over a segment and a store, rebuild the fixtures' repository as one push, its root green holding `b`
/// by its object's name and that object let go, then edit `b` in place over a work and submit it (`edited_named`), its
/// base let go again; stop
/// the daemon and the store's owner, start both again over the same segment and store; read `b` through the work, as a
/// client's recorded request, then through the green's name. Expect: the submit landed before the restart; after it, the
/// green rebuilt after the repositories' stores, with the bookmark `main`'s green branched from it
/// (`merge.recovery.greens_after_stores` 2), its spliced base brought back
/// by the revision its chain's changeset names (`vcs.hg.named_recovery_brought_back` 1), recovered at the submit's
/// version, unfenced; the work, which waited for its green, served `bx\n`, never refused; the green's `b` `bx\n`.
/// Failing first: the green fenced `ContentMissing { version: 2 }`, the splice's base unread: the greens were rebuilt
/// before the stores, so no index resolved it.
#[test]
fn a_restart_recovers_a_green_whose_named_pushed_file_a_work_edited() {
  use crate::repository::store_tests::{anchor_of, daemon_over};
  let instance = format!("vcs-store-hg-named-{}", std::process::id());
  let mut store = crate::test_store::TestStore::start("hg-named-restart");
  let anchor = anchor_of(&instance);
  let (daemon, green) = named_restart_daemon(&instance, &anchor, &store);
  let base = crate::daemon::observe_first(&daemon, move |state| {
    let named = state
      .greens
      .get(&green)
      .and_then(|engine| match engine.content("b")? {
        slates_merge::engine::Content::Named(identity) => Some(identity.hash),
        slates_merge::engine::Content::Bytes(_) => None,
      });
    named.expect("`b` named by the push")
  });
  let (submitted, _, work) = crate::test_store::run_on_first(
    &daemon,
    move || async move { edited_named(green).await },
    NAMED_PATIENCE,
  );
  // The base the submit brought back let go again, as a landed text's windows go: the restart must bring it back.
  let away = crate::daemon::observe_first(&daemon, move |state| {
    crate::vcs_store::name_holds::let_go_landed_texts(state, &[base]);
    state
      .vcs_stores
      .content()
      .is_some_and(|content| !content.holds_whole(&slates_vcs::ContentId(base)))
  });
  assert!(away, "the base let go again");
  // Published with its base away, so the restart's image holds it away.
  daemon.publish_every_shard().unwrap();
  assert!(
    !matches!(submitted, ReplyBody::Refused { .. }),
    "{submitted:?}"
  );
  let version =
    crate::daemon::observe_first(&daemon, move |state| state.db.partition().green_head(green));
  daemon.stop();
  store.restart_owner();
  let daemon = daemon_over(&instance, (&anchor.0, &anchor.1), &store);
  let recovered = crate::daemon::observe_first(&daemon, move |state| {
    let head = state.greens.get(&green).map(|engine| engine.head());
    let counted = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
    (
      head,
      state.fenced_greens.get(&green).cloned(),
      counted("merge.recovery.greens_after_stores"),
      counted(crate::vcs_store::hg_named::RECOVERY_BROUGHT_BACK),
    )
  });
  let (through_work, file) = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      let read = slates_wire::request::RequestId {
        client: 7,
        sequence: 2,
      };
      let _ = crate::repository::svn_commit::tests::on(|state| {
        crate::verbs::run_recorded_for_test(
          state,
          (7, read),
          &owner(),
          RequestBody::ReadRange {
            volume: work,
            path: "b".to_owned(),
            at: slates_ipc::protocol::ReadAt::Head,
            offset: 0,
            max: 64,
          },
        )
      });
      let through_work = recorded_answer(7, read).await;
      let file = crate::vcs_store::named_objects::read_file_brought(green, "b").await;
      (through_work, file)
    },
    NAMED_PATIENCE,
  );
  daemon.stop();
  assert_eq!(
    recovered,
    (Some(version), None, 2, 1),
    "rebuilt after the stores, its base brought back, recovered at the submit's version, unfenced"
  );
  let ReplyBody::ReadPage { bytes, .. } = through_work else {
    panic!("the work's read was not served a page: {through_work:?}");
  };
  assert_eq!(bytes, b"bx\n", "the work, served after its green");
  assert_eq!(
    file.as_deref(),
    Some(&b"bx\n"[..]),
    "the edited file after the restart"
  );
}

/// A-887 (main 01a20182's ruling (B) of 2026-11-24 00:16: an in-place edit after naming). Do: on a store-backed daemon,
/// rebuild the fixtures' repository as one push, its root green holding `b` by its object's name and that object let
/// go; over a work on the root green, insert `x` at offset 1 of `b`, then submit the work as a client's recorded
/// request. Expect: the submit answered, not refused; the verb parked on the let-go window and resumed
/// (`verbs.parked_on_away` moved); the green's `b` then `bx\n`, read through its name. Failing first: the parked
/// submit's bring-back refused `Missing { at: 0 }` and the submit never answered recorded: its judge noted the read with
/// no green or path, so the read-through looked for the object by identity on the node's store, which keeps a
/// Mercurial revision by its path and node.
#[test]
fn a_work_editing_a_named_pushed_file_in_place_brings_its_text_back_and_lands() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let (hg, _) = rebuilt_on(&daemon, "named-edit", (&[1], 1));
  let (green, named_away) = crate::daemon::observe_first(&daemon, move |state| {
    let content = state.vcs_stores.content().unwrap();
    let held = state
      .greens
      .get(&hg.root)
      .unwrap()
      .content("b")
      .map(|held| match held {
        slates_merge::engine::Content::Named(identity) => {
          content.is_away(&slates_vcs::ContentId(identity.hash))
        }
        slates_merge::engine::Content::Bytes(_) => false,
      });
    (hg.root, held)
  });
  let (submitted, parked, file) = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      let (submitted, parked, _) = edited_named(green).await;
      let file = crate::vcs_store::named_objects::read_file_brought(green, "b").await;
      (submitted, parked, file)
    },
    NAMED_PATIENCE,
  );
  daemon.stop();
  assert_eq!(
    named_away,
    Some(true),
    "`b` held by its name, its object let go"
  );
  assert!(
    !matches!(submitted, ReplyBody::Refused { .. }),
    "{submitted:?}"
  );
  assert!(parked > 0, "the submit never parked on the let-go window");
  assert_eq!(file.as_deref(), Some(&b"bx\n"[..]), "the edit landed");
}

/// A-887 (main 01a20182's ruling (B) of 2026-11-24 00:16: the window before a push's entry commits, a second work naming
/// the same bytes). Do: on a store-backed daemon, push the fixtures' `base` and `second` to an empty repository with
/// bookmarks `main`, `left` and `right` all at `second`, so one work is judged for three greens (two judge a clone,
/// which carries none of the run's bytes); its works are built, then its segment lands and lets its texts go, then it
/// is judged, as the tests' driver orders it. Expect: the push landed; each of the three bookmarks' greens holds `b` by
/// its name and reads it `b\n` through it. Failing first: the push refused `ContentUnavailable`, a clone's named run
/// unread at its judge, its text let go before the entry committed.
#[test]
fn a_second_work_naming_a_pushed_text_let_go_before_its_entry_reads_it_back() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let made = history();
  let at = |name: &[u8]| BookmarkAt {
    name: name.to_vec(),
    node: Some(made[1].node),
  };
  let unbundle = Unbundle {
    parts: vec![
      taken(0, Asks::Changegroup(changegroup(&made, &[0, 1]))),
      taken(
        1,
        Asks::Bookmarks(vec![at(b"main"), at(b"left"), at(b"right")]),
      ),
    ],
  };
  let hg = made_and_pushed_on(&daemon, "named-twice", unbundle);
  let greens = crate::daemon::observe_first(&daemon, move |state| {
    let greens = [b"main".as_slice(), b"left", b"right"].map(|name| {
      hg.bound(state, &bookmark_name(name))
        .expect("a bookmark's green")
    });
    let named = greens.map(|green| {
      matches!(
        state.greens.get(&green).and_then(|engine| engine
          .content("b")
          .map(|held| { matches!(held, slates_merge::engine::Content::Named(_)) })),
        Some(true)
      )
    });
    assert_eq!(named, [true; 3], "`b` held by its name in each green");
    greens
  });
  let read = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      let mut read = Vec::new();
      for green in greens {
        read.push(crate::vcs_store::named_objects::read_file_brought(green, "b").await);
      }
      read
    },
    NAMED_PATIENCE,
  );
  daemon.stop();
  for (green, file) in greens.iter().zip(&read) {
    assert_eq!(file.as_deref(), Some(&b"b\n"[..]), "{green:?}'s `b`");
  }
}

/// A-657, AC-HG.3 (T-HG.3; golden, by meaning and byte for byte). Do: rebuild the fixtures' repository from its texts
/// in a new Mercurial repository (`base` and `second` landed as one push to its empty first line, both published by a
/// `phase-heads` part, bookmark `main` made at `second`), then land stock 7.2's `push-plain`, then land it again
/// without its race checks (a client that heard no answer). Expect: the rebuilt nodes 7.2's; `main` a green of its
/// own at `second`, no draft root; `push-plain` answered byte for byte as 7.2 answered it, `default`'s line at its
/// changeset, which is a draft root and held by the index; sent again it is answered alike and records nothing.
#[test]
fn a_stock_push_lands_on_the_rebuilt_repository_as_7_2_answered_it() {
  crate::test_store::run_on_stored_shard(|| async move {
    let hg = Hg::made_non_publishing("plain").await;
    let made = rebuilt(&hg, (&[1], 1)).await;
    assert_rebuilt_awaited(&hg, &made).await;
    crate::repository::svn_commit::tests::on(|state| {
      let main = hg.bound(state, &bookmark_name(b"main")).unwrap();
      assert_eq!(head(state, main), Some(made[1].node));
      assert!(hg.roots(state).is_empty());
    });
    let answer = pushed_bytes(&hg, fixture!("push-plain.hg")).await;
    let Outcome::Accepted(reply) = answer else {
      panic!("not accepted: {answer:?}");
    };
    assert_eq!(encoded(&reply), fixture!("push-plain-reply.hg").to_vec());
    let version = crate::repository::svn_commit::tests::on(|state| {
      assert_plain_landed(state, &hg, &made);
      state.db.partition().green_head(hg.root)
    });
    let read = crate::vcs_store::named_objects::read_file_brought(hg.root, "d").await;
    assert_eq!(
      read.as_deref(),
      Some(&b"d\n"[..]),
      "the pushed file read through its name"
    );
    let mut unbundle = stock(fixture!("push-plain.hg"));
    unbundle
      .parts
      .retain(|part| !matches!(part.asks, Asks::CheckUpdatedHeads(_) | Asks::CheckPhases(_)));
    let again = pushed(&hg, &unbundle).await;
    let Outcome::Accepted(reply) = again else {
      panic!("not accepted again: {again:?}");
    };
    assert_eq!(encoded(&reply), fixture!("push-plain-reply.hg").to_vec());
    assert_eq!(
      crate::repository::svn_commit::tests::on(|state| state.db.partition().green_head(hg.root)),
      version,
      "a push sent again recorded"
    );
  });
}

/// A-680 part 2c, A-767 C4. Do: on a running daemon holding a changeset store, land stock `push-plain` on the rebuilt
/// repository, then make the repository's store again from its log as a recovery does (`vcs_store::rebuild`, the
/// sliced task), and read the store once the task ends. Expect the store's index to hold every changeset the pushes
/// brought, the stock push's among them, as many as before: each push's entry names its changeset on the store, whose
/// payload the replay read back, in order; and its stream clone still advertised (goal 93 perf, main's ruling of
/// 2026-11-21 02:31), since the store keeps every revision it replayed.
#[test]
fn a_landed_push_is_replayed_into_the_store_from_its_entry() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let (hg, made) = rebuilt_on(&daemon, "replayed", (&[1], 1));
  pushed_on(&daemon, hg, fixture!("push-plain.hg"));
  let (repository, made, before) = crate::daemon::observe_first(&daemon, move |state| {
    let before = hg.changesets(state);
    crate::vcs_store::rebuild(state, hg.repository);
    (hg.repository, made, before)
  });
  let began = std::time::Instant::now();
  let rebuilding = loop {
    let rebuilding = crate::daemon::observe_first(&daemon, move |state| {
      state.vcs_stores.rebuilding(repository)
    });
    if !rebuilding || began.elapsed() > TASK_WAIT {
      break rebuilding;
    }
  };
  let nodes: Vec<Node> = [0, 1, 3].iter().map(|at| made[*at].node).collect();
  let (after, held, streams) = crate::daemon::observe_first(&daemon, move |state| {
    let (content, store) = state.vcs_stores.mercurial_ref(repository).unwrap();
    let counted = (
      store.index.len(content, Log::Changelog),
      nodes
        .iter()
        .all(|node| store.index.rev(content, Log::Changelog, node).is_some()),
    );
    let streams =
      crate::vcs_store::hg_view::with_view(state, repository, &mut room(), |view, _, _| {
        slates_hg::serve::getbundle::Store::streams(view)
      });
    (counted.0, counted.1, streams)
  });
  daemon.stop();
  assert!(!rebuilding, "still rebuilding after {TASK_WAIT:?}");
  assert_eq!(after, before);
  assert!(held);
  assert_eq!(
    streams,
    Some(true),
    "a push replayed from the changeset log keeps its revisions in the store, so its stream clone stays advertised"
  );
}

/// Shape: each large file's length in [`LARGE`]: two of the store's 64 KiB pieces, so the payload spans many pieces
/// while any one delta spans few.
const LARGE_LEN: usize = 1 << 17;
/// Six large files, each its own byte repeated.
static LARGE: [[u8; LARGE_LEN]; 6] = [
  [b'a'; LARGE_LEN],
  [b'b'; LARGE_LEN],
  [b'c'; LARGE_LEN],
  [b'd'; LARGE_LEN],
  [b'e'; LARGE_LEN],
  [b'f'; LARGE_LEN],
];

/// Format: the segment bound a test's push is cut at: a 128 KiB file's revision a segment, about.
const SEGMENT_BYTES: u64 = 128 * 1024;

/// A-767 C1 (R2, a replay holding no payload whole), since main 01a20182's ruling (b1) of 2026-11-22 04:44 a push's run
/// of segment changesets. Do: on a running daemon holding a changeset store, push six changesets each adding a 128 KiB
/// file (a payload of about 768 KiB, cut at [`SEGMENT_BYTES`]); make the repository's store again from its log (the sliced
/// `vcs_store::rebuild`) and read it once the task ends. Expect every changeset held again; the push landed as more than
/// one segment and its run replayed segment by segment; no byte of its payload read back, its rows appended by
/// identity; and each segment's record written over paced turns, at least one a segment (goal 93, r499: a whole record
/// in one shard step ran 316 ms; red before, no record turn counted). Before (b1) the push's one changeset replayed
/// from its payload a piece at a time, a want a piece.
#[test]
fn a_landed_push_replays_as_its_run_of_segments_reading_no_payload() {
  let commits: Vec<Commit> = LARGE
    .iter()
    .zip(["one", "two", "three", "four", "five", "six"])
    .enumerate()
    .map(|(at, (bytes, name))| (name, name, bytes.as_slice(), at.checked_sub(1), "default"))
    .collect();
  let made = history_of(&commits);
  let part = changegroup(&made, &[0, 1, 2, 3, 4, 5]);
  let payload = u64::try_from(part.payload.len()).unwrap();
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  crate::daemon::observe_first(&daemon, |_| {
    super::super::hg_run::TEST_SEGMENT_BYTES.with(|bound| bound.set(SEGMENT_BYTES));
  });
  let unbundle = Unbundle {
    parts: vec![taken(0, Asks::Changegroup(part))],
  };
  let hg = made_and_pushed_on(&daemon, "pieces", unbundle);
  let repository = crate::daemon::observe_first(&daemon, move |state| {
    crate::vcs_store::rebuild(state, hg.repository);
    hg.repository
  });
  let began = std::time::Instant::now();
  let rebuilding = loop {
    let rebuilding = crate::daemon::observe_first(&daemon, move |state| {
      state.vcs_stores.rebuilding(repository)
    });
    if !rebuilding || began.elapsed() > TASK_WAIT {
      break rebuilding;
    }
  };
  let counted = |state: &ShardState, name: &str| state.refusals.get(name).copied().unwrap_or(0);
  let (changesets, landed, replayed, wants, record_turns) =
    crate::daemon::observe_first(&daemon, move |state| {
      let (content, store) = state.vcs_stores.mercurial_ref(repository).unwrap();
      (
        store.index.len(content, Log::Changelog),
        counted(state, super::super::hg_run::SEGMENTS_LANDED),
        counted(state, crate::vcs_store::HG_REPLAY_SEGMENTS),
        counted(state, crate::vcs_store::HG_REPLAY_WANTS),
        counted(state, super::SEGMENT_RECORD_TURNS),
      )
    });
  daemon.stop();
  println!(
    "(b1) replay: a {payload}-byte payload landed as {landed} segments, {replayed} replayed, {wants} payload fills"
  );
  assert!(!rebuilding, "still rebuilding after {TASK_WAIT:?}");
  assert_eq!(changesets, 6);
  assert!(landed > 1, "the push landed as {landed} segments");
  assert_eq!(replayed, landed, "its run replayed segment by segment");
  assert_eq!(wants, 0, "no byte of its payload read back");
  // Goal 93 (r499: a segment's whole record in one shard step ran 316 ms): every record written a paced turn at a time.
  assert!(
    record_turns >= landed,
    "{record_turns} record turns for {landed} segments: a record written in one call"
  );
}

fn assert_plain_landed(state: &ShardState, hg: &Hg, made: &[Made]) {
  assert_eq!(
    hex(&made[3].node),
    "048741fabe422ed31728cd666c1e36b6c3f0a96d"
  );
  assert_eq!(head(state, hg.root), Some(made[3].node));
  assert_eq!(hg.roots(state), BTreeSet::from([made[3].node]));
  assert!(hg.holds(state, &made[3].node));
}

/// A-657 part 4 (`HG_TXNID`; 7.2's `localrepo.transaction`). Do: take the transaction ids of a push's name, of the same
/// name again and of another. Expect: `TXN:` and forty lower-case hexadecimal digits; the same name gives the same id,
/// another name another. (A prepared push's id is its name's by construction, `prepare`; no store is needed to hold it.)
#[test]
fn a_push_names_its_transaction_as_7_2_does() {
  let transaction = transaction_id(&NAME);
  let digits = transaction.strip_prefix("TXN:").unwrap();
  assert_eq!(digits.len(), 40);
  assert!(
    digits
      .bytes()
      .all(|digit| matches!(digit, b'0'..=b'9' | b'a'..=b'f'))
  );
  assert_eq!(transaction_id(&NAME), transaction_id(&[7; 32]));
  assert_ne!(transaction_id(&NAME), transaction_id(&[8; 32]));
}

/// A-657, A-642 (a race found where the entry appends). Do: on the rebuilt repository, prepare stock `push-plain`
/// (its check that `second` is a head holds), then land another client's push moving `default` (`other`), then land
/// the prepared push. Expect: the other push lands; the prepared one is refused as 7.2's race, byte for byte its
/// `push-race` reply, and nothing of it is applied: `default` at `other`, its changeset not held, no root of it.
#[test]
fn a_push_whose_line_moved_after_its_read_is_answered_as_7_2s_race() {
  crate::test_store::run_on_stored_shard(|| async move {
    let hg = Hg::made_non_publishing("race").await;
    let made = rebuilt(&hg, (&[1], 1)).await;
    // The stock push's changegroup is taken into its fork and its segments landed, and it holds at its landing; then
    // another push lands; then the stock push lands as the driver lands it, its stale fork re-based by awaiting the
    // store and the race judged at landing (A-720 part 2b).
    super::hold_next_landing();
    let stock_push = spawned_push(hg, fixture!("push-plain.hg").to_vec());
    until_held().await;
    let other = Unbundle {
      parts: vec![taken(0, Asks::Changegroup(changegroup(&made, &[2])))],
    };
    let landed = pushed(&hg, &other).await;
    assert!(matches!(landed, Outcome::Accepted(_)), "{landed:?}");
    assert_eq!(
      crate::repository::svn_commit::tests::on(|state| head(state, hg.root)),
      Some(made[2].node)
    );
    super::release_held_landing();
    let race = match answered(&stock_push).await {
      Outcome::Refused(reply) => Err(encoded(&reply)),
      other => Ok(format!("{other:?}")),
    };
    assert_eq!(race, Err(fixture!("push-race-reply.hg").to_vec()));
    crate::repository::svn_commit::tests::on(|state| {
      assert_eq!(head(state, hg.root), Some(made[2].node));
      assert!(!hg.holds(state, &made[3].node));
      assert_eq!(hg.roots(state), BTreeSet::from([made[2].node]));
    });
  });
}

/// A-720 part 2b (pushes taken side by side). Do: on the rebuilt repository, take two pushes' changegroups into their
/// own forks from the same index (`other` and `plain`, each a child of `second`, neither asking a race check), land the
/// first, then land the second, whose fork the first made stale. Expect both accepted and both changesets held by the
/// repository's index after: the second re-based by node, nothing of the first lost.
#[test]
fn two_pushes_taken_side_by_side_both_land() {
  crate::test_store::run_on_stored_shard(|| async move {
    let hg = Hg::made_non_publishing("side-by-side").await;
    let made = rebuilt(&hg, (&[1], 1)).await;
    let first = Unbundle {
      parts: vec![taken(0, Asks::Changegroup(changegroup(&made, &[2])))],
    };
    let second = Unbundle {
      parts: vec![taken(0, Asks::Changegroup(changegroup(&made, &[3])))],
    };
    // The second's changegroup taken into its fork from the index as it is, then held at its landing; the first lands;
    // the second, its fork made stale, re-based by node and landed.
    super::hold_next_landing();
    let held = spawned_push(hg, bundled(&second));
    until_held().await;
    let landed = pushed(&hg, &first).await;
    assert!(matches!(landed, Outcome::Accepted(_)), "{landed:?}");
    super::release_held_landing();
    let landed = answered(&held).await;
    assert!(matches!(landed, Outcome::Accepted(_)), "{landed:?}");
    crate::repository::svn_commit::tests::on(|state| {
      assert!(hg.holds(state, &made[2].node) && hg.holds(state, &made[3].node))
    });
  });
}

/// A-657, A-642 (a check of a green the push does not move compares its position). Do: on the rebuilt repository, land
/// a first changeset on a new branch `stable` (a line made from `default`'s), then prepare a push of `plain` on
/// `default` carrying `check:heads` (the heads it read: `stable`'s changeset alone), its changegroup taken into its fork,
/// then land another push moving `stable`, then land the first as the driver does (A-720: its fork re-based, its checks
/// judged at landing). Expect: `stable`'s line made, numbered 0; the first push's own line never moved, so its verdict
/// alone would accept it, but `stable`'s heads no longer what it read, so it is refused as 7.2's race, and nothing of it
/// is applied.
#[test]
fn a_push_is_refused_when_a_green_it_only_checked_moved() {
  crate::test_store::run_on_stored_shard(|| async move {
    let hg = Hg::made_non_publishing("heads").await;
    let made = rebuilt(&hg, (&[1], 1)).await;
    let first = Unbundle {
      parts: vec![taken(0, Asks::Changegroup(changegroup(&made, &[4])))],
    };
    let landed = pushed(&hg, &first).await;
    assert!(matches!(landed, Outcome::Accepted(_)), "{landed:?}");
    let stable = crate::repository::svn_commit::tests::on(|state| {
      let stable = hg.bound(state, &line_name(b"stable", 0)).unwrap();
      assert_eq!(head(state, stable), Some(made[4].node));
      stable
    });
    let checked = Unbundle {
      parts: vec![
        taken(0, Asks::CheckHeads(vec![made[4].node])),
        taken(1, Asks::Changegroup(changegroup(&made, &[3]))),
      ],
    };
    // Its changegroup taken into its fork and held at its landing (A-720); another push moves `stable`; then it lands
    // as the driver lands it, its stale fork re-based and `check:heads` judged at landing.
    super::hold_next_landing();
    let held = spawned_push(hg, bundled(&checked));
    until_held().await;
    let again = Unbundle {
      parts: vec![taken(0, Asks::Changegroup(changegroup(&made, &[5])))],
    };
    let moved = pushed(&hg, &again).await;
    assert!(matches!(moved, Outcome::Accepted(_)), "{moved:?}");
    assert_eq!(
      crate::repository::svn_commit::tests::on(|state| head(state, stable)),
      Some(made[5].node)
    );
    super::release_held_landing();
    let raced = answered(&held).await;
    let words = super::RACED.to_vec();
    assert_eq!(
      raced,
      Outcome::refused(&Refused::PushRaced { message: words })
    );
    crate::repository::svn_commit::tests::on(|state| {
      assert_eq!(head(state, hg.root), Some(made[1].node));
      assert!(!hg.holds(state, &made[3].node));
    });
  });
}

/// A-657 (§4.17.3 decision 3: phases moved in the same entry). Do: rebuild with only `base` published and `main` at
/// `second`, then land stock `push-phase` (its `phase-heads` part publishes `second`). Expect: before it, `second` the
/// one draft root; it is answered byte for byte as 7.2 answered it (a stream with no part), the root removed, the
/// phases log one position on.
#[test]
fn a_published_draft_leaves_the_roots_in_the_same_entry() {
  crate::test_store::run_on_stored_shard(|| async move {
    let hg = Hg::made_non_publishing("phase").await;
    let made = rebuilt(&hg, (&[0], 1)).await;
    let position = crate::repository::svn_commit::tests::on(|state| {
      assert_eq!(hg.roots(state), BTreeSet::from([made[1].node]));
      hg.phases(state)
    });
    let answer = pushed_bytes(&hg, fixture!("push-phase.hg")).await;
    let Outcome::Accepted(reply) = answer else {
      panic!("not accepted: {answer:?}");
    };
    assert_eq!(encoded(&reply), fixture!("push-phase-reply.hg").to_vec());
    crate::repository::svn_commit::tests::on(|state| {
      assert!(hg.roots(state).is_empty());
      assert_eq!(hg.phases(state), position + 1);
    });
  });
}

/// A-657 (§4.17.3 decision 2: a bookmark is a green). Do: rebuild with only `base` published and `main` at `base`,
/// then land stock `push-bookmark` (`check:bookmarks` and a `bookmarks` part moving `main` to `second`). Expect:
/// before it, `main` a green at `base` without `b`; it is answered byte for byte as 7.2 answered it, and `main`'s green
/// moved to `second`, holding `b`; `default`'s line untouched.
#[test]
fn a_bookmark_moves_on_its_own_green() {
  crate::test_store::run_on_stored_shard(|| async move {
    let hg = Hg::made_non_publishing("bookmark").await;
    let made = rebuilt(&hg, (&[0], 0)).await;
    let (main, version) = crate::repository::svn_commit::tests::on(|state| {
      let main = hg.bound(state, &bookmark_name(b"main")).unwrap();
      assert_eq!(head(state, main), Some(made[0].node));
      assert_eq!(file(state, main, "b"), None);
      (main, state.db.partition().green_head(hg.root))
    });
    let answer = pushed_bytes(&hg, fixture!("push-bookmark.hg")).await;
    let Outcome::Accepted(reply) = answer else {
      panic!("not accepted: {answer:?}");
    };
    assert_eq!(encoded(&reply), fixture!("push-bookmark-reply.hg").to_vec());
    assert_eq!(
      crate::repository::svn_commit::tests::on(|state| head(state, main)),
      Some(made[1].node)
    );
    let read = crate::vcs_store::named_objects::read_file_brought(main, "b").await;
    assert_eq!(read.as_deref(), Some(&b"b\n"[..]));
    assert_eq!(
      crate::repository::svn_commit::tests::on(|state| state.db.partition().green_head(hg.root)),
      version
    );
  });
}

/// A-657 (the namespace, decided), A-680 part 2 (a bookmark's name read back). Do: name lines and bookmarks of names
/// stock clients make and of hostile ones, and read bookmarks' names back. Expect: a stock name reads as itself; `:`,
/// `%`, a control byte and bytes not UTF-8 escaped; a bookmark's name read back as its bookmark, and a second spelling
/// of one, a line's name or a name without its end read as no bookmark.
#[test]
fn names_read_as_themselves_and_escape_what_would_meet() {
  assert_names_escape();
  assert_lines_read_back();
  assert_bookmarks_read_back();
}

/// A stock name reads as itself; `:`, `%`, a control byte and bytes not UTF-8 escaped.
fn assert_names_escape() {
  assert_eq!(line_name(b"default", 0), "branch:default:0");
  assert_eq!(line_name(b"stable/7.2", 12), "branch:stable/7.2:12");
  assert_eq!(bookmark_name(b"main"), "bookmark:main:");
  assert_eq!(line_name(b"a:b%c\n", 1), "branch:a%3Ab%25c%0A:1");
  assert_eq!(bookmark_name(b"caf\xc3\xa9\xff"), "bookmark:caf\u{e9}%FF:");
}

/// A line's name reads back as its branch and number, and a second spelling of one as none.
fn assert_lines_read_back() {
  assert_eq!(line_of("branch:a%3Ab:01"), None);
  assert_eq!(
    line_of("branch:%41:0"),
    None,
    "a second spelling of `A` read as a line"
  );
  assert_eq!(line_of("branch:a%3Ab:1"), Some((b"a:b".to_vec(), 1)));
}

/// A bookmark's name reads back as its bookmark; a second spelling of one, a line's name or a name without its end
/// reads as no bookmark.
fn assert_bookmarks_read_back() {
  assert_eq!(bookmark_of("bookmark:main:"), Some(b"main".to_vec()));
  assert_eq!(
    bookmark_of("bookmark:caf\u{e9}%FF:"),
    Some(b"caf\xc3\xa9\xff".to_vec())
  );
  assert_eq!(
    bookmark_of("bookmark:%41:"),
    None,
    "a second spelling of `A`"
  );
  assert_eq!(bookmark_of("bookmark:main"), None, "a name without its end");
  assert_eq!(bookmark_of("branch:main:0"), None, "a line's name");
}

proptest! {
  #![proptest_config(slates_test_seeds::unseeded(proptest::test_runner::Config::default()))]

  /// A-657 (the namespace, prefix-free). Do: name lines and bookmarks of arbitrary bytes and numbers. Expect: a line's
  /// name reads back as its branch and number; two names are equal exactly when what they name is; a branch's prefix
  /// begins exactly its own lines' names, a bookmark's name exactly itself; no name of one kind begins as one of the
  /// other; no name is empty or holds a NUL.
  #[test]
  fn names_are_prefix_free_and_read_back(
    first in prop::collection::vec(any::<u8>(), 0..12),
    second in prop::collection::vec(any::<u8>(), 0..12),
    numbers in any::<(u32, u32)>(),
  ) {
    let (one, two) = numbers;
    let line = line_name(&first, one);
    prop_assert_eq!(line_of(&line), Some((first.clone(), one)));
    prop_assert!(!line.is_empty() && !line.contains('\0'));
    prop_assert_eq!(line == line_name(&second, two), first == second && one == two);
    prop_assert_eq!(line_name(&second, two).starts_with(&branch_prefix(&first)), first == second);
    let mark = bookmark_name(&first);
    prop_assert!(!mark.contains('\0') && mark.starts_with(BOOKMARK_TAG) && !mark.starts_with(LINE_TAG));
    prop_assert_eq!(bookmark_name(&second).starts_with(&mark), first == second);
    prop_assert!(line_of(&mark).is_none());
    prop_assert_eq!(bookmark_of(&mark), Some(first.clone()));
    prop_assert!(bookmark_of(&line).is_none());
  }
}

/// The stranger, another principal.
fn stranger() -> slates_ipc::protocol::Principal {
  slates_ipc::protocol::Principal::Uid { host: 0, uid: 4321 }
}

/// Sets repository `name`'s policy to `rules`, from version `read`, not publishing (as the tests' pushes were judged).
fn set_policy(
  state: &mut ShardState,
  (name, read): (&str, u64),
  rules: Vec<slates_ipc::protocol::PolicyRule>,
) {
  let reply = dispatch(
    state,
    1,
    &owner(),
    RequestBody::SetRepositoryPolicy {
      repository: name.to_owned(),
      read,
      rules,
      hooks: Vec::new(),
      hooks_env: Vec::new(),
      signers: Vec::new(),
      hg_publishing: false,
    },
  );
  assert_eq!(reply, ReplyBody::Acknowledged);
}

/// Configures repository `name`'s policy, from its version 1 ([`Hg::made_non_publishing`]'s), to run the
/// `pretxnchangegroup` hook `hook`, not publishing, its
/// program the test binary, a path absolute on the test's host, as the guard asks (A-622).
fn set_hook(state: &mut ShardState, name: &str, hook: &str) {
  let reply = dispatch(
    state,
    1,
    &owner(),
    RequestBody::SetRepositoryPolicy {
      repository: name.to_owned(),
      read: 1,
      rules: Vec::new(),
      hooks: vec![slates_ipc::protocol::HookConfig {
        point: slates_ipc::protocol::HookPointName::HgPretxnchangegroup,
        name: hook.to_owned(),
        program: std::env::current_exe()
          .unwrap()
          .to_string_lossy()
          .into_owned(),
      }],
      hooks_env: Vec::new(),
      signers: Vec::new(),
      hg_publishing: false,
    },
  );
  assert_eq!(reply, ReplyBody::Acknowledged);
}

/// A-680 part 2b (`hg_push`'s module docs, "The driver" and "The hook gate"; golden: stock 7.2's `push-plain`). Do:
/// rebuild the fixtures' repository twice, configure a `pretxnchangegroup` hook on the second, then send stock
/// `push-plain`'s bundle through the driver both edges call, `heads` `force` as 7.2's client sends it with a bundle2, to
/// the hooked repository and then to the first. Expect: the hooked one refused in an `error:abort` naming its hook, its
/// line's green unmoved and its store's index without the changeset; the first answered with the reply 7.2's server
/// wrote, byte for byte, judged over the served view of its store, `default`'s line at the pushed changeset and its
/// store's index holding it.
#[test]
fn a_push_through_the_driver_lands_in_the_repositorys_store_unless_a_hook_waits() {
  crate::test_store::run_on_stored_shard(|| async move {
    let driven = Hg::made_non_publishing("driven").await;
    let made = rebuilt(&driven, (&[1], 1)).await;
    let hooked = Hg::made_non_publishing("hooked").await;
    let _ = rebuilt(&hooked, (&[1], 1)).await;
    let version = crate::repository::svn_commit::tests::on(|state| {
      set_hook(state, "hooked", "pretxnchangegroup.check");
      state.db.partition().green_head(hooked.root)
    });
    let refused = pushed_bytes(&hooked, fixture!("push-plain.hg")).await;
    let message = b"the repository's pretxnchangegroup.check hook cannot run here yet: its view of the push is \
                    not served"
      .to_vec();
    assert_eq!(
      refused,
      Outcome::refused(&Refused::Abort {
        message,
        hint: None
      })
    );
    crate::repository::svn_commit::tests::on(|state| {
      assert_eq!(state.db.partition().green_head(hooked.root), version);
      assert!(!hooked.holds(state, &made[3].node));
    });
    let accepted = pushed_bytes(&driven, fixture!("push-plain.hg")).await;
    let Outcome::Accepted(reply) = accepted else {
      panic!("not accepted: {accepted:?}");
    };
    assert_eq!(encoded(&reply), fixture!("push-plain-reply.hg").to_vec());
    crate::repository::svn_commit::tests::on(|state| {
      assert_eq!(head(state, driven.root), Some(made[3].node));
      assert!(driven.holds(state, &made[3].node));
    });
  });
}

/// A rule over `names` matching `pattern`, deciding a submit with `effect` for `who`.
fn rule(
  names: slates_ipc::protocol::PolicyNames,
  pattern: &str,
  (effect, who): (
    slates_ipc::protocol::PolicyEffect,
    slates_ipc::protocol::PolicyWho,
  ),
) -> slates_ipc::protocol::PolicyRule {
  slates_ipc::protocol::PolicyRule {
    names,
    pattern: pattern.to_owned(),
    right: slates_ipc::protocol::PolicyRight::Submit,
    effect,
    who,
  }
}

/// A-657 part 4 (A-622 part 2's `admit`, §4.17.3 "Push" step 5; `acl`'s words). Do: with a rule denying every
/// principal a submit to branch `default`, prepare stock `push-plain` and ask the policy; with the rule gone, ask again;
/// on another repository whose one rule lets only a stranger submit to bookmarks, prepare stock `push-bookmark`'s move
/// of `main` and ask. Expect: the first refused in `acl`'s words naming the principal, `default` and the first changeset
/// the push brings on it in `short`'s twelve digits; the second admitted (no rule speaks, and the owner holds what none
/// speaks to); the third refused as not allowed on bookmark `main`, naming every digit of the bookmark's new node, the
/// `new` 7.2 hands `prepushkey` for a bookmark (`bundle2_part_handlers.handlebookmark`) and `acl` names.
#[test]
fn the_policy_refuses_before_the_verdict_in_acls_words() {
  use slates_ipc::protocol::{PolicyEffect, PolicyEntry, PolicyNames, PolicyWho};
  crate::test_store::run_on_stored_shard(|| async move {
    let plain = Hg::made_non_publishing("acl-plain").await;
    let _ = rebuilt(&plain, (&[1], 1)).await;
    crate::repository::svn_commit::tests::on(|state| {
      set_policy(
        state,
        ("acl-plain", 1),
        vec![rule(
          PolicyNames::Branches,
          "default",
          (PolicyEffect::Deny, PolicyWho::Anyone),
        )],
      );
    });
    let denied = format!(
      "acl: user \"{:?}\" denied on branch \"default\" (changeset \"048741fabe42\")",
      owner()
    );
    assert_eq!(
      pushed_bytes(&plain, fixture!("push-plain.hg")).await,
      Outcome::refused(&Refused::Abort {
        message: denied.into_bytes(),
        hint: None
      })
    );
    crate::repository::svn_commit::tests::on(|state| {
      set_policy(state, ("acl-plain", 2), Vec::new())
    });
    let admitted = pushed_bytes(&plain, fixture!("push-plain.hg")).await;
    assert!(matches!(admitted, Outcome::Accepted(_)), "{admitted:?}");
    let marks = Hg::made_non_publishing("acl-mark").await;
    let _ = rebuilt(&marks, (&[0], 0)).await;
    let only = PolicyWho::AnyOf {
      entries: vec![PolicyEntry::Is {
        principal: stranger(),
      }],
    };
    crate::repository::svn_commit::tests::on(|state| {
      set_policy(
        state,
        ("acl-mark", 1),
        vec![rule(
          PolicyNames::Bookmarks,
          "*",
          (PolicyEffect::Allow, only),
        )],
      );
    });
    let second = "59d5dc23f8786c06d0fae53e625be1cdd640a783";
    let listed = format!(
      "acl: user \"{:?}\" not allowed on bookmark \"main\" (changeset \"{second}\")",
      owner()
    );
    assert_eq!(
      pushed_bytes(&marks, fixture!("push-bookmark.hg")).await,
      Outcome::refused(&Refused::Abort {
        message: listed.into_bytes(),
        hint: None
      })
    );
  });
}

/// A-657 part 4 (`acl`'s words for a bookmark deleted: 7.2's `bundle2_part_handlers.handlebookmark` hands `prepushkey`
/// the pushkey's `new`, empty for a deletion, and `acl`'s `_pkhook` names it as the changeset). Do: with a rule denying
/// every principal the deletion of any bookmark, prepare a push deleting `main` and ask the policy. Expect: refused in
/// `acl`'s words naming bookmark `main` and an empty changeset, never the node `main` leaves.
#[test]
fn a_bookmark_deleted_is_refused_naming_the_empty_changeset_acl_names() {
  use slates_ipc::protocol::{PolicyEffect, PolicyNames, PolicyRight, PolicyRule, PolicyWho};
  crate::test_store::run_on_stored_shard(|| async move {
    let marks = Hg::made_non_publishing("acl-delete").await;
    let _ = rebuilt(&marks, (&[1], 1)).await;
    crate::repository::svn_commit::tests::on(|state| {
      set_policy(
        state,
        ("acl-delete", 1),
        vec![PolicyRule {
          names: PolicyNames::Bookmarks,
          pattern: "*".to_owned(),
          right: PolicyRight::Delete,
          effect: PolicyEffect::Deny,
          who: PolicyWho::Anyone,
        }],
      );
    });
    let deleting = Unbundle {
      parts: vec![taken(
        0,
        Asks::Bookmarks(vec![BookmarkAt {
          name: b"main".to_vec(),
          node: None,
        }]),
      )],
    };
    let denied = format!(
      "acl: user \"{:?}\" denied on bookmark \"main\" (changeset \"\")",
      owner()
    );
    assert_eq!(
      pushed(&marks, &deleting).await,
      Outcome::refused(&Refused::Abort {
        message: denied.into_bytes(),
        hint: None
      })
    );
  });
}

/// A-657 part 4 (`acl`'s order: 7.2's `_txnhook` walks the pushed changesets in revision order and names the first it
/// refuses). Do: with a rule denying every principal a submit to any branch, prepare a push whose first changeset opens
/// branch `stable` and whose second moves `default`'s line, and ask the policy. Expect: refused naming `stable` and its
/// changeset, the branch `acl` meets first, though the line the push moves is `default`'s.
#[test]
fn the_policy_names_the_branch_acl_meets_first() {
  use slates_ipc::protocol::{PolicyEffect, PolicyNames, PolicyWho};
  crate::test_store::run_on_stored_shard(|| async move {
    let two = Hg::made_non_publishing("acl-order").await;
    let made = rebuilt(&two, (&[1], 1)).await;
    crate::repository::svn_commit::tests::on(|state| {
      set_policy(
        state,
        ("acl-order", 1),
        vec![rule(
          PolicyNames::Branches,
          "*",
          (PolicyEffect::Deny, PolicyWho::Anyone),
        )],
      );
    });
    let pushing = Unbundle {
      parts: vec![taken(0, Asks::Changegroup(changegroup(&made, &[4, 3])))],
    };
    let stable = hex(&made[4].node);
    let denied = format!(
      "acl: user \"{:?}\" denied on branch \"stable\" (changeset \"{}\")",
      owner(),
      stable.get(..12).unwrap()
    );
    assert_eq!(
      pushed(&two, &pushing).await,
      Outcome::refused(&Refused::Abort {
        message: denied.into_bytes(),
        hint: None
      })
    );
  });
}

/// A-657 part 4's hooks (§4.17.3 "Hooks"; 7.2's `hook.py`), run through the hook driver with this test binary playing
/// each hook (`hook_driver::tests::a_hook_role`).
#[cfg(unix)]
mod hooks {
  use std::sync::mpsc::channel;

  use slates_db::catalog::{HookConfig, HookPointName, RepositoryPolicy};
  use slates_hg::push::reply::{Refused, Replied};
  use slates_rt::runtime::{LocalRuntime, RuntimeConfig};

  use super::super::{Hook, HooksRan, admission_hooks, observing_hooks, run_hooks, transaction_id};
  use super::NAME;
  use crate::vcs_hooks::{CommittedView, EnvValue, PendingView};

  /// Format: the variable that makes the test binary, re-invoked, a hook of the role it names (hook_driver's tests').
  const ROLE: &str = "SLATES_HOOK_ROLE";
  /// Format: the libtest name of the role test the binary is re-invoked with.
  const ROLE_TEST: &str = "hook_driver::tests::a_hook_role";
  /// Shape: how many bytes of a hook's words the test keeps.
  const CAP: usize = 1 << 16;
  /// Shape: how long a test lets a push's hooks take before giving up on them: ten liveness windows (`hook_driver`'s
  /// and `svn_hooks`' tests), so a hook that never ends fails its test rather than hanging the suite.
  const TEST_BOUND_NS: u64 = 10 * crate::daemon::LIVENESS_BUDGET_NS;
  /// Shape: the changegroup part's id the hooks' output names.
  const PART: u32 = 4;

  /// A one-shard runtime for a driven run, as hook_driver's tests make one.
  fn runtime() -> LocalRuntime {
    LocalRuntime::new(&RuntimeConfig {
      shards: 1,
      tasks_per_shard: 8,
      timers_per_shard: 8,
      ring_entries: 8,
      step_budget_ns: 1_000_000,
      timer_tick_ns: 100_000,
      batch: 8,
      pin: false,
      cores: Vec::new(),
      page_bytes: 4096,
      spin_ns: 0,
      wake_tracking: None,
    })
    .expect("a local runtime")
  }

  /// A policy configuring `hooks`, each a point and a name.
  fn policy(hooks: &[(HookPointName, &str)]) -> RepositoryPolicy {
    RepositoryPolicy {
      version: 1,
      signers: Vec::new(),
      rules: Vec::new(),
      hooks: hooks
        .iter()
        .map(|(point, name)| HookConfig {
          point: *point,
          name: (*name).to_owned(),
          program: "/usr/local/bin/hook".to_owned(),
        })
        .collect(),
      hooks_env: Vec::new(),
      hg_publishing: true,
    }
  }

  /// `hook` played by this test binary in `role`.
  fn playing(mut hook: Hook, role: &str) -> Hook {
    hook.program = std::env::current_exe().unwrap();
    hook.input.args = [ROLE_TEST, "--exact", "--nocapture", "--"]
      .iter()
      .map(|arg| arg.as_bytes().to_vec())
      .collect();
    hook
      .input
      .env
      .push((ROLE.to_owned(), EnvValue::Bytes(role.as_bytes().to_vec())));
    hook
  }

  /// Runs `hooks` to their answer, the test binary's directory standing for the pending view; the test gives up past
  /// [`TEST_BOUND_NS`]. The bound's timer is also what keeps the runtime parked for the hooks' events: with no timer
  /// armed, `run_until_idle` returns at its first poll that finds nothing ready, and the run was left unanswered.
  fn drive(hooks: Vec<Hook>) -> HooksRan {
    let runtime = runtime();
    let (sent, got) = channel();
    let view = std::env::current_exe()
      .unwrap()
      .parent()
      .unwrap()
      .to_path_buf();
    runtime
      .spawn(async move {
        let _spawner = crate::spawning::TestSpawner::installed();
        let mut gone = core::future::pending::<()>();
        let running = run_hooks((&hooks, &[]), (&view, CAP, Some(PART)), &mut gone);
        let answered = slates_rt::futures::within(TEST_BOUND_NS, running).await;
        let _ = sent.send(answered.ok().flatten());
      })
      .expect("the run's task");
    runtime.run_until_idle();
    got
      .recv()
      .ok()
      .flatten()
      .expect("the hooks answered within the test's bound")
  }

  /// The value a hook's environment gives `name`.
  fn env(hook: &Hook, name: &str) -> Option<EnvValue> {
    hook
      .input
      .env
      .iter()
      .find(|(held, _)| held == name)
      .map(|(_, value)| value.clone())
  }

  /// A-657 part 4 (§4.17.3 "Hooks": admission; 7.2's `apply` and `_exthook`). Do: configure three
  /// `pretxnchangegroup` hooks around a `changegroup` one, take the admission hooks of a push adding changesets
  /// 0101… to 0202… and of one adding none, then run them, the first accepting, the second refusing with status 3, the
  /// third accepting. Expect: the three admission hooks in their order with `HG_NODE` and `HG_NODE_LAST` the first and
  /// last changesets, `HG_PENDING` the view and `HG_URL` the transport's; none for a push adding nothing; the one
  /// observing hook; every hook of the push in its one transaction (`HG_TXNID`); the run stops at the second,
  /// answering `pretxnchangegroup.second hook exited with status 3`, both hooks' words salvaged as `output` parts
  /// naming the changegroup part, two lessons learned, the third never run.
  #[test]
  fn admission_hooks_run_in_order_and_the_first_refusal_answers_in_7_2s_words() {
    let policy = policy(&[
      (
        HookPointName::HgPretxnchangegroup,
        "pretxnchangegroup.first",
      ),
      (HookPointName::HgChangegroup, "changegroup.after"),
      (
        HookPointName::HgPretxnchangegroup,
        "pretxnchangegroup.second",
      ),
      (
        HookPointName::HgPretxnchangegroup,
        "pretxnchangegroup.third",
      ),
    ]);
    let added = Some(([1; 20], [2; 20]));
    let transaction = transaction_id(&NAME);
    let url = "remote:ssh:127.0.0.1";
    let hooks = admission_hooks(&policy, (added, &transaction), (PendingView(7), url));
    assert_inputs(&hooks, url);
    assert!(admission_hooks(&policy, (None, &transaction), (PendingView(7), url)).is_empty());
    let observing = observing_hooks(&policy, (added, &transaction), (CommittedView(7), url));
    assert_eq!(observing.len(), 1);
    let in_transaction = Some(EnvValue::Bytes(transaction.as_bytes().to_vec()));
    assert!(
      hooks
        .iter()
        .chain(&observing)
        .all(|hook| env(hook, "HG_TXNID") == in_transaction)
    );
    let roles = ["accept", "refuse", "accept"];
    let ran = drive(
      hooks
        .into_iter()
        .zip(roles)
        .map(|(hook, role)| playing(hook, role))
        .collect(),
    );
    assert_ran(&ran);
  }

  /// The three admission hooks in order, the first's changesets, view and url as 7.2 names them.
  fn assert_inputs(hooks: &[Hook], url: &str) {
    let names: Vec<&str> = hooks.iter().map(|hook| hook.name.as_str()).collect();
    assert_eq!(
      names,
      [
        "pretxnchangegroup.first",
        "pretxnchangegroup.second",
        "pretxnchangegroup.third"
      ]
    );
    let first = hooks.first().unwrap();
    assert_eq!(
      env(first, "HG_NODE"),
      Some(EnvValue::Bytes(b"01".repeat(20)))
    );
    assert_eq!(
      env(first, "HG_NODE_LAST"),
      Some(EnvValue::Bytes(b"02".repeat(20)))
    );
    assert_eq!(env(first, "HG_PENDING"), Some(EnvValue::ViewRoot));
    assert_eq!(
      env(first, "HG_URL"),
      Some(EnvValue::Bytes(url.as_bytes().to_vec()))
    );
  }

  /// The run stopped at the second hook, in 7.2's words, both hooks' words salvaged naming the changegroup part.
  fn assert_ran(ran: &HooksRan) {
    let message = b"pretxnchangegroup.second hook exited with status 3".to_vec();
    assert_eq!(
      ran.refused,
      Some(Refused::Abort {
        message,
        hint: None
      })
    );
    assert_eq!(ran.lessons.len(), 2);
    let named: Vec<Option<u32>> = ran
      .output
      .iter()
      .map(|part| match part {
        Replied::Output { in_reply_to, words } if !words.is_empty() => *in_reply_to,
        _ => None,
      })
      .collect();
    assert_eq!(named, [Some(PART), Some(PART)]);
  }
}

/// A-694 (bug: an append's new greens were minted one id). Do: on the rebuilt repository, push a `bookmarks` part
/// making bookmarks `left` and `right` at `second`, the changeset `default`'s line and bookmark `main` hold. Expect the
/// push accepted, each new bookmark a green of its own whose head is `second`, and the three bookmarks' greens
/// different. Before, the second new green was minted the first's id and the push was answered `error:abort`.
#[test]
fn t_a694_a_push_making_two_bookmarks_makes_two_greens() {
  crate::test_store::run_on_stored_shard(|| async move {
    let hg = Hg::made_non_publishing("marks").await;
    let made = rebuilt(&hg, (&[1], 1)).await;
    let at = |name: &[u8]| BookmarkAt {
      name: name.to_vec(),
      node: Some(made[1].node),
    };
    let unbundle = Unbundle {
      parts: vec![taken(0, Asks::Bookmarks(vec![at(b"left"), at(b"right")]))],
    };
    let answer = pushed(&hg, &unbundle).await;
    assert!(matches!(answer, Outcome::Accepted(_)), "{answer:?}");
    crate::repository::svn_commit::tests::on(|state| {
      let bound = |name: &[u8]| hg.bound(state, &bookmark_name(name));
      let (main, left, right) = (bound(b"main"), bound(b"left"), bound(b"right"));
      let greens: BTreeSet<DbVolumeId> = [main, left, right].into_iter().flatten().collect();
      assert_eq!(greens.len(), 3, "{main:?} {left:?} {right:?}");
      for green in [left, right].into_iter().flatten() {
        assert_eq!(head(state, green), Some(made[1].node));
      }
    });
  });
}

std::thread_local! {
  /// The task holding a run [`a_dropped_run_is_forgotten_and_the_next_push_lands_past_it`] cancels.
  static RUN_TASK: core::cell::Cell<Option<slates_rt::TaskId>> = const { core::cell::Cell::new(None) };
  /// Whether that task's stand-in changeset landed on the store.
  static STAND_IN_LANDED: core::cell::Cell<bool> = const { core::cell::Cell::new(false) };
}

/// A push's run, as [`a_dropped_run_is_forgotten_and_the_next_push_lands_past_it`] holds one: one changeset landed on
/// the node's store at repository `repository`'s next sequence (a segment's stand-in: a record no record of the
/// repository's and a payload), then held until the task is cancelled.
async fn run_held_until_dropped(repository: RepositoryId) {
  let mut run = super::super::hg_run::Run::new(repository);
  let landing = crate::state::with_state(|state| {
    let disk = state.vcs_disk.clone()?;
    let sequence = state.vcs_stores.next_changeset(repository)?;
    let header = slates_store::log::Header {
      tool: slates_store::log::Tool::Mercurial,
      repository: u128::from_be_bytes(repository.bytes),
      sequence,
      judged_over: sequence.saturating_sub(1),
      grant: 0,
      work: 0,
      time_ns: slates_rt::futures::now_ns(),
      sections: 0,
    };
    let parts = vec![
      (
        slates_store::log::SectionKind::Record,
        b"abandoned".to_vec(),
      ),
      (
        slates_store::log::SectionKind::Payload,
        b"an abandoned segment".to_vec(),
      ),
    ];
    Some((disk, header, parts))
  })
  .flatten();
  let Some((disk, header, parts)) = landing else {
    return;
  };
  let sequence = header.sequence;
  if disk.land(header, parts).await.is_ok() {
    STAND_IN_LANDED.with(|landed| landed.set(true));
    let entry = slates_hg::import::record::SegmentEntry {
      sequence,
      record: ([0; 32], 0),
      payload: ([0; 32], 0),
      texts: ([0; 32], 0),
    };
    run.landed(entry, &[]);
  }
  std::future::pending::<()>().await;
  drop(run);
}

/// Polls the first shard of `daemon` with `look` until it answers true, or [`TASK_WAIT`] passes: whether it did.
fn until(
  daemon: &crate::daemon::Daemon,
  look: impl FnOnce(&mut ShardState) -> bool + Clone + Send + 'static,
) -> bool {
  let began = std::time::Instant::now();
  loop {
    if crate::daemon::observe_first(daemon, look.clone()) {
      return true;
    }
    if began.elapsed() > TASK_WAIT {
      return false;
    }
  }
}

/// The count of `name` on `state`.
fn counted(state: &ShardState, name: &str) -> u64 {
  state.refusals.get(name).copied().unwrap_or(0)
}

/// Main 01a20182's ruling of 2026-11-22 12:00 (an abandoned run's rows forgotten at its abandonment, counted and bounded;
/// a dropped future's included). Do: on a running daemon holding a changeset store, make a Mercurial repository; in a
/// task, land one changeset at its next sequence as a push's run does, then park; cancel the task; push two changesets
/// to it; make its store again from its log (the sliced `vcs_store::rebuild`). Expect the run counted abandoned once it
/// drops and its changeset's rows forgotten (its `C` and `P` rows at least); the push's run beginning past the abandoned
/// sequence, which no landing takes again while the daemon runs; and the rebuild the push's history.
#[test]
fn a_dropped_run_is_forgotten_and_the_next_push_lands_past_it() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let hg = made_on(&daemon, "dropped");
  let (repository, root, named) = crate::daemon::observe_first(&daemon, move |state| {
    let named = state.vcs_stores.landed_of(hg.repository).unwrap();
    let task = slates_rt::futures::spawn(run_held_until_dropped(hg.repository)).unwrap();
    RUN_TASK.with(|held| held.set(Some(task)));
    (hg.repository, hg.root, named)
  });
  let landed = until(&daemon, move |state| {
    STAND_IN_LANDED.with(core::cell::Cell::get)
      && state.vcs_stores.landed_of(repository) == Some(named + 1)
  });
  crate::daemon::observe_first(&daemon, |_| {
    let task = RUN_TASK.with(core::cell::Cell::take).unwrap();
    slates_rt::futures::cancel(task).unwrap();
  });
  let forgotten = until(&daemon, |state| {
    counted(state, super::super::hg_run::RUN_ROWS_FORGOTTEN) >= 2
  });
  let abandoned = crate::daemon::observe_first(&daemon, |state| {
    counted(state, super::super::hg_run::RUNS_ABANDONED)
  });
  let made = history_of(&[
    ("one", "one", b"one\n", None, "default"),
    ("two", "two", b"two\n", Some(0), "default"),
  ]);
  let unbundle = Unbundle {
    parts: vec![taken(0, Asks::Changegroup(changegroup(&made, &[0, 1])))],
  };
  pushed_unbundle_on(&daemon, hg, unbundle);
  // The push's entry names its segment list (record v12, ruling R), read back from the node's store by its identity.
  let first = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      let (homed, disk) = crate::repository::svn_commit::tests::on(|state| {
        let records = state.db.partition().repositories();
        let homed = (0..)
          .map_while(|index| records.object_record(repository, index))
          .filter_map(slates_hg::import::record::homed_run_of)
          .last();
        (homed, state.vcs_disk.clone())
      });
      let (homed, disk) = (homed?, disk?);
      let list = crate::vcs_store::keyed_bytes(&disk, homed.list, homed.len).await?;
      slates_hg::import::record::segment_list_of(&list)?
        .first()
        .map(|entry| entry.sequence)
    },
    NAMED_PATIENCE,
  );
  let tip = crate::daemon::observe_first(&daemon, move |state| {
    crate::vcs_store::rebuild(state, repository);
    made[1].node
  });
  let rebuilt = until(&daemon, move |state| {
    !state.vcs_stores.rebuilding(repository)
  });
  let head = crate::daemon::observe_first(&daemon, move |state| head(state, root));
  daemon.stop();
  assert!(landed, "the task's run landed a changeset at a sequence");
  assert!(forgotten, "the dropped run's rows forgotten");
  assert_eq!(abandoned, 1);
  assert_eq!(
    first,
    Some(named + 2),
    "the push's entry names its run, past the abandoned sequence"
  );
  assert!(rebuilt, "still rebuilding after {TASK_WAIT:?}");
  assert_eq!(head, Some(tip), "the rebuild replayed the push's run");
}

/// Main 01a20182's (ii) of 2026-11-22 05:01 (w-interop's whole-history push of hg: its keeping fit its repository's
/// ceiling, but no step could run in what was left, and it waited for room that could never come). Do: on an audit
/// shard, its ceiling 1,000 bytes (`vcs_share::wait::TEST_CEILING`), size a push's need holding 100 bytes and keeping
/// 400 more, its widest whole text first 500 bytes, then 501. Expect the need admitted within the ceiling where keeping
/// and the widest text fit it (1,000), and the push refused in the typed words that it could never be taken
/// (`PAST_CEILING`) where they pass it by a byte. Red before: the second admitted the ceiling, its step left to wait.
#[test]
fn a_push_whose_keeping_and_its_widest_step_pass_its_repositorys_ceiling_is_refused_at_once() {
  crate::test_store::run_on_stored_shard(|| async move {
    crate::repository::svn_commit::tests::on(|state| {
      crate::vcs_share::wait::TEST_CEILING.with(|ceiling| ceiling.set(1_000));
      let fits = super::need_of(state, (100, 400, 500), 2_000);
      let passes = super::need_of(state, (100, 400, 501), 2_000);
      crate::vcs_share::wait::TEST_CEILING.with(|ceiling| ceiling.set(0));
      assert_eq!(fits.ok(), Some(1_000));
      assert_eq!(passes.err(), Some(super::past_ceiling()));
    });
  });
}

/// Decodes a bundle2 push reply into `(part_kind, message_param)` pairs for error assertions.
fn error_parts(bytes: &[u8]) -> Vec<(Vec<u8>, Option<Vec<u8>>)> {
  let bundle = Bundle2::decode(bytes, &mut room()).unwrap();
  bundle
    .top_level()
    .map(|(_, part)| {
      (
        part.kind.to_vec(),
        part.param(b"message").map(<[u8]>::to_vec),
      )
    })
    .collect()
}

/// Encodes a bundle2 push stream carrying `check:heads` (`expected_heads`) and `changegroup` (`part`).
fn bundle2_push(expected_heads: &[Node], part: &ChangegroupPart) -> Vec<u8> {
  use slates_hg::bundle2::{Event, Param, Part};
  let mut heads_payload = Vec::with_capacity(expected_heads.len() * 20);
  for node in expected_heads {
    heads_payload.extend_from_slice(node);
  }
  let stream = Bundle2 {
    params: Vec::new(),
    parts: vec![
      Part {
        kind: b"CHECK:HEADS",
        id: 0,
        params: Vec::new(),
        mandatory_params: 0,
        depth: 0,
      },
      Part {
        kind: b"CHANGEGROUP",
        id: 1,
        params: vec![Param {
          key: b"version",
          value: b"03",
        }],
        mandatory_params: 1,
        depth: 0,
      },
    ],
    events: vec![
      Event::Open(0),
      Event::Chunk(&heads_payload),
      Event::Close,
      Event::Open(1),
      Event::Chunk(&part.payload),
      Event::Close,
    ],
  };
  let mut out = Vec::new();
  stream.encode(&mut out).unwrap();
  out
}

/// Opens a competing content-store stage on `green` at `sequence` with a distinct manifest so a concurrent push's
/// `AheadHold` targeting the same green and sequence hits a real `ContentRefusal::StaleStage`.
fn stage_competing_increment(state: &mut ShardState, green: DbVolumeId, sequence: u64) {
  let payload = b"competing concurrent push increment";
  let extent = crate::merge_origin::inputs_extent(0, payload);
  let archive = crate::merge_origin::inputs_manifest_archive_of(
    vec![extent],
    u64::try_from(payload.len()).unwrap(),
    0,
    crate::merge_service::archive_page(state),
  );
  let opened = state.held_content.stage_fetched(
    &mut crate::content_holder::hold_space(&mut state.store),
    slates_db::register::ObjectId(green.bytes),
    slates_cluster::content::Placed { sequence },
    &archive,
  );
  assert!(
    matches!(opened, Ok(Some(_))),
    "expected a live competing stage, got {opened:?}"
  );
}

/// Red-team `rt1-hg-claude` (`push_race_wrong_refusal.sh`, AC-HG.5): do open a competing content-store stage on a
/// repository's default branch green at `base_version + 1` (producing a real `ContentRefusal::StaleStage` during
/// `held_ahead`), then push stock `push-plain` through `super::unbundle`. Expect a bundle2 `ERROR:PUSHRACED` reply
/// with stock 7.2's `"remote repository changed while pushing - please try again"`, never the capacity `UNHELD`
/// `ERROR:ABORT`, and no commit landed.
#[test]
fn a_competing_stage_during_hg_push_answers_error_pushraced() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let (hg, made) = rebuilt_on(&daemon, "stale-stage-race", (&[1], 1));
  let (repository, root, pushed_node) = (hg.repository, hg.root, made[3].node);
  let version = crate::daemon::observe_first(&daemon, move |state| {
    let version = state.db.partition().green_head(root);
    stage_competing_increment(state, root, version + 1);
    version
  });
  let (sent, got) = std::sync::mpsc::sync_channel(1);
  crate::daemon::observe_first(&daemon, move |_state| {
    let task = slates_rt::futures::spawn(async move {
      let principal = owner();
      let heads = HeadsArgument::Force;
      let mut admission = room();
      let outcome = super::unbundle(
        repository,
        (&principal, &heads, &fixture!("push-plain.hg")[..]),
        &mut admission,
      )
      .await;
      let _ = sent.send(outcome);
    })
    .unwrap();
    slates_rt::futures::detach(task).unwrap();
  });
  let outcome = got.recv_timeout(TASK_WAIT).unwrap();
  let (after_version, held_pushed) = crate::daemon::observe_first(&daemon, move |state| {
    let hg = Hg { repository, root };
    (
      state.db.partition().green_head(root),
      hg.holds(state, &pushed_node),
    )
  });
  daemon.stop();
  let Some(Outcome::Refused(reply)) = outcome else {
    panic!("expected refused push, got {outcome:?}");
  };
  let parts = error_parts(&encoded(&reply));
  assert_eq!(
    parts,
    vec![(
      b"ERROR:PUSHRACED".to_vec(),
      Some(slates_hg::push::check::RACED.to_vec()),
    )]
  );
  assert_eq!((after_version, held_pushed), (version, false));
  let Outcome::Refused(capacity_reply) = super::hold_refused_outcome(super::HoldRefusal::Capacity)
  else {
    panic!("expected capacity refusal outcome");
  };
  assert_eq!(
    error_parts(&encoded(&capacity_reply)),
    vec![(b"ERROR:ABORT".to_vec(), Some(super::UNHELD.to_vec()))],
  );
}

/// Red-team `rt1-hg-claude` (`push_race_wrong_refusal.sh`, AC-HG.5): do launch two concurrent `super::unbundle` pushes
/// carrying divergent children of the same head on one daemon shard. Expect one winner, one loser answered with bundle2
/// `ERROR:PUSHRACED` (`"remote repository changed while pushing - please try again"`, never `UNHELD`), and exactly one
/// head on `default`.
#[test]
fn concurrent_divergent_hg_pushes_answer_loser_error_pushraced() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let commits: [Commit; 3] = [
    ("seed", "seed.txt", b"seed\n", None, "default"),
    ("left", "left.txt", b"left\n", Some(0), "default"),
    ("right", "right.txt", b"right\n", Some(0), "default"),
  ];
  let made = history_of(&commits);
  let left_bundle = bundle2_push(&[made[0].node], &changegroup(&made, &[1]));
  let right_bundle = bundle2_push(&[made[0].node], &changegroup(&made, &[2]));
  let (seed_node, left_node, right_node) = (made[0].node, made[1].node, made[2].node);
  let seed = Unbundle {
    parts: vec![taken(0, Asks::Changegroup(changegroup(&made, &[0])))],
  };
  let hg = made_and_pushed_on(&daemon, "concurrent-race", seed);
  let (repository, root) = (hg.repository, hg.root);
  let (sent, got) = std::sync::mpsc::sync_channel(2);
  let spawn_push = move |bundle: Vec<u8>, tx: std::sync::mpsc::SyncSender<Option<Outcome>>| {
    let task = slates_rt::futures::spawn(async move {
      let principal = owner();
      let heads = HeadsArgument::Force;
      let mut admission = room();
      let outcome =
        super::unbundle(repository, (&principal, &heads, &bundle), &mut admission).await;
      let _ = tx.send(outcome);
    })
    .unwrap();
    slates_rt::futures::detach(task).unwrap();
  };
  let tx_left = sent.clone();
  crate::daemon::observe_first(&daemon, move |_state| {
    spawn_push(left_bundle, tx_left);
    spawn_push(right_bundle, sent);
  });
  let first = got.recv_timeout(TASK_WAIT).unwrap();
  let second = got.recv_timeout(TASK_WAIT).unwrap();
  let (final_head, line_count) = crate::daemon::observe_first(&daemon, move |state| {
    let lines = state
      .db
      .partition()
      .repositories()
      .branches(repository, LINE_TAG)
      .count();
    (head(state, root), lines)
  });
  daemon.stop();
  let outcomes = [first, second];
  let accepted = outcomes
    .iter()
    .filter(|outcome| matches!(outcome, Some(Outcome::Accepted(_))))
    .count();
  let refused: Vec<&Reply> = outcomes
    .iter()
    .filter_map(|outcome| match outcome {
      Some(Outcome::Refused(reply)) => Some(reply),
      _ => None,
    })
    .collect();
  assert_eq!((accepted, refused.len(), line_count), (1, 1, 1));
  assert!(
    final_head == Some(left_node) || final_head == Some(right_node),
    "expected one winner head past {}, got {final_head:?}",
    hex(&seed_node)
  );
  let parts = error_parts(&encoded(refused[0]));
  assert_eq!(
    parts,
    vec![(
      b"ERROR:PUSHRACED".to_vec(),
      Some(slates_hg::push::check::RACED.to_vec()),
    )]
  );
}

/// Builds a single-changeset changegroup 03 with explicit `claimed_node` and `parent` for corrupt/dangling-node tests.
fn single_changeset_changegroup(claimed_node: Node, parent: Node, text: &[u8]) -> ChangegroupPart {
  let mut delta_bytes = Vec::new();
  delta::encode_full_text(text, &mut delta_bytes).unwrap();
  let group = Changegroup {
    version: Version::V03,
    revisions: vec![full_text(claimed_node, parent, claimed_node, &delta_bytes)],
    changelog: 0..1,
    manifests: 1..1,
    trees: Vec::new(),
    files: Vec::new(),
  };
  let mut payload = Vec::new();
  group.encode(&mut payload).unwrap();
  ChangegroupPart {
    version: Version::V03,
    changesets: None,
    target_phase: None,
    tree_manifests: false,
    payload,
  }
}

/// Asserts that `message` contains every 40-char lowercase hex node in `expected_hex` and contains no Rust `Debug`
/// decimal byte array (`[b0, b1, ...]`).
fn assert_hex_wire_refusal(message: &[u8], expected_nodes: &[Node]) {
  let text = String::from_utf8_lossy(message);
  assert!(
    !text.contains('['),
    "wire refusal leaked Rust Debug array formatting: {text}"
  );
  for node in expected_nodes {
    let expected = hex(node);
    assert!(
      text.contains(&expected),
      "wire refusal missing 40-hex node {expected}: {text}"
    );
    let decimal = format!("{node:?}");
    assert!(
      !text.contains(&decimal),
      "wire refusal leaked decimal byte array {decimal}: {text}"
    );
  }
}

/// Verifies every node-carrying `Unverified`, `Unindexed`, and `WorkRefused` formatter renders 40-char lowercase hex
/// node IDs without Rust `Debug` decimal byte arrays.
fn assert_formatted_hex_refusals(orphan_node: Node, stranger: Node) {
  let unverified_cases = [
    (
      slates_hg::push::verify::Unverified::UnknownDeltaBase {
        log: slates_hg::push::verify::LogOf::Manifests,
        node: orphan_node,
        base: stranger,
      },
      vec![orphan_node, stranger],
    ),
    (
      slates_hg::push::verify::Unverified::UnknownLink {
        log: slates_hg::push::verify::LogOf::File(b"a.txt".to_vec()),
        node: orphan_node,
        link: stranger,
      },
      vec![orphan_node, stranger],
    ),
    (
      slates_hg::push::verify::Unverified::MissingManifest {
        changeset: orphan_node,
        manifest: stranger,
      },
      vec![orphan_node, stranger],
    ),
    (
      slates_hg::push::verify::Unverified::MissingFile {
        path: b"a.txt".to_vec(),
        node: stranger,
      },
      vec![stranger],
    ),
    (
      slates_hg::push::verify::Unverified::Node {
        log: slates_hg::push::verify::LogOf::Changelog,
        node: orphan_node,
        fault: node::Refusal::CollisionAttack(node::CollisionAttack { sha1: stranger }),
      },
      vec![orphan_node, stranger],
    ),
    (
      slates_hg::push::verify::Unverified::Changegroup(slates_hg::changegroup::Refusal::Delta {
        node: stranger,
        refusal: delta::Refusal::Undecodable { at: 4 },
      }),
      vec![stranger],
    ),
  ];
  for (fault, nodes) in &unverified_cases {
    assert_hex_wire_refusal(&super::unverified_words(fault), nodes);
  }
  for fault in [
    slates_hg::push::commit::Unindexed::Index(slates_hg::index::Refused::MissingParent {
      node: stranger,
    }),
    slates_hg::push::commit::Unindexed::Index(slates_hg::index::Refused::MissingLink {
      node: stranger,
    }),
  ] {
    assert_hex_wire_refusal(&super::unindexed_words(&fault), &[stranger]);
  }
  for (work_fault, expected) in [
    (
      slates_hg::push::tree::WorkRefused::Layout(
        slates_hg::push::tree::LayoutRefusal::MissingChangeset { node: stranger },
      ),
      stranger,
    ),
    (
      slates_hg::push::tree::WorkRefused::Layout(
        slates_hg::push::tree::LayoutRefusal::MissingManifest { node: orphan_node },
      ),
      orphan_node,
    ),
  ] {
    assert_hex_wire_refusal(&super::work_refused_words(&work_fault), &[expected]);
  }
}

/// Red-team `rt1-hg-claude` (`fuzz_corrupt-node.txt`, AC-HG.9): do push a bundle with a corrupt changeset node hash
/// and a bundle with a dangling unknown parent through the driver, and format node-carrying `Unverified`, `Unindexed`,
/// and `WorkRefused` refusals. Expect every refusal's message to render 40-char lowercase hex node IDs in plain
/// English, never Rust `Debug` decimal byte arrays like `[198, 103, 136, ...]`.
#[test]
fn corrupt_node_and_dangling_parent_wire_refusals_format_40_hex_nodes() {
  crate::test_store::run_on_stored_shard(|| async move {
    let hg = Hg::made("hex-refusal").await;
    let made = rebuilt(&hg, (&[1], 1)).await;
    let mut corrupt_node = made[3].node;
    corrupt_node[0] ^= 0xff;
    let corrupt_bundle = bundle2_push(
      &[made[1].node],
      &single_changeset_changegroup(corrupt_node, made[1].node, &made[3].text),
    );
    let corrupt_outcome = pushed_bytes(&hg, &corrupt_bundle).await;
    let Outcome::Refused(corrupt_reply) = corrupt_outcome else {
      panic!("expected corrupt node refusal, got {corrupt_outcome:?}");
    };
    let corrupt_parts = error_parts(&encoded(&corrupt_reply));
    let corrupt_msg = corrupt_parts[0].1.as_deref().expect("abort message");
    assert_eq!(corrupt_parts[0].0, b"ERROR:ABORT");
    assert_hex_wire_refusal(corrupt_msg, &[corrupt_node, made[3].node]);

    let stranger: Node = [
      198, 103, 136, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17,
    ];
    let orphan_node = node::compute(&stranger, &NULL_NODE, &made[3].text).unwrap();
    let orphan_bundle = bundle2_push(
      &[made[1].node],
      &single_changeset_changegroup(orphan_node, stranger, &made[3].text),
    );
    let orphan_outcome = pushed_bytes(&hg, &orphan_bundle).await;
    let Outcome::Refused(orphan_reply) = orphan_outcome else {
      panic!("expected unknown parent refusal, got {orphan_outcome:?}");
    };
    let orphan_parts = error_parts(&encoded(&orphan_reply));
    let orphan_msg = orphan_parts[0].1.as_deref().expect("abort message");
    assert_eq!(orphan_parts[0].0, b"ERROR:ABORT");
    assert_hex_wire_refusal(orphan_msg, &[orphan_node, stranger]);
    assert_formatted_hex_refusals(orphan_node, stranger);
  });
}

/// Builds a synthetic nested file path of exact byte length `len` using path characters only.
fn path_of_len(len: usize) -> Vec<u8> {
  let mut path = Vec::with_capacity(len);
  while path.len().saturating_add(4) < len {
    path.extend_from_slice(b"dir/");
  }
  while path.len() < len {
    path.push(b'f');
  }
  assert_eq!(path.len(), len);
  path
}

/// Encodes `words` into a real bundle2 `ERROR:ABORT` reply, decodes it back, and verifies the
/// 255-byte parameter cap holds while every expected 40-hex node ID stays complete and untruncated.
fn assert_bundle2_abort_preserves_hex(words: Vec<u8>, expected_nodes: &[Node]) {
  let reply = Reply::refused(&[], &super::abort(words));
  let parts = error_parts(&encoded(&reply));
  assert_eq!(parts.len(), 1);
  assert_eq!(parts[0].0, b"ERROR:ABORT");
  let message = parts[0].1.as_deref().expect("abort message");
  assert!(
    message.len() <= 255,
    "bundle2 parameter exceeded 255 bytes: {}",
    message.len()
  );
  assert_hex_wire_refusal(message, expected_nodes);
}

/// Post-review blocker 1 (AC-HG.9): do encode file-path wire refusals at path lengths 119, 120,
/// 210, and 1024 bytes through the real bundle2 `Reply::refused` encoder. Expect every encoded
/// `ERROR:ABORT` `message` parameter (`<= 255` bytes) to preserve ALL 40-char lowercase hex node
/// IDs complete and untruncated regardless of filename length.
#[test]
fn long_filename_wire_refusals_preserve_both_40_hex_nodes_within_bundle2_limit() {
  let claimed: Node = [
    0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b,
    0x0c, 0x0d, 0x0e, 0x0f,
  ];
  let computed: Node = [
    0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xa0, 0xb1, 0xc2, 0xd3, 0xe4, 0xf5, 0x16,
    0x27, 0x38, 0x49, 0x5a,
  ];
  for len in [119usize, 120, 210, 1024] {
    let path = path_of_len(len);
    let cases = [
      (
        slates_hg::push::verify::Unverified::Node {
          log: slates_hg::push::verify::LogOf::File(path.clone()),
          node: claimed,
          fault: node::Refusal::Mismatch { claimed, computed },
        },
        vec![claimed, computed],
      ),
      (
        slates_hg::push::verify::Unverified::Node {
          log: slates_hg::push::verify::LogOf::File(path.clone()),
          node: claimed,
          fault: node::Refusal::CollisionAttack(node::CollisionAttack { sha1: computed }),
        },
        vec![claimed, computed],
      ),
      (
        slates_hg::push::verify::Unverified::UnknownParent {
          log: slates_hg::push::verify::LogOf::File(path.clone()),
          node: claimed,
          parent: computed,
        },
        vec![claimed, computed],
      ),
      (
        slates_hg::push::verify::Unverified::UnknownDeltaBase {
          log: slates_hg::push::verify::LogOf::File(path.clone()),
          node: claimed,
          base: computed,
        },
        vec![claimed, computed],
      ),
      (
        slates_hg::push::verify::Unverified::UnknownLink {
          log: slates_hg::push::verify::LogOf::File(path.clone()),
          node: claimed,
          link: computed,
        },
        vec![claimed, computed],
      ),
      (
        slates_hg::push::verify::Unverified::NotWhole {
          log: slates_hg::push::verify::LogOf::File(path.clone()),
          node: claimed,
        },
        vec![claimed],
      ),
      (
        slates_hg::push::verify::Unverified::Flags {
          log: slates_hg::push::verify::LogOf::File(path.clone()),
          node: claimed,
          flags: 0x0001,
        },
        vec![claimed],
      ),
      (
        slates_hg::push::verify::Unverified::Delta {
          log: slates_hg::push::verify::LogOf::File(path.clone()),
          node: claimed,
          fault: delta::Refusal::Undecodable { at: 4 },
        },
        vec![claimed],
      ),
      (
        slates_hg::push::verify::Unverified::FileRevision {
          path: path.clone(),
          node: claimed,
          fault: slates_hg::filerev::Refusal::Unclosed,
        },
        vec![claimed],
      ),
      (
        slates_hg::push::verify::Unverified::MissingFile {
          path,
          node: claimed,
        },
        vec![claimed],
      ),
    ];
    for (fault, expected_nodes) in &cases {
      assert_bundle2_abort_preserves_hex(super::unverified_words(fault), expected_nodes);
    }
    let long_path_str = String::from_utf8(path_of_len(len)).unwrap();
    let object_id = slates_merge::push::ObjectKey::new(&claimed).unwrap();
    let work_fault =
      slates_hg::push::tree::WorkRefused::Push(slates_merge::push::PushRefused::Object {
        path: long_path_str,
        id: object_id,
        why: slates_merge::push::Unavailable::Missing,
      });
    assert_bundle2_abort_preserves_hex(super::work_refused_words(&work_fault), &[claimed]);
  }
}

/// Post-review cleanliness fix (AC-HG.5, no-hidden-flow-control): do encode all three
/// `HoldRefusal` outcomes (`Raced`, `Capacity`, `Corrupt`) into bundle2 replies. Expect `Raced`
/// alone to emit `ERROR:PUSHRACED` with stock 7.2's `RACED` message, `Capacity` to emit
/// `ERROR:ABORT` with `UNHELD`, and `Corrupt` to emit a non-retryable `ERROR:ABORT` with
/// `HOLD_CORRUPT` (never `ERROR:PUSHRACED`).
#[test]
fn hold_refused_outcome_maps_only_race_to_pushraced_and_corrupt_to_abort() {
  let decode = |refusal: super::HoldRefusal| {
    let Outcome::Refused(reply) = super::hold_refused_outcome(refusal) else {
      panic!("expected refused outcome for {refusal:?}");
    };
    error_parts(&encoded(&reply))
  };
  assert_eq!(
    decode(super::HoldRefusal::Raced),
    vec![(
      b"ERROR:PUSHRACED".to_vec(),
      Some(slates_hg::push::check::RACED.to_vec()),
    )]
  );
  assert_eq!(
    decode(super::HoldRefusal::Capacity),
    vec![(b"ERROR:ABORT".to_vec(), Some(super::UNHELD.to_vec()))]
  );
  assert_eq!(
    decode(super::HoldRefusal::Corrupt),
    vec![(b"ERROR:ABORT".to_vec(), Some(super::HOLD_CORRUPT.to_vec()))]
  );
}

/// A push's wait for room ends typed when its sleep is refused (main 01a20182's commit-2 list: the room wait dropped the
/// sleep's refusal, so it turned again at once and spun its shard through the wait's patience). Do: on a store-backed
/// daemon, make a Mercurial repository; from a task on its shard, poll a wait for room past the repository's room now,
/// with a waker that is no task's, so its sleep is refused (`RtError::NotOnShardThread`). Expect: the first poll
/// answers the wait ended by that refusal, within its first turn, counted once. Red before: the poll turned the wait
/// again at once for its whole patience, past the watchdog's window.
#[test]
fn a_rooms_wait_whose_sleep_is_refused_ends_at_once_with_the_refusal() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let (id, _) = crate::test_store::create_on(
    &daemon,
    0,
    &owner(),
    ("room-wait", VcsTool::Mercurial, ObjectFormat::Sha1, "main"),
  );
  let (polled, spent, counted) = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      let room =
        crate::state::with_state(|state| crate::vcs_share::room(state, id).bytes).unwrap_or(0);
      let mut wait = std::pin::pin!(super::room_after_wait(id, room, None));
      let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
      let started = slates_rt::futures::now_ns();
      let polled = wait.as_mut().poll(&mut cx);
      let spent = slates_rt::futures::now_ns().saturating_sub(started);
      let counted = crate::state::with_state(|state| {
        state
          .refusals
          .get(super::INTAKE_ROOM_WAIT_SLEEP_REFUSED)
          .copied()
          .unwrap_or(0)
      })
      .unwrap_or(0);
      (polled, spent, counted)
    },
    TASK_WAIT,
  );
  daemon.stop();
  assert_eq!(
    polled,
    std::task::Poll::Ready(Some(Err(super::WaitEnded::SleepRefused(
      slates_rt::RtError::NotOnShardThread
    )))),
    "the wait ended by its sleep's refusal"
  );
  assert!(
    spent < crate::vcs_share::wait::PATIENCE_NS,
    "ended within its first turn, not after its patience: {spent} ns"
  );
  assert_eq!(counted, 1, "the refused sleep counted once");
}

/// Shape: the lines the moved-heads test pushes and then moves, each a line green of its own: enough that their works in
/// one landing step show (about 12.5 ms a green's work, debug, 2026-11-24), few enough that the red's one step stays
/// inside a debug build's watchdog window.
const MOVED_HEADS: usize = 32;

/// The moved-heads history: a root and [`MOVED_HEADS`] - 1 changesets on it, each a head of its own (so the push makes a
/// line green for each), then a child on each of those heads, which moves its line: the history, the first push's
/// revisions, and the second's.
fn moved_heads_history() -> (Vec<Made>, Vec<usize>, Vec<usize>) {
  let names: &'static [String] = Box::leak(
    (0..MOVED_HEADS)
      .map(|at| format!("head-{at}"))
      .chain((1..MOVED_HEADS).map(|at| format!("moved-{at}")))
      .collect::<Vec<_>>()
      .into_boxed_slice(),
  );
  let commits: Vec<Commit> = names
    .iter()
    .enumerate()
    .map(|(at, name)| {
      let parent = match at {
        0 => None,
        at if at < MOVED_HEADS => Some(0),
        at => Some(at + 1 - MOVED_HEADS),
      };
      (
        name.as_str(),
        name.as_str(),
        name.as_bytes(),
        parent,
        "default",
      )
    })
    .collect();
  (
    history_of(&commits),
    (0..MOVED_HEADS).collect(),
    (MOVED_HEADS..commits.len()).collect(),
  )
}

/// Goal 93, the landing spin's owed (1) (main's order of 2026-11-26: a push moving hundreds of existing heads did their
/// works in its landing's one step, since an update's green is a reader's and is not made ahead). Do: push a root and
/// [`MOVED_HEADS`] - 1 heads on it, each a line green; then push a child on each of those heads, which moves every line,
/// through the daemon's driver (`hg_push::unbundle`), the history's polls timed by the wall and by the thread's CPU.
/// Expect both pushes accepted; neither landing step doing a line's work itself (`repository.push.landing_step_works_most`
/// 0), each moved line's work judged before the step a slice at a time (`repository.push.update_slices` moved) and taken
/// by it (`repository.push.update_misses` 0). The shard's and the history's longest poll printed, for main's release
/// probe. Red before: the second push's step did 31 lines' works (`~/.local/state/w-hg-logs/2026-11-26-moved-heads-red.txt`).
#[test]
fn t_goal93_a_push_moving_many_heads_judges_their_works_ahead_of_its_landing_step() {
  let (made, first, second) = moved_heads_history();
  let first = crate::vcs_http::daemon_edge_tests::history_bundle(&made, &first);
  let second = crate::vcs_http::daemon_edge_tests::history_bundle(&made, &second);
  let seen = crate::test_store::run_on_stored_shard(move || {
    crate::vcs_store::svn_import::tests::cpu_timed(async move {
      let hg = Hg::made("moved-heads").await;
      let made = pushed_bytes_to(hg.repository, &first).await;
      let before = crate::repository::svn_commit::tests::on(|state| {
        let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
        count(crate::repository::push::LANDING_STEP_WORKS)
      });
      let moved = pushed_bytes_to(hg.repository, &second).await;
      let counted = crate::repository::svn_commit::tests::on(|state| {
        let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
        (
          count(crate::repository::push::LANDING_STEP_WORKS),
          count(crate::repository::push::UPDATE_SLICES),
          count(crate::repository::push::UPDATE_MISSES),
          count(crate::repository::push::LANDING_STEP_NS),
        )
      });
      let (longest_ns, polls) = crate::vcs_store::svn_import::tests::longest_poll();
      (made, moved, before, counted, longest_ns, polls)
    })
  });
  let (made, moved, before, (in_step, slices, misses, step_ns), longest_ns, polls) = seen;
  eprintln!(
    "moved heads: the landing step {} us at most, {in_step} works in it; the shard's longest poll {} us ({polls})",
    step_ns / 1000,
    longest_ns / 1000
  );
  assert!(matches!(made, Outcome::Accepted(_)), "{made:?}");
  assert!(matches!(moved, Outcome::Accepted(_)), "{moved:?}");
  assert_eq!(
    (before, in_step),
    (0, 0),
    "neither push's step did a line's work itself (the first's root line moved by its work judged ahead too)"
  );
  assert!(
    slices > 0,
    "the moved lines' works judged a slice at a time: {slices}"
  );
  assert_eq!(
    misses, 0,
    "every work judged ahead taken by the landing's step"
  );
}

/// Shape: the files a wide line's whole tree holds: enough that a whole tree a line shows in the landing's record.
const WIDE_TREE: usize = 200;
/// Shape: the wide-lines push's heads, each a line of its own past the first.
const WIDE_HEADS: usize = 32;
/// Shape: the bytes of versions the wide-lines push's landing record carried while each new line's work was built
/// eagerly (w-hg's probe of `apply_planned`, 2026-11-26, debug: 33 versions in 329,007 bytes, about 10 KB a line for a
/// one-file change): the red, which the owed pushes must stay far under.
const WIDE_EAGER_VERSIONS_BYTES: u64 = 329_007;

/// A history of `tree` changesets on `default`, each adding one file to the one before, then `heads` changesets on the
/// last, each adding a file of its own, each a head: the history and its every revision.
fn wide_history(tree: usize, heads: usize) -> (Vec<Made>, Vec<usize>) {
  let names: &'static [String] = Box::leak(
    (0..tree)
      .map(|at| format!("file-{at}"))
      .chain((0..heads).map(|at| format!("head-{at}")))
      .collect::<Vec<_>>()
      .into_boxed_slice(),
  );
  let commits: Vec<Commit> = names
    .iter()
    .enumerate()
    .map(|(at, name)| {
      let parent = match at {
        0 => None,
        at if at < tree => Some(at - 1),
        _ => Some(tree - 1),
      };
      (
        name.as_str(),
        name.as_str(),
        name.as_bytes(),
        parent,
        "default",
      )
    })
    .collect();
  let made = history_of(&commits);
  let all = (0..made.len()).collect();
  (made, all)
}

/// The lines of `repository` that owe their pushes (P2), each a new line a push made.
fn owing_lines(state: &ShardState, repository: RepositoryId) -> Vec<DbVolumeId> {
  state
    .db
    .partition()
    .repositories()
    .members_of(repository)
    .map(|member| member.green)
    .filter(|green| state.greens.is_owing(green))
    .collect()
}

/// A file as a green holds it: its path, and its length and hash, whether its bytes are held or named (A-887).
type HeldFile = (String, (u64, [u8; 32]));

/// What `green` reads, materialized: its head, its files (each as [`HeldFile`]) and its head's identity.
fn read_whole(state: &mut ShardState, green: DbVolumeId) -> (u64, Vec<HeldFile>, [u8; 32]) {
  let mut engine = state.greens.get_mut(&green).expect("materialized");
  let files = engine
    .files()
    .map(|(path, content)| (path, content.digest()))
    .collect();
  (engine.head(), files, engine.head_identity())
}

/// Goal 93, the landing spin's (2) and (3), closed by P2 for Mercurial (main's ruling (A) of 2026-11-26). Do: push a
/// history of [`WIDE_TREE`] changesets, each adding a file, and [`WIDE_HEADS`] heads on it, each a line; then read one
/// new line through the door (`green_ready::made_for`), the history's polls timed. Expect: the push accepted; every new
/// line owing its push, made in the landing's step with no work there (`repository.push.landing_step_works_most` 0,
/// `landing_step_creates_most` the new lines); the record's versions far under the eager build's
/// [`WIDE_EAGER_VERSIONS_BYTES`] (a tenth), since each new line's is its owed push's small record, not its tree; and the
/// line read made, its first read's wait counted (`merge.green.materialize_wait_ns_most`) and printed with the
/// shard's longest poll, for main's release probe.
#[test]
fn t_goal93_a_push_of_many_new_lines_records_each_as_its_owed_push_not_its_tree() {
  let (made, all) = wide_history(WIDE_TREE, WIDE_HEADS);
  let bundle = crate::vcs_http::daemon_edge_tests::history_bundle(&made, &all);
  let seen = crate::test_store::run_on_stored_shard(move || {
    crate::vcs_store::svn_import::tests::cpu_timed(async move {
      let hg = Hg::made("wide-lines").await;
      let pushed = pushed_bytes_to(hg.repository, &bundle).await;
      let (owing, counted) = crate::repository::svn_commit::tests::on(|state| {
        let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
        (
          owing_lines(state, hg.repository),
          (
            count(crate::repository::push::LANDING_STEP_WORKS),
            count(crate::repository::push::LANDING_STEP_CREATES),
            count(crate::repository::push::ENTRY_VERSIONS_BYTES_MOST),
          ),
        )
      });
      let mut pinned = crate::green_ready::Pinned::default();
      let made = match owing.first() {
        Some(green) => crate::green_ready::made_for(*green, &mut pinned).await,
        None => None,
      };
      let waited = crate::repository::svn_commit::tests::on(|state| {
        let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
        count(crate::green_ready::MATERIALIZE_WAIT_NS_MOST)
      });
      drop(pinned);
      let (longest_ns, polls) = crate::vcs_store::svn_import::tests::longest_poll();
      (
        pushed,
        owing.len(),
        counted,
        made,
        waited,
        longest_ns,
        polls,
      )
    })
  });
  let (pushed, owing, (works, creates, bytes), made, waited, longest_ns, polls) = seen;
  eprintln!(
    "wide lines: {owing} owing, {creates} made in the step, {works} works in it, {bytes} bytes of versions in its record; \
     a line's first read waited {} us for its build; the shard's longest poll {} us ({polls})",
    waited / 1000,
    longest_ns / 1000
  );
  assert!(matches!(pushed, Outcome::Accepted(_)), "{pushed:?}");
  assert_eq!(owing, WIDE_HEADS - 1, "every new line owes its push");
  assert_eq!(works, 0, "the landing's step did no line's work");
  assert_eq!(
    creates,
    u64::try_from(owing).unwrap(),
    "each new line made in the step, owing"
  );
  assert!(
    bytes < WIDE_EAGER_VERSIONS_BYTES / 10,
    "the record's versions no longer carry each line's tree: {bytes} bytes"
  );
  assert_eq!(made, Some(true), "the line read was made");
  assert!(waited > 0, "its first read's wait counted");
}

/// P2 for Mercurial's oracle (main's ruling (A) of 2026-11-26, requirement 3). Do: on a daemon over a segment and a
/// store, push a root and three heads on it to one repository, each head past the first a new line owing its push, and
/// to another the root and the first new line's head alone, which that repository's `default` moves to eagerly. Stop
/// the daemon and the store's owner and start both again, so the owed pushes come back by the recovery's replay of
/// their records (`slates_merge::push::DeferredPush`); then read the owed line naming that head through the door.
/// Expect: the line still owing after the restart, then made, and reading as the eager line: the same files and the
/// same head identity (its own head counts its versions from its own base, the line's version 0).
#[test]
fn an_owed_line_made_after_a_restart_reads_as_the_eager_line() {
  use crate::repository::store_tests::{anchor_of, daemon_over};
  let commits: &'static [Commit] = &[
    ("root", "a", b"alpha", None, "default"),
    ("one", "b", b"beta", Some(0), "default"),
    ("two", "c", b"gamma", Some(0), "default"),
    ("three", "d", b"delta", Some(0), "default"),
  ];
  let made = history_of(commits);
  let all = crate::vcs_http::daemon_edge_tests::history_bundle(&made, &[0, 1, 2, 3]);
  let instance = format!("hg-owed-restart-{}", std::process::id());
  let mut store = crate::test_store::TestStore::start("hg-owed-restart");
  let anchor = anchor_of(&instance);
  let daemon = daemon_over(&instance, (&anchor.0, &anchor.1), &store);
  daemon.bootstrap(true).unwrap();
  let owed = made_on(&daemon, "owed-lines");
  pushed_bundle_on(&daemon, &owed, all);
  let owing: Vec<(DbVolumeId, Option<Node>)> =
    crate::daemon::observe_first(&daemon, move |state| {
      owing_lines(state, owed.repository)
        .into_iter()
        .map(|green| (green, crate::vcs_store::hg_made::head_of(state, green)))
        .collect()
    });
  assert_eq!(
    owing.len(),
    3 - 1,
    "each head past the first a line owing its push"
  );
  // The line the eager repository is to hold: one owed line, by the head its push sets.
  let (line, head) = owing.first().copied().expect("an owed line");
  let head = head.expect("its owed push names its head");
  let at = made
    .iter()
    .position(|made| made.node == head)
    .expect("a head of the history");
  let eager = made_on(&daemon, "eager-line");
  let alone = crate::vcs_http::daemon_edge_tests::history_bundle(&made, &[0, at]);
  pushed_bundle_on(&daemon, &eager, alone);
  crate::daemon::observe_first(&daemon, |state| {
    crate::verbs::publish_shard(state).unwrap();
  });
  daemon.stop();
  store.restart_owner();
  let daemon = daemon_over(&instance, (&anchor.0, &anchor.1), &store);
  let read = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      let still = crate::repository::svn_commit::tests::on(|state| state.greens.is_owing(&line));
      let mut pinned = crate::green_ready::Pinned::default();
      let made = crate::green_ready::made_for(line, &mut pinned).await;
      let reads = crate::repository::svn_commit::tests::on(|state| {
        let owed = read_whole(state, line);
        let eager = read_whole(state, eager.root);
        (owed, eager)
      });
      (still, made, reads)
    },
    NAMED_PATIENCE,
  );
  daemon.stop();
  let (still, made, (owed, eager)) = read;
  assert!(still, "the line owes its push again after the restart");
  assert_eq!(made, Some(true), "made through the door");
  let paths: Vec<&str> = owed.1.iter().map(|(path, _)| path.as_str()).collect();
  assert_eq!(paths.len(), 2, "the root's file and the head's: {paths:?}");
  assert_eq!(owed.1, eager.1, "the same files");
  assert_eq!(owed.2, eager.2, "the same head identity");
}

/// P2 for Mercurial: a build dropped mid-way (main's ruling (A) of 2026-11-26, requirement 3; A-857's wait for room).
/// Do: push a root and two heads, the second a new line owing its push; read that line through the door with its first
/// build given a room of one byte, so the build is dropped past its room mid-way and begun again within the room that
/// comes. Expect: the line made, once (`merge.green.materialized` 1), after one wait (`merge.green.materialize_waited`
/// 1); its chain still the owed push's record alone (the dropped build named nothing); and it reads the files its head
/// checks out.
#[test]
fn an_owed_lines_build_dropped_mid_way_names_nothing_and_is_made_again() {
  let commits: &'static [Commit] = &[
    ("root", "a", b"alpha", None, "default"),
    ("one", "b", b"beta", Some(0), "default"),
    ("two", "c", b"gamma", Some(0), "default"),
  ];
  let made = history_of(commits);
  let bundle = crate::vcs_http::daemon_edge_tests::history_bundle(&made, &[0, 1, 2]);
  let seen = crate::test_store::run_on_stored_shard(move || async move {
    let hg = Hg::made("dropped-line").await;
    let pushed = pushed_bytes_to(hg.repository, &bundle).await;
    let line = crate::repository::svn_commit::tests::on(|state| owing_lines(state, hg.repository))
      .first()
      .copied();
    crate::green_ready::TEST_ROOMS.with(|rooms| rooms.borrow_mut().push_back(1));
    let mut pinned = crate::green_ready::Pinned::default();
    let made = match line {
      Some(green) => crate::green_ready::made_for(green, &mut pinned).await,
      None => None,
    };
    let after = crate::repository::svn_commit::tests::on(|state| {
      let files = line.map(|green| read_whole(state, green).1);
      let chain = line.map_or(0, |green| state.db.partition().green_chain(green).len());
      let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
      (
        count(crate::green_ready::MATERIALIZED),
        count(crate::green_ready::MATERIALIZE_WAITED),
        chain,
        files,
      )
    });
    (pushed, made, after)
  });
  let (pushed, made, (materialized, waited, chain, files)) = seen;
  assert!(matches!(pushed, Outcome::Accepted(_)), "{pushed:?}");
  assert_eq!(made, Some(true), "the line made");
  assert_eq!((materialized, waited), (1, 1), "made once, after one wait");
  assert_eq!(chain, 1, "its chain the owed push's record alone");
  let files: Vec<String> = files
    .unwrap_or_default()
    .into_iter()
    .map(|(path, _)| path)
    .collect();
  assert!(
    files.len() == 2
      && files
        .iter()
        .all(|path| path == "a" || path == "b" || path == "c"),
    "{files:?}"
  );
}

/// A-929's replica half (main's order of 2026-11-26: P2 for Mercurial on a fleet). Do: push a root and two heads, the
/// second a new line owing its push; make a holder's replica of that line as a holder's records make it (its source's
/// replica at the version it was made from, the owner's shipped versions applied; the line branched there; the owner's shipped
/// version 1, the line's owed push, applied, `merge_service::apply_inputs`), so the replica owes the push (the line made
/// from `default`'s empty root, a holder's replica of which is an empty green; a base laid out is the owner's tests' same
/// lend); begin its
/// build as a holder does (`replica_build::begin`) and wait for it; then make the owner's line through the door. Expect:
/// the replica made (`merge.replica_build.made` 1), none refused (`merge.replica_build.refused` 0), and its tree the
/// owner's: the same files and head identity. Red before: refused, since a holder lent no Mercurial layout.
#[test]
fn a_holders_replica_of_an_owed_line_is_made_and_reads_as_the_owners_line() {
  let commits: &'static [Commit] = &[
    ("root", "a", b"alpha", None, "default"),
    ("one", "b", b"beta", Some(0), "default"),
    ("two", "c", b"gamma", Some(0), "default"),
  ];
  let made = history_of(commits);
  let bundle = crate::vcs_http::daemon_edge_tests::history_bundle(&made, &[0, 1, 2]);
  let seen = crate::test_store::run_on_stored_shard(move || async move {
    use crate::repository::svn_commit::tests::on;
    let hg = Hg::made("replica-line").await;
    let pushed = pushed_bytes_to(hg.repository, &bundle).await;
    let line = on(|state| owing_lines(state, hg.repository))
      .first()
      .copied()
      .expect("an owed line");
    let key = crate::merge_service::replica_key(slates_db::register::ObjectId(line.bytes));
    let owes = on(|state| replica_owing(state, line));
    if let Err(why) = &owes {
      return (
        pushed,
        Err(why.clone()),
        (0, 0),
        None,
        (None, (Vec::new(), [0; 32])),
      );
    }
    let counted = replica_built(line, hg.repository).await;
    let mut pinned = crate::green_ready::Pinned::default();
    let owner_made = crate::green_ready::made_for(line, &mut pinned).await;
    let reads = on(|state| {
      let replica = state.merge.replicas.take_any(&key).map(|mut replica| {
        let files: Vec<HeldFile> = replica
          .files()
          .map(|(path, content)| (path, content.digest()))
          .collect();
        let read = (files, replica.head_identity());
        state.merge.replicas.put_back_any(&key, replica);
        read
      });
      let owner = read_whole(state, line);
      (replica, (owner.1, owner.2))
    });
    (pushed, owes, counted, owner_made, reads)
  });
  let (pushed, owes, (made, refused), owner_made, (replica, owner)) = seen;
  assert!(matches!(pushed, Outcome::Accepted(_)), "{pushed:?}");
  assert_eq!(owes, Ok(()), "the holder's replica owes the line's push");
  assert_eq!((made, refused), (1, 0), "the replica made, none refused");
  assert_eq!(owner_made, Some(true), "the owner's line made");
  let replica = replica.expect("the replica");
  assert_eq!(
    replica.0.len(),
    2,
    "the root's file and the head's: {:?}",
    replica.0
  );
  assert_eq!(replica, owner, "the replica's tree is the owner's");
}

/// A holder's replica of `line` made as a holder's records make it (A-929; its source's replica at the version it was
/// made from, an empty green for a push into an empty repository, and the owner's shipped version 1, the line's owed
/// push, applied, `merge_service::apply_inputs`), so the replica owes the push; why not, where it cannot be.
fn replica_owing(state: &mut ShardState, line: DbVolumeId) -> Result<(), String> {
  let key = crate::merge_service::replica_key(slates_db::register::ObjectId(line.bytes));
  let Some(slates_db::catalog::MemberOrigin::Branch { from, version }) = state
    .db
    .partition()
    .repositories()
    .member(line)
    .map(|member| member.origin)
  else {
    return Err("no branch origin".to_owned());
  };
  // A push into the empty repository makes its new lines from `default` at version 0, its empty root: the line's
  // version 0 is that root, so its replica there is a new green, as git's replica test makes one.
  if version != 0 {
    return Err(format!(
      "the line made at {from:?}'s version {version}, not its root"
    ));
  }
  state
    .merge
    .replicas
    .put_back_any(&key, slates_merge::engine::Green::new());
  let Some((inputs, _)) = crate::merge_service::shipped_for_test(state, line, 1) else {
    return Err("no shipped record".to_owned());
  };
  let Some(mut replica) = state.merge.replicas.take_any(&key) else {
    return Err("no replica".to_owned());
  };
  let applied = crate::merge_service::apply_inputs(&mut replica, &inputs, 1);
  let owes = !replica.is_materialized();
  state.merge.replicas.put_back_any(&key, replica);
  match (applied, owes) {
    (Ok(()), true) => Ok(()),
    other => Err(format!("applied, owing: {other:?}")),
  }
}

/// `line`'s replica build begun as a holder begins one (`replica_build::begin`) and waited for, within
/// [`NAMED_PATIENCE`]: the builds made and refused.
async fn replica_built(line: DbVolumeId, repository: RepositoryId) -> (u64, u64) {
  use crate::repository::svn_commit::tests::on;
  on(|state| {
    crate::replica_build::begin(state, slates_db::register::ObjectId(line.bytes), repository)
  });
  let deadline = std::time::Instant::now() + NAMED_PATIENCE;
  loop {
    let counted = on(|state| {
      let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
      (
        count(crate::replica_build::MADE),
        count(crate::replica_build::REFUSED),
      )
    });
    if counted != (0, 0) || std::time::Instant::now() > deadline {
      return counted;
    }
    slates_rt::futures::yield_now().await;
  }
}

/// Goal 93, the owed build's sibling (main 01a20182's ruling of 2026-11-28 04:44: a holder's replica build asked its
/// line's let-go texts one at a time too, `replica_build`'s `Layout::waited`). Do: push a history of [`WIDE_TREE`]
/// changesets, each adding a file, and one new line on it, owing its push; let every file revision's text go; make a
/// holder's replica of the line owing its push ([`replica_owing`]) and build it as a holder does ([`replica_built`]).
/// Expect: the replica made, none refused; its texts read back, many (non-vacuity: at least the tree's files); its asks
/// of them (`merge.replica_build.text_asks`) at most the batches the step's bytes allow over the texts' bytes, one more
/// for the first; and the changeset store asked at most two asks for each, and two for each changeset or manifest text
/// its layout read. Red before: two asks a text.
#[test]
fn t_goal93_a_holders_replica_asks_its_let_go_texts_a_batch_an_ask() {
  let (made, all) = wide_history(WIDE_TREE, 2);
  let bundle = crate::vcs_http::daemon_edge_tests::history_bundle(&made, &all);
  let seen = crate::test_store::run_on_stored_shard(move || async move {
    use crate::repository::svn_commit::tests::on;
    let hg = Hg::made("replica-batched").await;
    let pushed = pushed_bytes_to(hg.repository, &bundle).await;
    let line = on(|state| owing_lines(state, hg.repository))
      .first()
      .copied()
      .expect("an owed line");
    let (texts, owes) = on(|state| {
      let texts = file_texts_of(state, hg.repository);
      let identities: Vec<[u8; 32]> = texts.iter().map(|(identity, _)| *identity).collect();
      crate::vcs_store::name_holds::let_go_landed_texts(state, &identities);
      (texts, replica_owing(state, line))
    });
    let before = on(replica_asks_counted);
    let built = replica_built(line, hg.repository).await;
    let (after, batch) = on(|state| {
      (
        replica_asks_counted(state),
        crate::vcs_store::hg_view::text_bytes_a_step(state),
      )
    });
    (pushed, owes, built, texts, (before, after), batch)
  });
  let (pushed, owes, built, texts, (before, after), batch) = seen;
  let [read, asks, store_asks, layout_texts] = [0, 1, 2, 3].map(|at| after[at] - before[at]);
  let bytes: u64 = texts.iter().map(|(_, len)| len).sum();
  let batches = bytes.div_ceil(batch.max(1)) + 1;
  eprintln!(
    "replica batched texts: {} file revisions ({bytes} B), {read} read back in {asks} asks, {store_asks} store asks \
     ({layout_texts} layout texts); a batch {batch} B, {batches} batches at most",
    texts.len()
  );
  assert!(matches!(pushed, Outcome::Accepted(_)), "{pushed:?}");
  assert_eq!(owes, Ok(()), "the holder's replica owes the line's push");
  assert_eq!(built, (1, 0), "the replica made, none refused");
  assert!(
    read >= u64::try_from(WIDE_TREE).unwrap(),
    "the line's texts read back: {read}"
  );
  assert!(
    asks <= batches,
    "{asks} asks of {read} texts, at most {batches} batches"
  );
  assert!(
    store_asks <= 2 * (batches + layout_texts),
    "{store_asks} store asks for {read} texts and {layout_texts} layout texts, at most {} for {batches} batches",
    2 * (batches + layout_texts)
  );
}

/// The shard's counts of a replica build's file texts read back, its asks of them, the stream store's asks, and the
/// changeset and manifest texts its layout read (`hg_push::OWED_LOG_TEXTS_READ`, two wants each).
fn replica_asks_counted(state: &mut ShardState) -> [u64; 4] {
  let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
  [
    count(crate::replica_build::TEXTS_READ),
    count(crate::replica_build::TEXT_ASKS),
    count(crate::vcs_store::hg_view::STORE_ASKS),
    count(crate::repository::hg_push::OWED_LOG_TEXTS_READ),
  ]
}

/// Every file revision repository `id` holds: its bytes' identity (what a landing lets go, A-767 C1) and its text's
/// length.
fn file_texts_of(state: &ShardState, id: RepositoryId) -> Vec<([u8; 32], u64)> {
  let (content, store) = state.vcs_stores.mercurial_ref(id).expect("the store");
  let index = &store.index;
  let paths: Vec<Vec<u8>> = index.file_logs(content).map(<[u8]>::to_vec).collect();
  paths
    .iter()
    .flat_map(|path| {
      let log = Log::File(path);
      (0..index.len(content, log))
        .filter_map(move |rev| index.revision(content, log, rev))
        .map(|row| (row.bytes.0, row.len))
    })
    .collect()
}

/// The shard's counts of a line's owed build's file texts read back, its asks of them, the stream store's asks, and the
/// changeset and manifest texts its layout read (`hg_push::OWED_LOG_TEXTS_READ`, two wants each).
fn text_asks_counted(state: &ShardState) -> [u64; 4] {
  let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
  [
    count(crate::green_ready::MATERIALIZE_TEXTS_ASKED),
    count(crate::green_ready::MATERIALIZE_TEXT_ASKS),
    count(crate::vcs_store::hg_view::STORE_ASKS),
    count(crate::repository::hg_push::OWED_LOG_TEXTS_READ),
  ]
}

/// Goal 93, the incremental push's 12.2x (main 01a20182's rulings of 2026-11-28 03:44 and 03:47: a line's owed build
/// read 2,384 let-go texts back an ask each, a row's want and a text's, 4,780 store asks at about 1.25 ms of waiting
/// each). Do: push a history of [`WIDE_TREE`] changesets, each adding a file, and one new line on it, owing its push;
/// let every file revision's text go (`name_holds::let_go_landed_texts`; the landing lets them go already, so it frees
/// what is left, none here); read the line through the door. Expect: the
/// line made; its texts read back, many (non-vacuity: at least the tree's files); its asks of them at most the batches
/// the step's bytes allow (`hg_view::text_bytes_a_step`) over the texts' bytes, one more for the first, whatever its
/// length; and the changeset store asked at most two asks (a rows' want and a texts') for each, and two for each
/// changeset or manifest text its layout read. Red before: two asks a text, 406 store asks for 201 texts.
#[test]
fn t_goal93_an_owed_lines_let_go_texts_are_asked_a_batch_an_ask() {
  let (made, all) = wide_history(WIDE_TREE, 2);
  let bundle = crate::vcs_http::daemon_edge_tests::history_bundle(&made, &all);
  let seen = crate::test_store::run_on_stored_shard(move || async move {
    let hg = Hg::made("batched-texts").await;
    let pushed = pushed_bytes_to(hg.repository, &bundle).await;
    let (owing, texts, freed, before) = crate::repository::svn_commit::tests::on(|state| {
      let owing = owing_lines(state, hg.repository);
      let texts = file_texts_of(state, hg.repository);
      let identities: Vec<[u8; 32]> = texts.iter().map(|(identity, _)| *identity).collect();
      let freed = crate::vcs_store::name_holds::let_go_landed_texts(state, &identities);
      (owing, texts, freed, text_asks_counted(state))
    });
    let mut pinned = crate::green_ready::Pinned::default();
    let made = match owing.first() {
      Some(green) => crate::green_ready::made_for(*green, &mut pinned).await,
      None => None,
    };
    let (after, batch) = crate::repository::svn_commit::tests::on(|state| {
      (
        text_asks_counted(state),
        crate::vcs_store::hg_view::text_bytes_a_step(state),
      )
    });
    drop(pinned);
    (
      pushed,
      owing.len(),
      (texts, freed),
      made,
      (before, after),
      batch,
    )
  });
  let (pushed, owing, (texts, freed), made, (before, after), batch) = seen;
  let [read, asks, store_asks, layout_texts] = [0, 1, 2, 3].map(|at| after[at] - before[at]);
  let bytes: u64 = texts.iter().map(|(_, len)| len).sum();
  let batches = bytes.div_ceil(batch.max(1)) + 1;
  eprintln!(
    "batched texts: {owing} owing, {} file revisions ({bytes} B, {freed} B let go), {read} read back in {asks} asks, \
     {store_asks} store asks ({layout_texts} layout texts); a batch {batch} B, {batches} batches at most",
    texts.len()
  );
  assert!(matches!(pushed, Outcome::Accepted(_)), "{pushed:?}");
  assert_eq!(made, Some(true), "the line read was made");
  assert!(
    read >= u64::try_from(WIDE_TREE).unwrap(),
    "the line's texts read back: {read}"
  );
  assert!(
    asks <= batches,
    "{asks} asks of {read} texts, at most {batches} batches"
  );
  assert!(
    store_asks <= 2 * (batches + layout_texts),
    "{store_asks} store asks for {read} texts and {layout_texts} layout texts, at most {} for {batches} batches",
    2 * (batches + layout_texts)
  );
}

/// Shape: the files of [`t_goal93_a_lines_batches_hold_to_their_bound_and_ask_no_text_twice`] to a step's copy budget:
/// four a step, so a batch the rule holds to its bound takes several, on any machine's step (a debug shard on a loaded
/// Mac derived one of about 9 KB, an 8 KB file's, and batched one text an ask by the rule).
const SIZED_FILES_A_STEP: u64 = 4;

/// [`wide_history`] at sizes of its own: `tree` changesets on `default`, each adding a file of about `file_bytes` (its
/// name and number, repeated, once at least), then `heads` new lines on the last, each adding a file of its own.
fn sized_wide_history(tree: usize, heads: usize, file_bytes: usize) -> (Vec<Made>, Vec<usize>) {
  let names: &'static [String] = Box::leak(
    (0..tree)
      .map(|at| format!("file-{at}"))
      .chain((0..heads).map(|at| format!("head-{at}")))
      .collect::<Vec<_>>()
      .into_boxed_slice(),
  );
  let bodies: &'static [Vec<u8>] = Box::leak(
    names
      .iter()
      .enumerate()
      .map(|(at, name)| {
        let line = format!("{name} line {at}\n");
        line
          .repeat(file_bytes.checked_div(line.len()).unwrap_or(1).max(1))
          .into_bytes()
      })
      .collect::<Vec<_>>()
      .into_boxed_slice(),
  );
  let commits: Vec<Commit> = names
    .iter()
    .zip(bodies)
    .enumerate()
    .map(|(at, (name, body))| {
      let parent = match at {
        0 => None,
        at if at < tree => Some(at - 1),
        _ => Some(tree - 1),
      };
      (
        name.as_str(),
        name.as_str(),
        body.as_slice(),
        parent,
        "default",
      )
    })
    .collect();
  let made = history_of(&commits);
  let all = (0..made.len()).collect();
  (made, all)
}

/// The shard's counts of a line's owed build's file texts read back and its asks of them, and the batches' bound and
/// re-ask counts (`hg_push::TEXT_BATCH_PAST_BOUND`, `TEXT_BATCH_HELD_ASKED`).
fn batch_counted(state: &ShardState) -> [u64; 4] {
  let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
  [
    count(crate::green_ready::MATERIALIZE_TEXTS_ASKED),
    count(crate::green_ready::MATERIALIZE_TEXT_ASKS),
    count(crate::repository::hg_push::TEXT_BATCH_PAST_BOUND),
    count(crate::repository::hg_push::TEXT_BATCH_HELD_ASKED),
  ]
}

/// The shard's counts of the batches' stops (drained, the step's bytes, the room), the bytes they were held to (summed)
/// and the most let-go revisions one left unasked: printed with [`t_goal93_a_lines_batches_hold_to_their_bound_and_ask_no_text_twice`]'s
/// figures, so a run names the bound that held its batches.
fn batch_stops_counted(state: &ShardState) -> [u64; 5] {
  let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
  [
    count(crate::repository::hg_push::TEXT_BATCH_DRAINED),
    count(crate::repository::hg_push::TEXT_BATCH_STEP),
    count(crate::repository::hg_push::TEXT_BATCH_ROOM),
    count(crate::repository::hg_push::TEXT_BATCH_BOUND_BYTES),
    count(crate::repository::hg_push::TEXT_BATCH_LEFT_MOST),
  ]
}

/// Goal 93, the batch's two faults (main 01a20182's ruling of 2026-11-28 07:57: a bug fix's red first). Do: push a
/// history of [`WIDE_TREE`] changesets, each adding a file of a [`SIZED_FILES_A_STEP`]th of the shard's step
/// (`hg_view::text_bytes_a_step`), and a new line on it, owing its push;
/// let every file revision's text go; read the line through the door. Expect: the line made; its texts read back, many,
/// more than one an ask (non-vacuity: a real-sized line batches); no batch of more than one text whose bytes, the
/// waited revision's counted, pass its bound (`vcs.hg.text_batch_past_bound` 0); and no revision asked whose bytes were
/// at hand already (`vcs.hg.text_batch_held_asked` 0). Red before: the waited revision's length was not counted, and it
/// stayed in the queue, so a later batch asked it again.
#[test]
fn t_goal93_a_lines_batches_hold_to_their_bound_and_ask_no_text_twice() {
  let seen = crate::test_store::run_on_stored_shard(move || async move {
    use crate::repository::svn_commit::tests::on;
    let step = on(|state| crate::vcs_store::hg_view::text_bytes_a_step(state));
    let file_bytes = step.checked_div(SIZED_FILES_A_STEP).unwrap_or(1);
    eprintln!("batch faults: the shard's step {step} bytes, files of {file_bytes}");
    let (made, all) = sized_wide_history(WIDE_TREE, 2, usize::try_from(file_bytes).unwrap_or(1));
    let bundle = crate::vcs_http::daemon_edge_tests::history_bundle(&made, &all);
    let hg = Hg::made("batch-faults").await;
    let pushed = pushed_bytes_to(hg.repository, &bundle).await;
    let (owing, before) = on(|state| {
      let texts = file_texts_of(state, hg.repository);
      let identities: Vec<[u8; 32]> = texts.iter().map(|(identity, _)| *identity).collect();
      crate::vcs_store::name_holds::let_go_landed_texts(state, &identities);
      (owing_lines(state, hg.repository), batch_counted(state))
    });
    let mut pinned = crate::green_ready::Pinned::default();
    let made = match owing.first() {
      Some(green) => crate::green_ready::made_for(*green, &mut pinned).await,
      None => None,
    };
    let after = on(|state| batch_counted(state));
    let stops = on(|state| batch_stops_counted(state));
    drop(pinned);
    (pushed, made, before, after, stops)
  });
  let (pushed, made, before, after, stops) = seen;
  let [drained, step, room, bound_bytes, left_most] = stops;
  eprintln!(
    "batch stops: drained {drained}, step {step}, room {room}; bound bytes {bound_bytes} summed; left most {left_most}"
  );
  let [read, asks, past, held] = [0, 1, 2, 3].map(|at| after[at] - before[at]);
  eprintln!(
    "batch faults: {read} texts read back in {asks} asks; {past} past their bound, {held} asked again"
  );
  assert!(matches!(pushed, Outcome::Accepted(_)), "{pushed:?}");
  assert_eq!(made, Some(true), "the line read was made");
  assert!(
    read >= u64::try_from(WIDE_TREE).unwrap(),
    "the line's texts read back: {read}"
  );
  assert!(
    read > asks,
    "a real-sized line batches more than one text an ask: {read} in {asks}"
  );
  assert_eq!(
    (past, held),
    (0, 0),
    "no batch past its bound, no text asked twice"
  );
}

/// Starts a stored daemon with `shards` shards derived cleanly via `DaemonConfig::derive`.
fn w7_stored_daemon(name: &str, shards: u16) -> crate::test_store::StoredDaemon {
  let profile = crate::daemon::test_profile();
  let instance = format!("{name}-{}-{shards}", std::process::id());
  let config = crate::DaemonConfig::derive(&profile, &instance, Some(shards));
  let daemon = crate::test_store::StoredDaemon::start(
    name,
    &profile,
    config,
    crate::SegmentSource::Create { name: instance },
  )
  .expect("w7 stored daemon starts");
  daemon.bootstrap(true).expect("w7 stored daemon bootstraps");
  daemon
}

/// W7-HG-PUSH: Do: push a multi-commit, multi-file, multi-segment history onto a 4-shard stored
/// daemon with tight segment size so multiple batches and segments execute end-to-end.
/// Expect: push accepted, `HG_PUSH_ORIGIN_VERIFY_ITEMS == 0` (zero planned verification on shard
/// 0), `HG_PUSH_DISCARDED_BATCHES == 0` (zero discarded speculative batches), and non-vacuity
/// `COMPUTE_SCATTER_REMOTE_CHUNKS > 0` plus `SEGMENTS_LANDED >= 2`.
#[test]
fn w7_hg_multi_shard_push_zero_origin_verify_and_zero_discarded_batches() {
  let daemon = w7_stored_daemon("w7-multi", 4);
  let (pushed, origin_items, discarded, remote_chunks, segments) = crate::test_store::run_on_first(
    &daemon,
    || async move {
      use crate::repository::svn_commit::tests::on;
      let (made, all) = sized_wide_history(WIDE_TREE, 2, 16 << 10);
      let bundle = crate::vcs_http::daemon_edge_tests::history_bundle(&made, &all);
      let hg = Hg::made("w7-multi").await;
      let prev_seg = crate::repository::hg_run::TEST_SEGMENT_BYTES.replace(64 << 10);
      let before = on(|state| {
        let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
        (
          count(super::HG_PUSH_ORIGIN_VERIFY_ITEMS),
          count(super::HG_PUSH_DISCARDED_BATCHES),
          count(crate::xshard::COMPUTE_SCATTER_REMOTE_CHUNKS),
          count(crate::repository::hg_run::SEGMENTS_LANDED),
        )
      });
      let pushed = pushed_bytes_to(hg.repository, &bundle).await;
      crate::repository::hg_run::TEST_SEGMENT_BYTES.set(prev_seg);
      let after = on(|state| {
        let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
        (
          count(super::HG_PUSH_ORIGIN_VERIFY_ITEMS),
          count(super::HG_PUSH_DISCARDED_BATCHES),
          count(crate::xshard::COMPUTE_SCATTER_REMOTE_CHUNKS),
          count(crate::repository::hg_run::SEGMENTS_LANDED),
        )
      });
      (
        pushed,
        after.0 - before.0,
        after.1 - before.1,
        after.2 - before.2,
        after.3 - before.3,
      )
    },
    std::time::Duration::from_secs(60),
  );
  daemon.stop();
  assert!(matches!(pushed, Outcome::Accepted(_)), "{pushed:?}");
  assert_eq!(
    origin_items, 0,
    "multi-shard push must execute 0 verification items on shard 0"
  );
  assert_eq!(
    discarded, 0,
    "deterministic multi-shard push must discard 0 pipelined batches"
  );
  assert!(
    remote_chunks > 0,
    "non-vacuity: remote shards must execute compute chunks"
  );
  assert!(
    segments >= 2,
    "non-vacuity: multi-segment push must land >= 2 buffered segments (got {segments})"
  );
}

/// Observable outcome, stored file texts, and dispatch counters from one W7 parity push.
struct W7ParityRun {
  outcome: Outcome,
  texts: Vec<([u8; 32], u64)>,
  origin_items: u64,
  bulk_batches: u64,
  discarded: u64,
}

/// Runs `bundle` through a fresh stored daemon with `shard_count` shards (optionally disabling
/// `BulkPool` via [`crate::bulk_pool::TestInlineGuard`] to exercise the 0-worker inline path).
fn run_w7_parity_push(shard_count: u16, use_bulk_pool: bool, bundle: &[u8]) -> W7ParityRun {
  let daemon = w7_stored_daemon("w7-r8", shard_count);
  let bundle = bundle.to_vec();
  let res = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      use crate::repository::svn_commit::tests::on;
      let _inline = (!use_bulk_pool).then(crate::bulk_pool::TestInlineGuard::disable);
      let hg = Hg::made("w7-r8").await;
      let outcome = pushed_bytes_to(hg.repository, &bundle).await;
      let (texts, origin_items, bulk_batches, discarded) = on(|state| {
        let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
        (
          file_texts_of(state, hg.repository),
          count(super::HG_PUSH_ORIGIN_VERIFY_ITEMS),
          count(super::HG_PUSH_BULK_POOL_BATCHES),
          count(super::HG_PUSH_DISCARDED_BATCHES),
        )
      });
      W7ParityRun {
        outcome,
        texts,
        origin_items,
        bulk_batches,
        discarded,
      }
    },
    std::time::Duration::from_secs(60),
  );
  daemon.stop();
  res
}

/// Asserts non-vacuity and zero-discard dispatch counters for inline 1-shard, unified 1-shard,
/// and 4-shard runs.
fn assert_w7_parity_counters(inline: &W7ParityRun, one: &W7ParityRun, four: &W7ParityRun) {
  assert!(
    inline.origin_items > 0,
    "R8 non-vacuity: 0-worker 1-shard must run verification locally"
  );
  assert_eq!(
    inline.bulk_batches, 0,
    "0-worker 1-shard must dispatch 0 BulkPool batches"
  );
  let cpus = crate::daemon::test_profile().facts.cpus_at_once();
  if crate::bulk_pool::derived_workers(cpus, 1).get() > 0 {
    assert!(
      one.bulk_batches > 0,
      "R8 non-vacuity: 1-shard daemon must run verification on unified BulkPool"
    );
    assert_eq!(
      one.origin_items, 0,
      "1-shard daemon with BulkPool must run 0 verification items on shard 0"
    );
  } else {
    assert!(
      one.origin_items > 0,
      "R8 non-vacuity: single-core 1-shard must run verification locally"
    );
  }
  assert_eq!(
    four.origin_items, 0,
    "4-shard must run 0 verification items on shard 0"
  );
  assert_eq!((inline.discarded, one.discarded, four.discarded), (0, 0, 0));
}

/// W7-HG-PUSH / R8: Do: push the same history to a 0-worker inline 1-shard daemon
/// (`TestInlineGuard`), a unified 1-shard daemon (using derived `BulkPool` helpers when
/// `cpus_at_once > 1`), and a 4-shard daemon.
/// Expect: identical accepted outcomes and identical file texts stored across all three;
/// 0-worker 1-shard runs locally (`HG_PUSH_ORIGIN_VERIFY_ITEMS > 0`, `HG_PUSH_BULK_POOL_BATCHES == 0`);
/// unified 1-shard uses `BulkPool` with 0 shard-0 verify items when `derived_workers(cpus, 1) > 0`
/// (and degenerates locally on 1-core hosts); 4-shard runs 0 shard-0 verify items; zero discards.
#[test]
fn w7_hg_one_shard_vs_multi_shard_differential_parity() {
  let (made, all) = sized_wide_history(12, 2, 4 << 10);
  let bundle = crate::vcs_http::daemon_edge_tests::history_bundle(&made, &all);

  let inline = run_w7_parity_push(1, false, &bundle);
  let one = run_w7_parity_push(1, true, &bundle);
  let four = run_w7_parity_push(4, true, &bundle);

  assert!(
    matches!(inline.outcome, Outcome::Accepted(_)),
    "{:?}",
    inline.outcome
  );
  assert!(
    matches!(one.outcome, Outcome::Accepted(_)),
    "{:?}",
    one.outcome
  );
  assert!(
    matches!(four.outcome, Outcome::Accepted(_)),
    "{:?}",
    four.outcome
  );
  assert_eq!(
    inline.texts, four.texts,
    "R8: 1-shard inline and 4-shard must store identical file texts"
  );
  assert_eq!(
    one.texts, four.texts,
    "R8: 1-shard unified and 4-shard must store identical file texts"
  );
  assert_w7_parity_counters(&inline, &one, &four);
}

/// Helper verifying `named_push` bit-exact parity against serial BLAKE3 derive-key and
/// `PUSH_NAME_PARALLEL >= 1` on a `shards`-shard daemon.
fn assert_named_push_parallel_on_shards(label: &str, shards: u16) {
  let daemon = w7_stored_daemon(label, shards);
  let (got, expected, parallel_count) = crate::test_store::run_on_first(
    &daemon,
    || async move {
      use crate::repository::svn_commit::tests::on;
      let chunk = on(|state| state.store.content.chunk_bytes());
      let repo = RepositoryId {
        bytes: *b"w7-hg-name-repo!",
      };
      let bundle_len = chunk.saturating_mul(9).saturating_add(777);
      let bundle: Vec<u8> = (0..bundle_len)
        .map(|idx| u8::try_from((idx.wrapping_mul(31).wrapping_add(17)) & 0xff).unwrap_or(0))
        .collect();
      let mut ref_hasher = blake3::Hasher::new_derive_key(super::PUSH_NAME_CONTEXT);
      ref_hasher.update(&repo.bytes);
      ref_hasher.update(&bundle);
      let expected = *ref_hasher.finalize().as_bytes();
      let before = on(|state| {
        state
          .refusals
          .get(super::PUSH_NAME_PARALLEL)
          .copied()
          .unwrap_or(0)
      });
      let got = super::named_push(repo, &bundle).await;
      let after = on(|state| {
        state
          .refusals
          .get(super::PUSH_NAME_PARALLEL)
          .copied()
          .unwrap_or(0)
      });
      (got, expected, after - before)
    },
    std::time::Duration::from_secs(30),
  );
  daemon.stop();
  assert_eq!(
    got, expected,
    "{label}: parallel named_push must match serial BLAKE3 derive-key bit-exact"
  );
  assert!(
    parallel_count >= 1,
    "{label}: non-vacuity: PUSH_NAME_PARALLEL must increment on multi-subtree bundle"
  );
}

/// W7-HG-PUSH & R2 P3-5: Do: call `named_push` on a 4-shard daemon (and on a 1-shard daemon when
/// `BulkPool` derives `>= PUSH_NAME_WAVE_MIN` workers) over a multi-subtree bundle (`>= 8`
/// content windows) and compare against serial `blake3::Hasher::new_derive_key`.
/// Expect: bit-exact digest match and non-vacuity `PUSH_NAME_PARALLEL >= 1`.
#[test]
fn w7_hg_named_push_parallel_matches_serial_derive_key_bit_exact() {
  assert_named_push_parallel_on_shards("w7-name-4", 4);
  let cpus = crate::daemon::test_profile().facts.cpus_at_once();
  if crate::bulk_pool::derived_workers(cpus, 1).get() >= super::PUSH_NAME_WAVE_MIN {
    assert_named_push_parallel_on_shards("w7-name-1", 1);
  }
}

/// W7-HG-PUSH: Do: push a multi-segment history with single-rev tip files, multi-rev tip files,
/// and a later non-tip revision sharing exact content bytes with an earlier retained tip file.
/// Expect: push accepted, `SEGMENTS_LANDED >= 2`, `HG_PUSH_TIP_FILES_RETAINED > 0` (non-vacuity),
/// and `HG_PUSH_WORKBUILD_STORE_READS == 0` (zero `Store::text_slice` readbacks during `WorkBuild`).
#[test]
fn w7_hg_push_tip_retention_zero_workbuild_store_reads() {
  let daemon = w7_stored_daemon("w7-tip-retain", 4);
  let (pushed, segments, tip_retained, workbuild_reads) = crate::test_store::run_on_first(
    &daemon,
    || async move {
      use crate::repository::svn_commit::tests::on;
      let shared: &'static [u8] = Box::leak(
        b"shared-tip-content-block\n"
          .repeat(1200)
          .into_boxed_slice(),
      );
      let updated: &'static [u8] =
        Box::leak(b"updated-later-content\n".repeat(1200).into_boxed_slice());
      let pad_a: &'static [u8] = Box::leak(b"segment-filler-a\n".repeat(2400).into_boxed_slice());
      let pad_b: &'static [u8] = Box::leak(b"segment-filler-b\n".repeat(2400).into_boxed_slice());
      let pad_c: &'static [u8] = Box::leak(b"segment-filler-c\n".repeat(2400).into_boxed_slice());
      let commits: Vec<Commit> = vec![
        ("c0", "a-single-tip", shared, None, "default"),
        ("c1", "b-multi-tip", pad_a, Some(0), "default"),
        ("c2", "m-filler-1", pad_a, Some(1), "default"),
        ("c3", "m-filler-2", pad_b, Some(2), "default"),
        ("c4", "m-filler-3", pad_c, Some(3), "default"),
        // Non-tip revision of `z-later` shares exact ContentId with `a-single-tip` in a later
        // segment before being overwritten by `c7`, proving shared-window protection holds.
        ("c5", "z-later", shared, Some(4), "default"),
      ];
      let mut made = history_of(&commits);
      let multi_edit = edited(&made, 5, ("b-multi-tip", pad_b, pad_a), "c6");
      made.push(multi_edit);
      let shared_overwrite = edited(&made, 6, ("z-later", updated, shared), "c7");
      made.push(shared_overwrite);
      let all: Vec<usize> = (0..made.len()).collect();
      let bundle = crate::vcs_http::daemon_edge_tests::history_bundle(&made, &all);
      let hg = Hg::made("w7-tip-retain").await;
      let prev_seg = crate::repository::hg_run::TEST_SEGMENT_BYTES.replace(32 << 10);
      let before = on(|state| {
        let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
        (
          count(crate::repository::hg_run::SEGMENTS_LANDED),
          count(super::HG_PUSH_TIP_FILES_RETAINED),
          count(super::HG_PUSH_WORKBUILD_STORE_READS),
        )
      });
      let pushed = pushed_bytes_to(hg.repository, &bundle).await;
      crate::repository::hg_run::TEST_SEGMENT_BYTES.set(prev_seg);
      let after = on(|state| {
        let count = |name: &str| state.refusals.get(name).copied().unwrap_or(0);
        (
          count(crate::repository::hg_run::SEGMENTS_LANDED),
          count(super::HG_PUSH_TIP_FILES_RETAINED),
          count(super::HG_PUSH_WORKBUILD_STORE_READS),
        )
      });
      (
        pushed,
        after.0 - before.0,
        after.1 - before.1,
        after.2 - before.2,
      )
    },
    std::time::Duration::from_secs(60),
  );
  daemon.stop();
  assert!(matches!(pushed, Outcome::Accepted(_)), "{pushed:?}");
  assert!(
    segments >= 2,
    "non-vacuity: push must span >= 2 landed segments (got {segments})"
  );
  assert!(
    tip_retained > 0,
    "non-vacuity: HG_PUSH_TIP_FILES_RETAINED must increment for pushed tip files"
  );
  assert_eq!(
    workbuild_reads, 0,
    "WorkBuild must read 0 tip files back from slates-store (got {workbuild_reads})"
  );
}

/// W7-HG-PUSH (Fix #1): Do: arm `TEST_HOLD_LIST_LAND` so `PendingListLand`'s `disk.land` stays
/// parked while `WorkBuild` queries `slates-store` for let-go buffered segment rows (both on a
/// single push and on two concurrent divergent pushes). Expect: `WorkBuild` settles
/// `PendingListLand` before querying `slates-store`, so the single push is accepted (never
/// `ERROR:ABORT` / `WORK_TEXT_UNREAD`) and the concurrent loser deterministically answers
/// `ERROR:PUSHRACED` (never `ERROR:ABORT`), with non-vacuity `releases >= 3`.
#[test]
fn w7_hg_push_workbuild_store_read_settles_pending_list_land() {
  let (_store, daemon) = crate::test_store::audit_daemon_stored();
  let commits: [Commit; 3] = [
    ("seed", "seed.txt", b"seed\n", None, "default"),
    ("left", "left.txt", b"left\n", Some(0), "default"),
    ("right", "right.txt", b"right\n", Some(0), "default"),
  ];
  let made = history_of(&commits);
  let seed_bundle = crate::vcs_http::daemon_edge_tests::history_bundle(&made, &[0]);
  let left_bundle = bundle2_push(&[made[0].node], &changegroup(&made, &[1]));
  let right_bundle = bundle2_push(&[made[0].node], &changegroup(&made, &[2]));
  let (single_outcome, concurrent_outcomes, releases) = crate::test_store::run_on_first(
    &daemon,
    || async move {
      let hg = Hg::made("pending-list-land-race").await;
      let prev_hold = crate::repository::hg_run::TEST_HOLD_LIST_LAND.replace(true);
      let before_releases = crate::repository::hg_run::TEST_LIST_LAND_RELEASES.get();
      let single = pushed_bytes_to(hg.repository, &seed_bundle).await;
      let (sent, got) = std::sync::mpsc::sync_channel(2);
      for bundle in [left_bundle, right_bundle] {
        let tx = sent.clone();
        let repository = hg.repository;
        let task = slates_rt::futures::spawn(async move {
          let principal = owner();
          let heads = HeadsArgument::Force;
          let mut admission = room();
          let outcome =
            super::unbundle(repository, (&principal, &heads, &bundle), &mut admission).await;
          let _ = tx.send(outcome);
        })
        .unwrap();
        slates_rt::futures::detach(task).unwrap();
      }
      // Wait cooperatively on this shard until both concurrent pushes answer.
      let mut both = Vec::with_capacity(2);
      while both.len() < 2 {
        match got.try_recv() {
          Ok(outcome) => both.push(outcome),
          Err(std::sync::mpsc::TryRecvError::Empty) => slates_rt::futures::yield_now().await,
          Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
        }
      }
      crate::repository::hg_run::TEST_HOLD_LIST_LAND.set(prev_hold);
      let releases = crate::repository::hg_run::TEST_LIST_LAND_RELEASES
        .get()
        .saturating_sub(before_releases);
      (single, both, releases)
    },
    TASK_WAIT,
  );
  daemon.stop();
  assert!(
    matches!(single_outcome, Outcome::Accepted(_)),
    "single push with parked PendingListLand must settle before store readback, got {single_outcome:?}"
  );
  assert!(
    releases >= 3,
    "non-vacuity: parked PendingListLand must have been released for seed + both concurrent pushes (got {releases})"
  );
  let accepted = concurrent_outcomes
    .iter()
    .filter(|outcome| matches!(outcome, Some(Outcome::Accepted(_))))
    .count();
  let refused: Vec<&Reply> = concurrent_outcomes
    .iter()
    .filter_map(|outcome| match outcome {
      Some(Outcome::Refused(reply)) => Some(reply),
      _ => None,
    })
    .collect();
  assert_eq!(
    (accepted, refused.len()),
    (1, 1),
    "expected 1 accepted and 1 refused, got {concurrent_outcomes:?}"
  );
  assert_eq!(
    error_parts(&encoded(refused[0])),
    vec![(
      b"ERROR:PUSHRACED".to_vec(),
      Some(slates_hg::push::check::RACED.to_vec()),
    )],
    "concurrent loser must answer ERROR:PUSHRACED, never ERROR:ABORT"
  );
}

/// Builds one real pinned `HeldSegment` with a `KeptText` entry so landing it onto `slates-store`
/// writes `C`, `P`, and `T` rows under a freshly allocated repository sequence.
fn w7_make_held_segment(
  state: &mut ShardState,
  repository: RepositoryId,
  path: &[u8],
  node: Node,
  tag: u8,
) -> super::super::hg_run::HeldSegment {
  let written = vec![tag; 64];
  let payload = vec![tag.wrapping_add(1); 128];
  let payload_len = u64::try_from(payload.len()).unwrap();
  let segment = slates_hg::push::intake::PushSegment {
    slice: 0..payload_len,
    ranges: Vec::new(),
    texts: vec![slates_hg::push::intake::KeptText {
      path: path.to_vec(),
      node,
      identity: *blake3::hash(&payload).as_bytes(),
      len: payload_len,
      base: None,
      place: 0..payload_len,
    }],
    charged: payload_len,
    contents: Vec::new(),
  };
  let places: Vec<core::ops::Range<u64>> = core::iter::once(0..payload_len).collect();
  super::super::hg_run::segment_held(state, repository, &segment, (written, (payload, places)))
    .expect("daemon holds a changeset store")
    .expect("segment_held puts and pins all three sections")
}

/// W7-HG-PUSH (R1 P3): Do: land a real segment buffered via `land_held_buffered`, place the
/// completed `(held, true)` unread in `SegmentPipeline::out_rx`, and drop `SegmentPipeline`; also
/// place an unlanded `(held_err, false)` unread in a second `SegmentPipeline::out_rx` and drop it.
/// Expect: dropping the first `SegmentPipeline` releases its RAM holds and spawns `held.forget()`,
/// incrementing `RUN_ROWS_FORGOTTEN >= 3` with zero orphaned `C`/`P`/`T` rows left after
/// `disk.sync()`, and dropping the second releases its RAM holds and increments `SEGMENTS_UNLANDED`
/// by 1 without forgetting unrelated rows.
#[test]
fn w7_hg_segment_pipeline_drop_forgets_unread_completed_segment() {
  let daemon = w7_stored_daemon("w7-segpipe-drop", 2);
  let outcome = crate::test_store::run_on_first(
    &daemon,
    || async move {
      use crate::repository::svn_commit::tests::on;
      let hg = Hg::made("w7-segpipe-drop").await;
      let disk = on(|state| state.vcs_disk.clone()).expect("stored daemon has vcs_disk");
      let repo_u128 = u128::from_be_bytes(hg.repository.bytes);
      let orphan_path = b"orphan-segpipe.txt";
      let orphan_node: Node = [0xAB; 20];

      // Case 1: `(held_ok, true)` sitting unread in `out_rx` when `SegmentPipeline` drops.
      let held_ok =
        on(|state| w7_make_held_segment(state, hg.repository, orphan_path, orphan_node, 0x31));
      let seq_ok = held_ok.entry().sequence;
      let record_ok_id = held_ok.sections()[0].1.0;
      super::land_held_buffered(&disk, hg.repository, &held_ok)
        .await
        .expect("buffered segment landing succeeds");

      let before_ok = on(|state| {
        (
          counted(state, super::super::hg_run::RUN_ROWS_FORGOTTEN),
          counted(state, super::super::hg_run::RUN_ROWS_UNFORGOTTEN),
          counted(state, super::super::hg_run::SEGMENTS_UNLANDED),
        )
      });
      let (out_tx, out_rx) = slates_rt::sync::channel(super::SEGMENT_PIPELINE_DEPTH).unwrap();
      out_tx.try_send((held_ok, true)).unwrap();
      let pipeline = super::SegmentPipeline {
        in_tx: None,
        out_rx: Some(out_rx),
        pending: std::collections::VecDeque::new(),
        in_flight_bytes: 0,
      };
      drop(pipeline);
      drop(out_tx);
      // Let the detached `held.forget()` submit its `Forget` before `disk.sync()` (FIFO queue),
      // then yield so `held.forget()` records `RUN_ROWS_FORGOTTEN`.
      slates_rt::futures::yield_now().await;
      disk.sync().await.expect("store sync succeeds");
      slates_rt::futures::yield_now().await;
      slates_rt::futures::yield_now().await;

      let changesets = disk
        .changesets(repo_u128, 0, 16)
        .await
        .expect("changesets query succeeds");
      let found_texts = disk
        .texts_by_tool(
          repo_u128,
          vec![(orphan_path.to_vec(), vec![orphan_node.to_vec()])],
        )
        .await
        .expect("texts_by_tool query succeeds");
      let (after_ok, record_ok_still_held) = on(|state| {
        let still_held = crate::vcs_store::lent_state(state, |state| {
          state
            .vcs_stores
            .content()
            .is_some_and(|content| content.contains(&record_ok_id))
        });
        (
          (
            counted(state, super::super::hg_run::RUN_ROWS_FORGOTTEN),
            counted(state, super::super::hg_run::RUN_ROWS_UNFORGOTTEN),
            counted(state, super::super::hg_run::SEGMENTS_UNLANDED),
          ),
          still_held,
        )
      });

      // Case 2: `(held_err, false)` sitting unread in `out_rx` when `SegmentPipeline` drops.
      let held_err = on(|state| {
        w7_make_held_segment(
          state,
          hg.repository,
          b"failed-segpipe.txt",
          [0xCD; 20],
          0x52,
        )
      });
      let record_err_id = held_err.sections()[0].1.0;
      let (err_tx, err_rx) = slates_rt::sync::channel(super::SEGMENT_PIPELINE_DEPTH).unwrap();
      err_tx.try_send((held_err, false)).unwrap();
      let pipeline_err = super::SegmentPipeline {
        in_tx: None,
        out_rx: Some(err_rx),
        pending: std::collections::VecDeque::new(),
        in_flight_bytes: 0,
      };
      drop(pipeline_err);
      drop(err_tx);
      slates_rt::futures::yield_now().await;
      let (after_err, record_err_still_held) = on(|state| {
        let still_held = crate::vcs_store::lent_state(state, |state| {
          state
            .vcs_stores
            .content()
            .is_some_and(|content| content.contains(&record_err_id))
        });
        (
          (
            counted(state, super::super::hg_run::RUN_ROWS_FORGOTTEN),
            counted(state, super::super::hg_run::SEGMENTS_UNLANDED),
          ),
          still_held,
        )
      });

      (
        seq_ok,
        changesets,
        found_texts,
        after_ok.0.saturating_sub(before_ok.0),
        after_ok.1.saturating_sub(before_ok.1),
        after_ok.2.saturating_sub(before_ok.2),
        record_ok_still_held,
        after_err.0.saturating_sub(after_ok.0),
        after_err.1.saturating_sub(after_ok.2),
        record_err_still_held,
      )
    },
    TASK_WAIT,
  );
  daemon.stop();
  let (
    seq_ok,
    changesets,
    found_texts,
    forgotten_ok,
    unforgotten_ok,
    unlanded_ok,
    record_ok_still_held,
    forgotten_err,
    unlanded_err,
    record_err_still_held,
  ) = outcome;
  assert!(
    forgotten_ok >= 3,
    "dropping SegmentPipeline with unread (held, true) must forget C/P/T rows (got {forgotten_ok})"
  );
  assert_eq!(unforgotten_ok, 0, "no forget failure expected");
  assert_eq!(
    unlanded_ok, 0,
    "completed (held, true) must not count SEGMENTS_UNLANDED"
  );
  assert!(
    !changesets.iter().any(|cs| cs.sequence == seq_ok),
    "forgotten sequence {seq_ok} must not remain in store changesets: {changesets:?}"
  );
  assert_eq!(
    found_texts,
    vec![vec![None]],
    "forgotten T row must not remain in slates-store after sync"
  );
  assert!(
    !record_ok_still_held,
    "record section hold must be released on SegmentPipeline::drop"
  );
  assert_eq!(
    forgotten_err, 0,
    "failed (held, false) must not trigger store forget"
  );
  assert_eq!(
    unlanded_err, 1,
    "failed (held, false) must increment SEGMENTS_UNLANDED by 1"
  );
  assert!(
    !record_err_still_held,
    "failed segment record hold must be released on SegmentPipeline::drop"
  );
}

/// Puts one synthetic manifest byte slice into the shard's `ContentStore` and returns its
/// `FileContents` descriptor for `release_older_manifests` unit tests.
fn w7_put_manifest_in_store(
  state: &mut ShardState,
  node_tag: u8,
  bytes: &[u8],
) -> slates_hg::filerev::FileContents {
  let need = u64::try_from(bytes.len()).unwrap().saturating_mul(2);
  let identity = crate::vcs_store::within_budget(state, need, |stores| {
    stores
      .content_mut()
      .expect("content store exists")
      .put_object(bytes)
      .expect("manifest put fits test budget")
  });
  slates_hg::filerev::FileContents {
    path: slates_hg::push::intake::MANIFEST_PATH.to_vec(),
    node: [node_tag; 20],
    bytes: identity,
    block: None,
  }
}

/// Returns whether `identity` is held in `ContentStore` with at least one window marked `Away`.
fn w7_manifest_is_away(state: &mut ShardState, identity: &slates_vcs::ContentId) -> bool {
  crate::vcs_store::lent_state(state, |state| {
    let content = state.vcs_stores.content().expect("content store exists");
    content.contains(identity) && !content.aways_of(identity).is_empty()
  })
}

/// Builds a deterministic two-window manifest byte buffer `[first_window || second_window]` whose
/// windows are each `chunk` bytes so window sharing across manifests is exact.
fn w7_two_window_manifest(chunk: usize, first_tag: u8, second_tag: u8) -> Vec<u8> {
  let mut out = Vec::with_capacity(chunk * 2);
  out.extend(std::iter::repeat_n(first_tag, chunk));
  out.extend(std::iter::repeat_n(second_tag, chunk));
  out
}

/// Direct phase of `w7_hg_release_older_manifests_retains_tail_shared_windows_and_incremental_push`:
/// verifies tail retention, shared `ContentStore` window protection, non-tail eviction, and
/// hoisted single-publication settlement across multiple slices.
async fn w7_release_older_manifests_direct_phase(
  repository: RepositoryId,
) -> (Vec<bool>, u64, u64, usize) {
  use crate::repository::svn_commit::tests::on;
  let chunk = on(|state| state.store.content.chunk_bytes());
  let two_windows = u64::try_from(chunk * 2).unwrap();
  // Six 2-window manifests: M0/M2/M3/M4 are distinct older manifests; M1 shares its second window
  // (0x5A) with tail manifest M5; `TEST_SEGMENT_BYTES = 2 * chunk` retains only M5 in the tail
  // budget while `copy_slice_bytes` ~ 64 KiB forces `let_go_manifest_slice_paced` to take 1
  // manifest per slice (4 slices total for M0, M2, M3, M4).
  let shared_tag = 0x5Au8;
  let m0_bytes = w7_two_window_manifest(chunk, 0x10, 0x11);
  let m1_shared_bytes = w7_two_window_manifest(chunk, 0x20, shared_tag);
  let m2_bytes = w7_two_window_manifest(chunk, 0x30, 0x31);
  let m3_bytes = w7_two_window_manifest(chunk, 0x40, 0x41);
  let m4_bytes = w7_two_window_manifest(chunk, 0x48, 0x49);
  let m5_tail_bytes = w7_two_window_manifest(chunk, 0x50, shared_tag);
  let manifests = on(|state| {
    vec![
      w7_put_manifest_in_store(state, 1, &m0_bytes),
      w7_put_manifest_in_store(state, 2, &m1_shared_bytes),
      w7_put_manifest_in_store(state, 3, &m2_bytes),
      w7_put_manifest_in_store(state, 4, &m3_bytes),
      w7_put_manifest_in_store(state, 5, &m4_bytes),
      w7_put_manifest_in_store(state, 6, &m5_tail_bytes),
    ]
  });
  let mut run = super::super::hg_run::Run::new(repository);
  let dummy_entry = slates_hg::import::record::SegmentEntry {
    sequence: 1,
    record: ([0; 32], 0),
    payload: ([0; 32], 0),
    texts: ([0; 32], 0),
  };
  run.landed(dummy_entry, &manifests);
  let prev_seg = crate::repository::hg_run::TEST_SEGMENT_BYTES.replace(two_windows);
  let prev_page = crate::content_holder::TEST_PAGE_BYTES.replace(64 << 10);
  let prev_memcpy = on(|state| {
    let prev = state.config.memcpy_bytes_per_second;
    let quantum = super::hg_paced_quantum(state, &crate::vcs_store::TurnCosts::ZERO)
      .max(state.config.step_quantum_ns())
      .max(1);
    // Size `copy_slice_bytes` to ~64 KiB (< `two_windows` = 512 KiB) so `let_go_manifest_slice_paced`
    // deterministically takes 1 manifest per slice (3 slices for M0, M2, M3) while image catch-up
    // keeps a non-zero slice budget.
    state.config.memcpy_bytes_per_second = (64u64 << 10).saturating_mul(2_000_000_000) / quantum;
    // Drain the setup puts' image cut before sampling `SHARD_PUBLISHED` so the test measures only
    // publications triggered during `release_older_manifests`.
    state.image_encoder.ask();
    while !crate::content_holder::image_turn(state).caught_up {}
    let _ = crate::verbs::publish_shard_unasked(state);
    prev
  });
  let before = on(|state| {
    (
      counted(state, crate::verbs::SHARD_PUBLISHED),
      counted(state, super::super::hg_run::TEXT_BYTES_LET_GO),
    )
  });
  let mut pipeline = super::SegmentPipeline::default();
  let mut verify_pool = super::VerifyPool::default();
  let mut taking = super::Taking {
    intake: None,
    changegroup: None,
    room: 0,
    generation: 0,
    costs: crate::vcs_store::TurnCosts::ZERO,
    record_costs: crate::vcs_store::TurnCosts::ZERO,
    chunk_costs: crate::vcs_store::TurnCosts::ZERO,
    let_go_costs: crate::vcs_store::TurnCosts::ZERO,
    tip_retain: None,
    counted: slates_hg::push::pins::Counted::default(),
    sized: Vec::new(),
  };
  let mut admission = room();
  let res = super::release_older_manifests_with_pool(
    (&mut pipeline, &mut verify_pool),
    &mut taking,
    &mut admission,
    &mut run,
  )
  .await
  .expect("shard state alive");
  assert!(
    res.is_ok(),
    "release_older_manifests_with_pool must succeed: {res:?}"
  );
  // Disarm synthetic sequence so `Run::drop` does not attempt to forget dummy sequence 1.
  let _ = run.committed();
  crate::repository::hg_run::TEST_SEGMENT_BYTES.set(prev_seg);
  crate::content_holder::TEST_PAGE_BYTES.set(prev_page);
  let (away_flags, published_delta, let_go_delta, deferred_after) = on(|state| {
    state.config.memcpy_bytes_per_second = prev_memcpy;
    let flags: Vec<bool> = manifests
      .iter()
      .map(|entry| w7_manifest_is_away(state, &entry.bytes))
      .collect();
    (
      flags,
      counted(state, crate::verbs::SHARD_PUBLISHED).saturating_sub(before.0),
      counted(state, super::super::hg_run::TEXT_BYTES_LET_GO).saturating_sub(before.1),
      state.store.content.arena().deferred_bytes(),
    )
  });
  (away_flags, published_delta, let_go_delta, deferred_after)
}

/// Builds the 18-commit history (1 seed + 16 long-path commits + 1 branch commit parented on
/// commit 2) for the incremental-push phase of `w7_hg_release_older_manifests_*`.
fn w7_older_manifest_incremental_history() -> (Vec<Made>, Vec<([u8; 32], u64)>) {
  let mut commits: Vec<Commit> = vec![("seed", "seed.txt", b"seed\n", None, "default")];
  for idx in 1..=16usize {
    let name: &'static str =
      Box::leak(format!("dir-{idx:02}/file-with-long-manifest-path-{idx:02}.txt").into_boxed_str());
    let msg: &'static str = Box::leak(format!("c{idx}").into_boxed_str());
    let body: &'static [u8] = Box::leak(
      format!("payload-commit-{idx:02}\n")
        .into_bytes()
        .into_boxed_slice(),
    );
    commits.push((msg, name, body, Some(idx - 1), "default"));
  }
  commits.push((
    "branch-from-evicted",
    "branch/after-evict.txt",
    b"branch-body\n",
    Some(2),
    "branch-evicted",
  ));
  let made = history_of(&commits);
  let mut expected_texts: Vec<([u8; 32], u64)> = made
    .iter()
    .map(|entry| {
      (
        *blake3::hash(&entry.file.2).as_bytes(),
        u64::try_from(entry.file.2.len()).unwrap(),
      )
    })
    .collect();
  expected_texts.sort();
  (made, expected_texts)
}

/// W7-HG-PUSH (R1 P4): Do: (1) on a non-empty repository, run `release_older_manifests` over six
/// 2-window manifests (4 distinct older manifests, 1 older manifest sharing a `ContentStore`
/// window with the newest tail manifest, and the newest tail manifest) with slice pacing forced to
/// 1 manifest/slice; (2) run an incremental multi-commit push onto the non-empty repository that
/// evicts older manifests at `Stage::Manifests -> Stage::Files`, then push a follow-up branch
/// commit parented on an evicted older manifest commit.
/// Expect: (1) distinct older manifests are let go while both the tail manifest and the
/// shared-window older manifest stay resident, `SHARD_PUBLISHED` stays strictly below 1/slice
/// (`1..=2` across 4 slices), and `deferred_bytes == 0` afterward; (2) both incremental pushes are
/// accepted with `HG_PUSH_WORKBUILD_STORE_READS == 0` and exact `file_texts_of` oracle parity.
#[test]
fn w7_hg_release_older_manifests_retains_tail_shared_windows_and_incremental_push() {
  let daemon = w7_stored_daemon("w7-older-manifests", 4);
  let (made, expected_texts) = w7_older_manifest_incremental_history();
  let (direct, push_1, push_2, workbuild_reads, stored_texts) = crate::test_store::run_on_first(
    &daemon,
    move || async move {
      use crate::repository::svn_commit::tests::on;
      let hg = Hg::made("w7-older-manifests").await;
      let seed_bundle = crate::vcs_http::daemon_edge_tests::history_bundle(&made, &[0]);
      let seed_out = pushed_bytes_to(hg.repository, &seed_bundle).await;
      assert!(matches!(seed_out, Outcome::Accepted(_)), "{seed_out:?}");

      let direct = w7_release_older_manifests_direct_phase(hg.repository).await;

      let inc_1_indices: Vec<usize> = (1..=16).collect();
      let inc_1_bundle = bundle2_push(&[made[0].node], &changegroup(&made, &inc_1_indices));
      let inc_2_bundle = bundle2_push(&[made[16].node], &changegroup(&made, &[17]));

      let prev_seg = crate::repository::hg_run::TEST_SEGMENT_BYTES.replace(1024);
      let before_wb = on(|state| counted(state, super::HG_PUSH_WORKBUILD_STORE_READS));
      let push_1 = pushed_bytes_to(hg.repository, &inc_1_bundle).await;
      let wb_reads =
        on(|state| counted(state, super::HG_PUSH_WORKBUILD_STORE_READS)).saturating_sub(before_wb);
      crate::repository::hg_run::TEST_SEGMENT_BYTES.set(prev_seg);

      let push_2 = pushed_bytes_to(hg.repository, &inc_2_bundle).await;
      let mut stored_texts = on(|state| file_texts_of(state, hg.repository));
      stored_texts.sort();
      (direct, push_1, push_2, wb_reads, stored_texts)
    },
    TASK_WAIT,
  );
  daemon.stop();
  assert_w7_older_manifests_direct_phase(direct);
  assert!(matches!(push_1, Outcome::Accepted(_)), "{push_1:?}");
  assert!(matches!(push_2, Outcome::Accepted(_)), "{push_2:?}");
  assert_eq!(
    workbuild_reads, 0,
    "WorkBuild after release_older_manifests must read 0 tip texts from store"
  );
  assert_eq!(
    stored_texts, expected_texts,
    "incremental pushes before and after older-manifest eviction must preserve exact file texts"
  );
}

/// Verifies the direct-phase outcomes of `w7_hg_release_older_manifests_*`.
fn assert_w7_older_manifests_direct_phase(
  (away_flags, published_delta, let_go_delta, deferred_after): (Vec<bool>, u64, u64, usize),
) {
  assert_eq!(
    away_flags,
    vec![true, false, true, true, true, false],
    "M0/M2/M3/M4 must be let go (away), while shared-window M1 and tail M5 must stay resident"
  );
  assert!(
    let_go_delta > 0,
    "non-vacuity: release_older_manifests must let go of older manifest bytes"
  );
  assert!(
    (1..=2).contains(&published_delta),
    "hoisted settle_deferred_if_due must not publish on every slice (4 slices, got {published_delta})"
  );
  assert_eq!(
    deferred_after, 0,
    "all deferred manifest frees must be settled after release_older_manifests"
  );
}

/// W7-HG-PUSH (R1 P4): Do: pass non-buffered-limit `OwnerError` variants to
/// `is_buffered_queue_limit`. Expect: returns `false` for every non-queue-limit refusal (exact
/// `LimitExceeded { what: BUFFERED_LANDINGS, .. }` matching is verified in `slates-store`).
#[test]
fn w7_hg_is_buffered_queue_limit_ignores_non_limit_errors() {
  use slates_store::owner::OwnerError;
  use slates_store::store::StoreError;
  assert!(!super::is_buffered_queue_limit(&OwnerError::Busy));
  assert!(!super::is_buffered_queue_limit(&OwnerError::Gone));
  assert!(!super::is_buffered_queue_limit(&OwnerError::NotOnShard));
  assert!(!super::is_buffered_queue_limit(&OwnerError::Store(
    StoreError::NotStaged
  )));
  assert!(!super::is_buffered_queue_limit(&OwnerError::Store(
    StoreError::BadRow
  )));
}

/// Streams one uncompressed `getbundle` HTTP pull (`common`, `head`) over `ServedViews` on the
/// current stored shard and returns `(changegroup_payload, version, ManifestPaths, pull_log_texts)`.
async fn pull_incremental_bundle(
  repo: RepositoryId,
  common: &Node,
  head: &Node,
) -> (
  Vec<u8>,
  slates_hg::changegroup::Version,
  slates_hg::serve::getbundle::ManifestPaths,
  u64,
) {
  use slates_hg::serve::http::{self as hg_http, Begun, Compression, Compressor, Media};
  struct Plain;
  impl Compressor for Plain {
    fn choose(&mut self, _: Media, _: &[slates_hg::compression::Engine], _: u64) -> Compression {
      Compression {
        engine: slates_hg::compression::Engine::Uncompressed,
        level: 0,
      }
    }
  }
  const PULL_ROOM: u64 = 16 * 1024 * 1024;
  let before_log_texts = crate::state::with_state(|state| {
    state
      .refusals
      .get(crate::vcs_store::hg_view::PULL_LOG_TEXTS)
      .copied()
      .unwrap_or(0)
  })
  .unwrap_or(0);
  let arguments = format!(
    "bundlecaps=HG20%2Cbundle2%3DHG20%250Achangegroup%253D02%252C03&cg=1&common={}&heads={}",
    crate::verbs::hex_of(common),
    crate::verbs::hex_of(head),
  );
  let headers: [(&[u8], &[u8]); 2] = [
    (b"X-HgArg-1", arguments.as_bytes()),
    (b"X-HgProto-1", b"0.1 0.2 comp=none"),
  ];
  let request = slates_hg::http::Request {
    query: b"cmd=getbundle",
    headers: &headers,
    body: &[],
  };
  let begun = crate::state::with_state(|state| {
    crate::vcs_store::hg_view::lend_in(state, repo, &mut Admission::new(PULL_ROOM), |view, left| {
      hg_http::begin(view, &request, 0, &mut Plain, left)
    })
  })
  .flatten()
  .expect("begin incremental getbundle");
  let Begun::Streamed(mut streamed) = begun else {
    panic!("expected streamed getbundle answer");
  };
  let _ = slates_hg::serve::getbundle::take_manifest_paths();
  let mut body = Vec::new();
  loop {
    assert!(crate::vcs_store::hg_view::answer_store_wants(&mut *streamed, repo).await);
    let more = crate::state::with_state(|state| {
      crate::vcs_store::hg_view::lend_in(
        state,
        repo,
        &mut Admission::new(PULL_ROOM),
        |view, left| streamed.step(view, left, &mut body),
      )
    })
    .flatten()
    .expect("step incremental getbundle")
    .expect("slice");
    if !more {
      break;
    }
  }
  let paths = slates_hg::serve::getbundle::take_manifest_paths();
  let after_log_texts = crate::state::with_state(|state| {
    state
      .refusals
      .get(crate::vcs_store::hg_view::PULL_LOG_TEXTS)
      .copied()
      .unwrap_or(0)
  })
  .unwrap_or(0);
  let engine_len = usize::from(body[0]);
  let stream = &body[1 + engine_len..];
  let mut room = Admission::new(PULL_ROOM);
  let bundle = slates_hg::bundle2::Bundle2::decode(stream, &mut room).expect("bundle2");
  let (part_idx, part) = bundle
    .top_level()
    .find(|(_, part)| part.is(b"changegroup"))
    .expect("changegroup part");
  let version =
    slates_hg::changegroup::Version::from_part_param(part.param(b"version")).expect("version");
  let payload = bundle
    .payload_bytes(part_idx, &mut room)
    .expect("changegroup payload");
  (
    payload,
    version,
    paths,
    after_log_texts.saturating_sub(before_log_texts),
  )
}

/// W12-A1a end-to-end resident-tip incremental pull: do push a 40-file multi-segment history plus
/// two 1-file incremental commits onto a stored shard (leaving the tip manifest delta chain
/// resident with `tip` stored as a delta against `parent`), then execute a real HTTP `getbundle`
/// pull (`common = parent`, `heads = tip`). Expect: the resident tip manifest emits via
/// `AtHandDelta` (`at_hand_delta == 1`, `at_hand_whole == 0`, `stored_fallback == 0`),
/// `PULL_LOG_TEXTS == 0`, wire manifest delta size is `< tip_mf / 5` with `base == parent_mf`,
/// and applying the delta onto `parent_mf` reproduces exact `tip_mf` bytes and SHA-1 node.
#[test]
fn w12_a1a_resident_tip_incremental_pull_emits_delta_with_zero_manifest_readback() {
  crate::test_store::run_on_stored_shard(|| async move {
    let hg = Hg::made("w12-a1a-inc-pull-delta").await;
    let prev_seg = crate::repository::hg_run::TEST_SEGMENT_BYTES.replace(16 * 1024);
    let paths: Vec<&'static str> = (0..40)
      .map(|idx| -> &'static str {
        Box::leak(format!("pkg/mod{}/file{idx:02}.txt", idx / 10).into_boxed_str())
      })
      .collect();
    let payload: &'static [u8] = Box::leak(vec![b'x'; 512].into_boxed_slice());
    let commits: Vec<Commit> = (0..40)
      .map(|idx| ("bulk", paths[idx], payload, idx.checked_sub(1), "default"))
      .collect();
    let mut made = history_of(&commits);
    let bulk_indices: Vec<usize> = (0..made.len()).collect();
    pushed_changegroup(hg.repository, changegroup(&made, &bulk_indices)).await;
    // Commit 40 resets the growing bulk manifest chain (chain > len); commit 41 is guaranteed
    // stored as an O(delta) resident manifest delta on commit 40.
    let reset_idx = made.len() - 1;
    let inc1 = edited(
      &made,
      reset_idx,
      (paths[0], b"updated-one-file-a\n", payload),
      "inc1",
    );
    made.push(inc1);
    let parent_idx = made.len() - 1;
    pushed_changegroup(hg.repository, changegroup(&made, &[parent_idx])).await;
    let inc2 = edited(
      &made,
      parent_idx,
      (paths[1], b"updated-one-file-b\n", payload),
      "inc2",
    );
    made.push(inc2);
    let tip_idx = made.len() - 1;
    pushed_changegroup(hg.repository, changegroup(&made, &[tip_idx])).await;
    crate::repository::hg_run::TEST_SEGMENT_BYTES.set(prev_seg);

    let (cg_payload, version, mf_paths, pull_log_texts) =
      pull_incremental_bundle(hg.repository, &made[parent_idx].node, &made[tip_idx].node).await;
    assert_eq!(
      (
        mf_paths.at_hand_delta,
        mf_paths.at_hand_whole,
        mf_paths.stored_fallback,
      ),
      (1, 0, 0),
      "resident tip incremental pull must emit AtHandDelta: {mf_paths:?}"
    );
    assert_eq!(
      pull_log_texts, 0,
      "resident tip incremental pull must not read back changelog/manifest texts from disk"
    );
    let mut decode_room = Admission::new(16 * 1024 * 1024);
    let cg =
      slates_hg::changegroup::Changegroup::decode(&cg_payload, version, &mut decode_room).unwrap();
    let manifests = cg.group(&cg.manifests);
    assert_eq!(manifests.len(), 1);
    assert_eq!(manifests[0].node, made[tip_idx].manifest.0);
    assert_eq!(manifests[0].base, made[parent_idx].manifest.0);
    assert!(
      manifests[0].data.len().saturating_mul(5) < made[tip_idx].manifest.2.len(),
      "expected O(delta) wire manifest ({} B), not O(full) ({} B)",
      manifests[0].data.len(),
      made[tip_idx].manifest.2.len()
    );
    let rebuilt = slates_hg::delta::apply(
      &made[parent_idx].manifest.2,
      manifests[0].data,
      &mut decode_room,
    )
    .unwrap();
    assert_eq!(rebuilt, made[tip_idx].manifest.2);
    assert_eq!(
      slates_hg::node::compute(&made[parent_idx].manifest.0, &NULL_NODE, &rebuilt).unwrap(),
      made[tip_idx].manifest.0
    );
  });
}
