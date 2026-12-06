use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};

use super::{Filter, Refusal, check_served};
use crate::Admission;
use crate::negotiation::{
  Answer, Begun, CommitRow, Counters, Graph, Refusal as NegotiationRefusal, Request, UnitKind,
  begin, last_unit, negotiate,
};
use crate::object_name::{Kind, ObjectFormat, ObjectId, name_of};
use crate::positions::Positions;
use crate::served::{self, MAIN, REFS, SECOND, SIDE, THIRD};
use crate::store::{NamedRef, Repository, StoreGraph};
use crate::unpack::Object;
use slates_vcs::ContentStore;

/// A repository laid out as A-639's landings lay theirs out: each push's new objects given positions in its runs' order,
/// each run one type, kept by first position as the store keeps them (`Repository`'s `kinds`); one green whose head is
/// the wanted commit, its reached set precomputed, so a fresh clone's filter sieves that set (`objects`'
/// `FilterReached`). `runs` says whether it gives its runs ([`Graph::kind_run`]) or a run of one, as a graph that keeps
/// no runs does (the trait's default, an object a unit).
struct Landed {
  /// Each run of one type by its first position: the position past its last, and its type.
  kinds: BTreeMap<u64, (u64, Kind)>,
  /// Each position's type, written as the pushes were laid out: the oracle's, never read through `kinds`.
  each: Vec<Kind>,
  /// The green's reached set.
  reached: Positions,
  /// Whether [`Graph::kind_run`] gives the runs.
  runs: bool,
  /// Total calls made to [`Graph::kind_run`], for verifying blob-run caching.
  kind_run_calls: Cell<u64>,
}

/// The wanted commit's position: every layout below begins with a push whose first run is commits.
const WANT: u64 = 0;

impl Landed {
  /// `pushes` landed from position 0, each its runs in order (an empty push and an empty run give nothing), with the
  /// reached set `reached` picks of the positions given.
  fn of(pushes: &[&[(Kind, u64)]], reached: impl Fn(u64) -> bool, runs: bool) -> Landed {
    let (mut kinds, mut each) = (BTreeMap::new(), Vec::new());
    for (kind, count) in pushes.iter().flat_map(|push| push.iter()) {
      let start = u64::try_from(each.len()).unwrap();
      if *count > 0 {
        kinds.insert(start, (start + count, *kind));
      }
      each.extend((0..*count).map(|_| *kind));
    }
    let end = u64::try_from(each.len()).unwrap();
    let reached = Positions::of((0..end).filter(|position| reached(*position)).collect());
    Landed {
      kinds,
      each,
      reached,
      runs,
      kind_run_calls: Cell::new(0),
    }
  }

  /// The objects a clone under `filter` sends, by the naive walk: each reached position whose own type and size the
  /// filter admits (sizes as [`Graph::size`] gives them).
  fn oracle(&self, filter: &Filter) -> Vec<u64> {
    self
      .reached
      .iter()
      .filter(|position| {
        let kind = self.each[usize::try_from(*position).unwrap()];
        filter.admits(kind, size_of_blob(*position), 0)
      })
      .collect()
  }
}

/// A blob's size in the layouts: its position's residue, so `blob:limit` sends some of each run and not others.
fn size_of_blob(position: u64) -> u64 {
  position % 7 * 100
}

/// The name of the object at `position`.
fn id_of(position: u64) -> ObjectId {
  let mut bytes = [0u8; 20];
  bytes[..8].copy_from_slice(&position.to_be_bytes());
  bytes[19] = 1;
  ObjectId::from_bytes(ObjectFormat::Sha1, &bytes).unwrap()
}

impl Graph for Landed {
  type Node = u64;
  type Green = u64;

