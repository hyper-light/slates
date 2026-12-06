use std::collections::BTreeMap;

use super::{Filter, Refusal, check_served};
use crate::Admission;
use crate::negotiation::{Answer, Begun, CommitRow, Counters, Graph, Request, begin, negotiate};
use crate::object_name::{Kind, ObjectFormat, ObjectId, name_of};
use crate::positions::Positions;
use crate::served::{self, MAIN, REFS, SECOND, SIDE, THIRD};
use crate::store::{Repository, StoreGraph};
use crate::unpack::Object;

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