  fn node(&self, id: &ObjectId) -> Option<u64> {
    (*id == id_of(WANT)).then_some(WANT)
  }
  fn id(&self, node: u64) -> ObjectId {
    id_of(node)
  }
  fn kind(&self, node: u64) -> Kind {
    let (_, (end, kind)) = self.kinds.range(..=node).next_back().unwrap();
    assert!(node < *end, "position {node} was never given");
    *kind
  }
  fn kind_run(&self, node: u64) -> (u64, Kind) {
    self.kind_run_calls.set(self.kind_run_calls.get() + 1);
    if !self.runs {
      return (node + 1, self.kind(node));
    }
    let (_, (end, kind)) = self.kinds.range(..=node).next_back().unwrap();
    (*end, *kind)
  }
  fn commit(&self, node: u64) -> Option<CommitRow<u64>> {
    (self.kind(node) == Kind::Commit).then_some(CommitRow {
      generation: 1,
      date: 0,
      tree: node,
    })
  }
  fn parents(&self, _commit: u64) -> impl Iterator<Item = u64> {
    core::iter::empty()
  }
  fn entries(&self, _tree: u64) -> impl Iterator<Item = u64> {
    core::iter::empty()
  }
  fn named_entries(&self, _tree: u64) -> impl Iterator<Item = (u64, Vec<u8>)> {
    core::iter::empty()
  }
  fn size(&self, blob: u64) -> u64 {
    size_of_blob(blob)
  }
  fn target(&self, _tag: u64) -> Option<u64> {
    None
  }
  fn tips(&self) -> impl Iterator<Item = u64> {
    core::iter::once(WANT)
  }
  fn tags(&self) -> impl Iterator<Item = u64> {
    core::iter::empty()
  }
  fn greens_at(&self, head: u64) -> impl Iterator<Item = (u64, u64)> {
    (head == WANT).then_some((0, 0)).into_iter()
  }
  fn versions_at(&self, _green: u64, _head: u64) -> impl Iterator<Item = u64> {
    core::iter::empty()
  }
  fn fast_forward(&self, _green: u64, _version: u64) -> bool {
    false
  }
  fn brought(&self, _green: u64, _version: u64) -> impl Iterator<Item = u64> {
    core::iter::empty()
  }
  fn reached_head(&self, head: u64) -> Option<(u64, u64)> {
    (head == WANT).then_some((0, 0))
  }
  fn reached_set(&self, _green: u64, _version: u64) -> Option<Positions> {
    Some(self.reached.clone())
  }
}

/// A fresh clone of `graph`'s green under `filter`, each step `budget` units at most (`None`: one step): the objects
/// sent, how it went, and the units it did (each unit but the last asks whether its step is spent).
fn clone_under(graph: &Landed, filter: &Filter, budget: Option<u64>) -> (Vec<u64>, Counters, u64) {
  let wants = [id_of(WANT)];
  let request = Request {
    wants: &wants,
    haves: &[],
    done: true,
    wait_for_done: false,
    shallow: &[],
    deepen: None,
    filter: Some(filter),
    sparse: None,
    include_tag: false,
    thin: false,
  };
  let mut admission = Admission::new(u64::MAX);
  let Ok(Begun::Selecting(mut negotiating)) = begin(graph, &request, &mut admission) else {
    panic!("a clone is answered by its selection");
  };
  let mut units = 0_u64;
  loop {
    let mut this_step = 0_u64;
    let mut spent = || {
      units += 1;
      this_step += 1;
      budget.is_some_and(|budget| this_step >= budget)
    };
    if let Some(outcome) = negotiating.step(graph, &mut admission, &mut spent).unwrap() {
      let Answer::Pack(pack) = outcome.answer else {
        panic!("a clone is answered with a pack");
      };
      return (pack.objects.iter().collect(), outcome.counters, units);
    }
  }
}

/// Pushes as landings lay them out, 200,032 positions over four containers: a small push, an empty push, a tag-only
/// push, a blob-only push across the first container's end, a large push whose runs cross the second's and third's, a
/// push in mixed type order, and a tree alone.
const PUSHES: [&[(Kind, u64)]; 7] = [
  &[(Kind::Commit, 1), (Kind::Tree, 3), (Kind::Blob, 5)],
  &[],
  &[(Kind::Tag, 2)],
  &[(Kind::Blob, 70_000)],
  &[
    (Kind::Commit, 20_000),
    (Kind::Tree, 50_000),
    (Kind::Blob, 60_000),
    (Kind::Tag, 10),
  ],
  &[
    (Kind::Blob, 4),
    (Kind::Commit, 3),
    (Kind::Tag, 1),
    (Kind::Tree, 2),
  ],
  &[(Kind::Tree, 1)],
];

/// The reached sets the layouts are cloned with, each settled in a different form: every position (runs); every third
/// (a bit table); every thousandth (a list); and blocks with holes across the containers' ends (runs, ending
/// mid-run of every type).
fn reached_sets() -> [fn(u64) -> bool; 4] {
  [
    |_| true,
    |position| position % 3 == 0,
    |position| position % 1_000 == 0,
    |position| position % 40_000 < 25_000,
  ]
}

/// Step 6a (A-639; `list-objects-filter.c` `filter_blobs_none`): do clone a layout of many pushes (empty, tag-only,
/// blob-only, mixed type order, runs across 2^16-position containers) under `blob:none`, `blob:limit`, `object:type`
/// and a combination, its reached set in each form, each step one unit, seven units, or unbounded. Expect: the objects
/// sent are exactly the naive walk's (each reached position whose own type and size the filter admits), whatever the
/// form or the step; and a graph that keeps no runs, an object a unit, sends the same.
#[test]
fn step6a_a_filtered_clone_sieved_by_type_runs_sends_exactly_what_each_object_decides() {
  let filters = [
    Filter::BlobNone,
    Filter::BlobLimit(300),
    Filter::ObjectType(Kind::Tree),
    Filter::ObjectType(Kind::Blob),
    Filter::Combine(vec![Filter::BlobLimit(500), Filter::ObjectType(Kind::Blob)]),
  ];
  for reached in reached_sets() {
    let graph = Landed::of(&PUSHES, reached, true);
    for filter in &filters {
      let expected = graph.oracle(filter);
      for budget in [None, Some(1), Some(7)] {
        let (sent, _, _) = clone_under(&graph, filter, budget);
        assert_eq!(sent, expected, "{filter:?} at {budget:?}");
      }
    }
  }
  let one_at_a_time = Landed::of(&PUSHES, reached_sets()[1], false);
  for filter in &filters {
    let (sent, ..) = clone_under(&one_at_a_time, filter, None);
    assert_eq!(sent, one_at_a_time.oracle(filter), "{filter:?}");
  }
}

/// Step 6a (A-639, CLAUDE.md §4 non-vacuity): do clone the 200,032-position layout under `blob:none`, every position
/// reached, once by its type runs and once a unit an object (a graph that keeps no runs). Expect: the same objects; the
/// runs' clone counts its sieved windows (`blobless_set_intersections`, none past a container) and does at least 100
/// times fewer units than the object-at-a-time clone, which counts one window an object it sends.
#[test]
fn step6a_a_blobless_clone_sieves_type_runs_in_a_hundredth_of_the_units() {
  let by_runs = Landed::of(&PUSHES, reached_sets()[0], true);
  let by_objects = Landed::of(&PUSHES, reached_sets()[0], false);
  let (sent, counters, units) = clone_under(&by_runs, &Filter::BlobNone, Some(1));
  let (sent_by_objects, counters_by_objects, units_by_objects) =
    clone_under(&by_objects, &Filter::BlobNone, Some(1));
  assert_eq!(sent, sent_by_objects);
  assert_eq!(sent, by_runs.oracle(&Filter::BlobNone));
  let non_blobs = u64::try_from(sent.len()).unwrap();
  assert_eq!(non_blobs, 1 + 3 + 2 + 20_000 + 50_000 + 10 + 3 + 1 + 2 + 1);
  // Ten runs not blobs, a window each, and one more where the large push's trees cross position 131,072.
  assert_eq!(counters.blobless_set_intersections, 11);
  assert_eq!(counters_by_objects.blobless_set_intersections, non_blobs);
  assert!(
    units.saturating_mul(100) <= units_by_objects,
    "{units} units by runs, {units_by_objects} an object a unit"
  );
  assert!(units_by_objects >= by_runs.reached.len());
}

/// An object a test push carries, named from its content.
fn object(kind: Kind, content: Vec<u8>) -> Object {
  let id = name_of(ObjectFormat::Sha1, kind, &content).unwrap();
  Object {
    offset: 0,
    stored: 0,
    kind,
    id,
    content,
    chain: None,
  }
}

/// A commit of `tree` over `parent`, at `seconds`.
fn commit_object(tree: ObjectId, parent: ObjectId, seconds: u64) -> Object {
  let text = format!(
    "tree {tree}\nparent {parent}\nauthor A U Thor <author@example.com> {seconds} +0000\ncommitter C O Mitter \
     <committer@example.com> {seconds} +0000\n\nmessage\n"
  );
  object(Kind::Commit, text.into_bytes())
}

/// The served repository (one push of the pack's every type, then two pushes of no object) pushed to again: the pack's
/// objects once more (each held already, so no position); a blob, a tree and a commit, handed in blob first; an
/// annotated tag alone; and a blob alone, each moving a green to its last object. The commit made.
fn pushed_again() -> (served::Served, ObjectId) {
  let mut served = served::served();
  let (repository, store) = (&mut served.repository, &mut served.store);
  let objects = served.objects.clone();
  served::commit(repository, store, &objects, &[(SIDE, SECOND)]);
  let blob = object(Kind::Blob, b"step 6a\n".to_vec());
  let mut tree = b"100644 new.txt\0".to_vec();
  tree.extend_from_slice(blob.id.as_bytes());
  let tree = object(Kind::Tree, tree);
  let made = commit_object(tree.id, served::id(THIRD), 1_700_000_000);
  let head = made.id.to_string();
  served::commit(
    repository,
    store,
    &[blob, tree, made.clone()],
    &[(MAIN, &head)],
  );
  let tag = object(
    Kind::Tag,
    format!(
      "object {}\ntype commit\ntag v2\ntagger T A Gger <tagger@example.com> 1700000001 +0000\n\nmessage\n",
      made.id
    )
    .into_bytes(),
  );
  let tagged = tag.id.to_string();
  served::commit(repository, store, &[tag], &[(4, &tagged)]);
  let alone = object(Kind::Blob, b"a blob alone\n".to_vec());
  let blob_head = alone.id.to_string();
  served::commit(repository, store, &[alone], &[(5, &blob_head)]);
  (served, made.id)
}

/// The positions a repository gave, each with its type as [`Repository::kind_at`] reads it, from 0 to the first it did
/// not give.
fn types_given(repository: &Repository) -> Vec<Kind> {
  (0..)
    .map_while(|position| repository.kind_at(position))
    .collect()
}

/// Walks `repository`'s runs from `0` to `given`, asserting each run stays within `given` and every position in it
/// agrees with [`Repository::kind_at`] and [`Repository::kind_run_at`]. Returns the run count and the positions whose
/// runs are not blobs.
fn walk_kind_runs(repository: &Repository, given: u64) -> (u64, Vec<u64>) {
  let (mut at, mut runs, mut not_blobs) = (0_u64, 0_u64, Vec::new());
  while at < given {
    let (end, kind) = repository.kind_run_at(at).unwrap();
    assert!(at < end && end <= given, "run [{at}, {end}) of {given}");
    for position in at..end {
      assert_eq!(
        repository.kind_at(position),
        Some(kind),
        "position {position}"
      );
      assert_eq!(repository.kind_run_at(position), Some((end, kind)));
    }
    if kind != Kind::Blob {
      not_blobs.extend(at..end);
    }
    runs += 1;
    at = end;
  }
  (runs, not_blobs)
}

/// Step 6a (A-639; the store's runs by type): do push a repository five times more after its first (a push of objects
/// held already, so no position; a commit, tree and blob handed in blob first; a tag alone; a blob alone; and two
/// pushes of no object before them), then walk its positions by [`Repository::kind_run_at`] run after run. Expect: each
/// run's positions all of the type [`Repository::kind_at`] reads for each, the runs covering every position given and
/// nothing past it, and the positions of the runs not blobs exactly the positions whose type is not a blob.
#[test]
fn step6a_the_stores_type_runs_cover_each_position_with_its_own_type() {
  let (served, _) = pushed_again();
  let repository = &served.repository;
  let types = types_given(repository);
  let given = u64::try_from(types.len()).unwrap();
  assert!(types.contains(&Kind::Tag) && types.contains(&Kind::Blob));
  let (runs, not_blobs) = walk_kind_runs(repository, given);
  assert_eq!(repository.kind_run_at(given), None);
  let expected: Vec<u64> = (0..given)
    .filter(|position| types[usize::try_from(*position).unwrap()] != Kind::Blob)
    .collect();
  assert_eq!(not_blobs, expected);
  // The pack's four types, the commit's three, the tag's and the blob's: nine runs.
  assert_eq!(runs, 9);
}

/// Step 6a (A-639, `list-objects-filter.c`): do clone the pushed-again repository's new commit through the store's own
/// graph under `blob:none` and under `blob:limit=10`. Expect: the objects its reached set holds whose type (and, for a
/// blob under the limit, size) the filter admits, read a position at a time beside it; the reached set used; windows
/// sieved by type runs; and no fault.
#[test]
fn step6a_a_store_clone_sieved_by_its_type_runs_sends_what_each_object_decides() {
  let (served, made) = pushed_again();
  let graph = StoreGraph::new(&served.repository, &served.store, &REFS);
  let head = graph.node(&made).unwrap();
  let (green, version) = graph.reached_head(head).unwrap();
  let reached = graph.reached_set(green, version).unwrap();
  let wants = [made];
  for filter in [Filter::BlobNone, Filter::BlobLimit(10)] {
    let request = Request {
      wants: &wants,
      haves: &[],
      done: true,
      wait_for_done: false,
      shallow: &[],
      deepen: None,
      filter: Some(&filter),
      sparse: None,
      include_tag: false,
      thin: false,
    };
    let outcome = negotiate(&graph, &request, &mut Admission::new(u64::MAX)).unwrap();
    let Answer::Pack(pack) = outcome.answer else {
      panic!("a clone is answered with a pack");
    };
    let expected: Vec<u64> = reached
      .iter()
      .filter(|position| {
        let kind = served.repository.kind_at(*position).unwrap();
        filter.admits(kind, graph.size(*position), 0)
      })
      .collect();
    assert_eq!(
      pack.objects.iter().collect::<Vec<_>>(),
      expected,
      "{filter:?}"
    );
    assert_eq!(outcome.counters.reached, 1);
    assert!(outcome.counters.blobless_set_intersections > 0);
    assert_eq!(graph.fault(), None);
  }
}

/// Builds a tree and commit over `files` for tight-admission and explicit-want store fixtures.
fn tree_and_commit(files: &[&Object]) -> [Object; 2] {
  let mut raw = Vec::new();
  for (idx, blob) in files.iter().enumerate() {
    raw.extend_from_slice(format!("100644 f-{idx:06}\0").as_bytes());
    raw.extend_from_slice(blob.id.as_bytes());
  }
  let tree = object(Kind::Tree, raw);
  let text = format!(
    "tree {}\nauthor A <a@example.com> 1700000000 +0000\ncommitter A <a@example.com> 1700000000 +0000\n\nfixture\n",
    tree.id
  );
  [tree, object(Kind::Commit, text.into_bytes())]
}

/// Repository with 2,048 alternating small/large blobs, a full ref (single run), a subset ref
/// (scattered bitmap), and an explicit-tree ref.
struct SizedFixture {
  repository: Repository,
  storage: ContentStore,
  blobs: Vec<Object>,
  full_tree: ObjectId,
  full_commit: ObjectId,
  subset_tree: ObjectId,
  subset_commit: ObjectId,
}

impl SizedFixture {
  fn build() -> SizedFixture {
    let mut blobs: Vec<Object> = (0..2_048_u32)
      .map(|i| {
        let mut bytes = i.to_le_bytes().to_vec();
        if i % 2 == 1 {
          bytes.extend_from_slice(b"-large");
        }
        object(Kind::Blob, bytes)
      })
      .collect();
    blobs.sort_by_key(|blob| blob.id);
    let all_refs: Vec<&Object> = blobs.iter().collect();
    let [full_tree, full_commit] = tree_and_commit(&all_refs);
    let subset_refs: Vec<&Object> = all_refs.iter().copied().step_by(2).collect();
    let [subset_tree, subset_commit] = tree_and_commit(&subset_refs);
    let mut repository = Repository::new(ObjectFormat::Sha1);
    let mut storage = ContentStore::new(1 << 26, 1 << 10).unwrap();
    let mut first = blobs.clone();
    first.push(full_tree.clone());
    first.push(full_commit.clone());
    served::commit(
      &mut repository,
      &mut storage,
      &first,
      &[(1, &full_commit.id.to_string())],
    );
    served::commit(
      &mut repository,
      &mut storage,
      &[subset_tree.clone(), subset_commit.clone()],
      &[(2, &subset_commit.id.to_string())],
    );
    served::commit(
      &mut repository,
      &mut storage,
      &[],
      &[(3, &full_tree.id.to_string())],
    );
    SizedFixture {
      repository,
      storage,
      blobs,
      full_tree: full_tree.id,
      full_commit: full_commit.id,
      subset_tree: subset_tree.id,
      subset_commit: subset_commit.id,
    }
  }
}

/// Outcome of [`run_budgeted_fetch`].
enum BudgetedFetch {
  Pack {
    ids: BTreeSet<ObjectId>,
    charged: u64,
    steps: u64,
    max_want_charge: u64,
  },
  Refused {
    refusal: NegotiationRefusal,
    charge_delta: u64,
  },
}

/// Runs one-unit `begin`/`step` selection over `graph` and records exact admission deltas.
fn run_budgeted_fetch(
  graph: &StoreGraph<'_>,
  wants: &[ObjectId],
  filter: &Filter,
  room: u64,
) -> BudgetedFetch {
  let mut admission = Admission::new(room);
  let request = Request {
    wants,
    haves: &[],
    done: true,
    wait_for_done: false,
    shallow: &[],
    deepen: None,
    filter: Some(filter),
    sparse: None,
    include_tag: false,
    thin: false,
  };
  let Begun::Selecting(mut pending) = begin(graph, &request, &mut admission).unwrap() else {
    panic!("expected selection");
  };
  let (mut steps, mut max_want_charge) = (0_u64, 0_u64);
  loop {
    let before = admission.left();
    steps += 1;
    let out = match pending.step(graph, &mut admission, &mut || true) {
      Ok(out) => out,
      Err(refusal) => {
        return BudgetedFetch::Refused {
          refusal,
          charge_delta: before - admission.left(),
        };
      }
    };
    if last_unit() == UnitKind::Wants {
      max_want_charge = max_want_charge.max(before - admission.left());
    }
    if let Some(outcome) = out {
      let Answer::Pack(pack) = outcome.answer else {
        panic!("expected pack");
      };
      let ids = pack.objects.iter().map(|pos| graph.id(pos)).collect();
      return BudgetedFetch::Pack {
        ids,
        charged: room - admission.left(),
        steps,
        max_want_charge,
      };
    }
  }
}

/// Step 6a (P2 #1 & #2): do run `blob:limit=8` at 1,024 B budget (single-run source, scattered
/// output), `blob:none` at 384 B budget (scattered bitmap source, two-object output), and
/// `blob:none` at 308 B budget (4 B left for kept storage). Expect: both tight budgets succeed at
/// or below parent charges (320 B and 312 B) with exact IDs, and the 308 B request returns
/// `PastAdmission` with zero charge delta on the refused step.
#[test]
fn step6a_tight_admission_parity_and_refusal_before_alloc() {
  let fx = SizedFixture::build();
  let refs = [
    NamedRef {
      name: b"refs/heads/full",
      green: 1,
    },
    NamedRef {
      name: b"refs/heads/subset",
      green: 2,
    },
  ];
  let graph = StoreGraph::new(&fx.repository, &fx.storage, &refs);

  let BudgetedFetch::Pack {
    ids: sizes_ids,
    charged: sizes_charged,
    ..
  } = run_budgeted_fetch(&graph, &[fx.full_commit], &Filter::BlobLimit(8), 1_024)
  else {
    panic!("expected sizes pack");
  };
  let mut expected_sizes: BTreeSet<ObjectId> = fx
    .blobs
    .iter()
    .filter(|b| b.content.len() < 8)
    .map(|b| b.id)
    .collect();
  expected_sizes.insert(fx.full_tree);
  expected_sizes.insert(fx.full_commit);
  assert_eq!(sizes_ids, expected_sizes);
  assert!(sizes_charged <= 320, "sizes charged {sizes_charged} > 320");

  let BudgetedFetch::Pack {
    ids: prefix_ids,
    charged: prefix_charged,
    steps: prefix_steps,
    ..
  } = run_budgeted_fetch(&graph, &[fx.subset_commit], &Filter::BlobNone, 384)
  else {
    panic!("expected prefix pack");
  };
  let expected_prefix = BTreeSet::from([fx.subset_tree, fx.subset_commit]);
  assert_eq!(prefix_ids, expected_prefix);
  assert!(
    prefix_charged <= 312,
    "prefix charged {prefix_charged} > 312"
  );
  assert!(prefix_steps <= 16, "prefix took {prefix_steps} steps");

  let refused = run_budgeted_fetch(&graph, &[fx.subset_commit], &Filter::BlobNone, 308);
  assert!(matches!(
    refused,
    BudgetedFetch::Refused {
      refusal: NegotiationRefusal::PastAdmission(_),
      charge_delta: 0,
    }
  ));
}

/// Step 6a (P2 #3): do run `combine:object:type=blob+blob:limit=8` with an explicit tree want so
/// `WantsReached` inserts into a settled bitmap handed over by `Held::from_charged`. Expect:
/// exact 1,025 IDs, total charge at or below parent (360 B), and zero extra charge on want insert.
#[test]
fn step6a_explicit_want_on_settled_bitmap_transfers_bits_directly() {
  let fx = SizedFixture::build();
  let refs = [
    NamedRef {
      name: b"refs/heads/full",
      green: 1,
    },
    NamedRef {
      name: b"refs/tags/explicit-tree",
      green: 3,
    },
  ];
  let graph = StoreGraph::new(&fx.repository, &fx.storage, &refs);
  let filter = Filter::Combine(vec![Filter::ObjectType(Kind::Blob), Filter::BlobLimit(8)]);
  let BudgetedFetch::Pack {
    ids,
    charged,
    max_want_charge,
    ..
  } = run_budgeted_fetch(&graph, &[fx.full_commit, fx.full_tree], &filter, 65_536)
  else {
    panic!("expected want-tree pack");
  };
  let mut expected: BTreeSet<ObjectId> = fx
    .blobs
    .iter()
    .filter(|b| b.content.len() < 8)
    .map(|b| b.id)
    .collect();
  expected.insert(fx.full_tree);
  assert_eq!(ids, expected);
  assert!(charged <= 360, "want-tree charged {charged} > 360");
  assert_eq!(max_want_charge, 0);
}

/// Step 6a (P2 #4 & P3 #5): do filter a four-container bitmap with a two-container empty gap under
/// `blob:none`, and filter a 2,048-blob run under `blob:limit=300`. Expect: the gap search
/// finishes in bounded container turns with exact IDs, and `blob:limit` queries `kind_run` once
/// per type run (3 calls total, not once per blob).
#[test]
fn step6a_bounded_gap_search_and_blob_limit_kind_run_reuse() {
  let gap_pushes: [&[(Kind, u64)]; 1] = [&[
    (Kind::Commit, 1),
    (Kind::Tree, 1),
    (Kind::Blob, 4 * 65_536 - 2),
  ]];
  let gap_graph = Landed::of(
    &gap_pushes,
    |pos| pos % 2 == 0 && !(65_536..3 * 65_536).contains(&pos),
    true,
  );
  let (gap_sent, _, gap_units) = clone_under(&gap_graph, &Filter::BlobNone, Some(1));
  assert_eq!(gap_sent, gap_graph.oracle(&Filter::BlobNone));
  assert!(gap_units <= 20, "gap clone took {gap_units} units");

  let sized_pushes: [&[(Kind, u64)]; 1] =
    [&[(Kind::Commit, 1), (Kind::Tree, 1), (Kind::Blob, 2_048)]];
  let sized_graph = Landed::of(&sized_pushes, |_| true, true);
  let (sized_sent, _, _) = clone_under(&sized_graph, &Filter::BlobLimit(300), Some(1));
  assert_eq!(sized_sent, sized_graph.oracle(&Filter::BlobLimit(300)));
  assert_eq!(sized_graph.kind_run_calls.get(), 3);
}

/// A-615 part 2 (`list-objects-filter-options.c` `gently_parse_list_objects_filter`; rev-list-options "--filter"): do
/// parse every spec git reads, units included, and a combination with percent-encoded sub-specs. Expect: each filter, a
/// unit multiplying by 2^10, 2^20 or 2^30, the combination's sub-specs decoded; `sparse:oid` served with its patterns
/// alone (A-640 part 4), refused without them and within a combination.
#[test]
fn every_spec_git_reads_parses_to_its_filter() {
  let cases: [(&[u8], Filter); 13] = [
    (b"blob:none", Filter::BlobNone),
    (b"blob:limit=0", Filter::BlobLimit(0)),
    (b"blob:limit=1024", Filter::BlobLimit(1024)),
    (b"blob:limit=1k", Filter::BlobLimit(1 << 10)),
    (b"blob:limit=2M", Filter::BlobLimit(2 << 20)),
    (b"blob:limit=3g", Filter::BlobLimit(3 << 30)),
    (b"tree:0", Filter::TreeDepth(0)),
    (b"tree:3", Filter::TreeDepth(3)),
    (b"object:type=commit", Filter::ObjectType(Kind::Commit)),
    (b"object:type=blob", Filter::ObjectType(Kind::Blob)),
    (
      b"combine:blob:none+tree:2",
      Filter::Combine(vec![Filter::BlobNone, Filter::TreeDepth(2)]),
    ),
    (
      b"combine:blob%3Alimit%3D10+object%3atype%3dtree",
      Filter::Combine(vec![Filter::BlobLimit(10), Filter::ObjectType(Kind::Tree)]),
    ),
    (
      b"sparse:oid=main:.sparse",
      Filter::SparseOid(b"main:.sparse".to_vec()),
    ),
  ];
  for (spec, filter) in cases {
    assert_eq!(Filter::parse(spec), Ok(filter), "{spec:?}");
  }
  let sparse = Filter::parse(b"sparse:oid=abc").unwrap();
  assert_eq!(check_served(&sparse, true), Ok(()));
  assert_eq!(check_served(&sparse, false), Err(Refusal::SparseOid));
  let combined = Filter::parse(b"combine:blob:none+sparse:oid=abc").unwrap();
  assert_eq!(check_served(&combined, true), Err(Refusal::SparseCombined));
  assert_eq!(
    check_served(&Filter::parse(b"combine:blob:none+tree:1").unwrap(), false),
    Ok(())
  );
}

/// A-615 part 2: do parse specs git refuses, and the forms git reads that no client writes. Expect: each refused by
/// kind: an unknown spec, a number not canonical decimal or past 64 bits, a unit git does not know, a type git does not
/// know, an empty combination or sub-spec, a reserved byte in a sub-spec, a nested combination, and `sparse:path`.
#[test]
fn a_spec_out_of_its_grammar_is_refused_by_kind() {
  let cases: [(&[u8], Refusal); 17] = [
    (b"blob:all", Refusal::Unknown),
    (b"", Refusal::Unknown),
    (b"tree", Refusal::Unknown),
    (b"blob:limit=", Refusal::Number),
    (b"blob:limit=-1", Refusal::Number),
    (b"blob:limit=0x10", Refusal::Number),
    (b"blob:limit=010", Refusal::Number),
    (b"blob:limit=1t", Refusal::Number),
    (b"blob:limit=18446744073709551616", Refusal::Number),
    (b"blob:limit=17179869184g", Refusal::Number),
    (b"tree:-1", Refusal::Number),
    (b"object:type=ofs-delta", Refusal::Type),
    (b"combine:", Refusal::Empty),
    (b"combine:blob:none+", Refusal::Empty),
    (b"combine:blob:none+tree:1~", Refusal::Reserved),
    (b"combine:combine%3Ablob%3Anone", Refusal::NestedCombine),
    (b"sparse:path=/x", Refusal::SparsePath),
  ];
  for (spec, refusal) in cases {
    assert_eq!(Filter::parse(spec), Err(refusal), "{spec:?}");
  }
}

/// A-615 part 2 (`list-objects-filter.c`): do ask each filter of each kind, size and depth. Expect: commits and tags
/// always sent but under `object:type`; `blob:limit` sending blobs smaller than its limit; `tree:` sending trees and
/// blobs less deep than its depth; a combination what all send; and only the filters with no depth deciding by row.
#[test]
fn each_filter_admits_as_git_filters() {
  blob_filters_admit_by_size();
  tree_depth_admits_by_depth();
  object_type_and_combinations_admit_as_git_does();
  only_the_filters_with_no_depth_decide_by_row();
}

/// `blob:limit` sends blobs smaller than its limit and every other object; `blob:none` no blob.
fn blob_filters_admit_by_size() {
  let limit = Filter::BlobLimit(10);
  assert!(limit.admits(Kind::Blob, 9, 7) && !limit.admits(Kind::Blob, 10, 0));
  assert!(limit.admits(Kind::Tree, 1000, 0) && limit.admits(Kind::Commit, 0, 0));
  let none = Filter::BlobNone;
  assert!(!none.admits(Kind::Blob, 0, 0) && none.admits(Kind::Tree, 0, 9));
}

/// `tree:` sends trees and blobs less deep than its depth, and commits and tags always.
fn tree_depth_admits_by_depth() {
  let depth = Filter::TreeDepth(2);
  assert!(depth.admits(Kind::Tree, 0, 1) && !depth.admits(Kind::Tree, 0, 2));
  assert!(depth.admits(Kind::Blob, 0, 1) && !depth.admits(Kind::Blob, 0, 2));
  assert!(depth.admits(Kind::Commit, 0, 99) && depth.admits(Kind::Tag, 0, 99));
  assert!(!Filter::TreeDepth(0).admits(Kind::Tree, 0, 0));
}

/// `object:type` sends its type alone; a combination what all its filters send.
fn object_type_and_combinations_admit_as_git_does() {
  let trees = Filter::ObjectType(Kind::Tree);
  assert!(
    trees.admits(Kind::Tree, 0, 5)
      && !trees.admits(Kind::Commit, 0, 0)
      && !trees.admits(Kind::Blob, 0, 0)
  );
  let both = Filter::Combine(vec![Filter::BlobLimit(5), Filter::TreeDepth(2)]);
  assert!(
    both.admits(Kind::Blob, 4, 1)
      && !both.admits(Kind::Blob, 4, 2)
      && !both.admits(Kind::Blob, 5, 1)
  );
}

/// Only the filters with no depth decide by row; a depth filter reaches only less deep than its depth.
fn only_the_filters_with_no_depth_decide_by_row() {
  let limit = Filter::BlobLimit(10);
  let none = Filter::BlobNone;
  let depth = Filter::TreeDepth(2);
  let trees = Filter::ObjectType(Kind::Tree);
  let both = Filter::Combine(vec![Filter::BlobLimit(5), Filter::TreeDepth(2)]);
  assert!(none.is_per_object() && limit.is_per_object() && trees.is_per_object());
  assert!(!depth.is_per_object() && !both.is_per_object());
  assert!(depth.reaches(1) && !depth.reaches(2));
  assert!(!Filter::ObjectType(Kind::Commit).reaches(0) && trees.reaches(100));
}
