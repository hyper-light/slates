//! The child map's tests (A-759): an ordered map of names is the oracle, over generated runs of sets and removals,
//! every map made along the way read again whole afterwards (a map is persistent: a later change never touches it).

use super::*;
use proptest::prelude::*;
use std::collections::BTreeMap;

/// A store of its own: the nodes pushed, the first a revision being built made, and paths as `/d/<name>`.
#[derive(Default)]
struct Store {
  /// The nodes.
  nodes: Vec<MapNode>,
  /// The nodes committed: those before this one; the rest are the revision's own.
  committed: usize,
  /// The paths, by number.
  paths: Vec<String>,
}

impl MapRead for Store {
  fn map_node(&self, handle: u32) -> Option<NodeRef<'_>> {
    self.nodes.get(handle as usize).map(MapNode::as_ref)
  }
  fn key_path(&self, key: usize) -> Option<&str> {
    self.paths.get(key).map(String::as_str)
  }
}

impl MapWrite for Store {
  fn push_map_node(&mut self, node: MapNode) -> Option<u32> {
    self.nodes.push(node);
    u32::try_from(self.nodes.len() - 1).ok()
  }
  fn staged(&self, handle: u32) -> bool {
    handle as usize >= self.committed && (handle as usize) < self.nodes.len()
  }
  fn map_node_mut(&mut self, handle: u32) -> Option<&mut MapNode> {
    self.nodes.get_mut(handle as usize)
  }
}

impl Store {
  /// The path number of `/<directory>/<name>`, interned.
  fn key(&mut self, directory: &str, name: &str) -> usize {
    let path = format!("/{directory}/{name}");
    match self.paths.iter().position(|held| *held == path) {
      Some(at) => at,
      None => {
        self.paths.push(path);
        self.paths.len() - 1
      }
    }
  }

  /// The map of `root` as names and ids, read `most` at a time through the cursor ([`entries_after`]).
  fn read_by_cursor(&self, root: u32, most: usize) -> Vec<(String, usize)> {
    let mut read: Vec<(String, usize)> = Vec::new();
    loop {
      let after = read.last().map(|(name, _)| name.clone());
      let (part, more) = entries_after(self, root, after.as_deref(), most).unwrap();
      assert!(part.len() <= most);
      read.extend(part.into_iter().map(|(key, id)| {
        (
          self
            .key_name(u32::try_from(key).unwrap())
            .unwrap()
            .to_owned(),
          usize::try_from(id.0).unwrap(),
        )
      }));
      if !more {
        return read;
      }
    }
  }

  /// The map of `root` as names and ids.
  fn read(&self, root: u32) -> Vec<(String, usize)> {
    entries(self, root)
      .unwrap()
      .into_iter()
      .map(|(key, id)| {
        (
          self
            .key_name(u32::try_from(key).unwrap())
            .unwrap()
            .to_owned(),
          usize::try_from(id.0).unwrap(),
        )
      })
      .collect()
  }
}

/// One change to a map.
#[derive(Clone, Debug)]
enum Change {
  /// A name set to an id, under one of two directories (a copy's source path or its own).
  Set(u16, bool, usize),
  /// A name removed.
  Remove(u16),
}

/// A name of the run: a few thousand, so maps grow several levels deep.
fn name(number: u16) -> String {
  format!("n{number:05}")
}

/// The map of `root` reads as `model`, whole and by a cursor of `page` names at a time.
fn assert_reads_as_the_model(
  store: &Store,
  root: u32,
  model: &BTreeMap<String, usize>,
  page: usize,
) {
  assert_eq!(
    store.read(root),
    model.clone().into_iter().collect::<Vec<_>>()
  );
  assert_eq!(
    store.read_by_cursor(root, page),
    model.clone().into_iter().collect::<Vec<_>>()
  );
}

/// Applies `changes` to an empty map and to the model, committing (a revision's end) after every `batch` of them;
/// the map is the model's after every change, and every committed map reads again at the end as it did then.
fn run(changes: &[Change], batch: usize) {
  let mut store = Store::default();
  let mut root = EMPTY;
  let mut model: BTreeMap<String, usize> = BTreeMap::new();
  let mut committed = Vec::new();
  for (at, change) in changes.iter().enumerate() {
    match *change {
      Change::Set(number, copy, id) => {
        let key = store.key(if copy { "source" } else { "own" }, &name(number));
        root = set(
          &mut store,
          root,
          key,
          NodeRevisionId(u32::try_from(id).unwrap()),
        )
        .unwrap();
        model.insert(name(number), id);
      }
      Change::Remove(number) => {
        root = remove(&mut store, root, &name(number)).unwrap();
        model.remove(&name(number));
      }
    }
    let check = at % CHECK_EVERY == 0 || at + 1 == changes.len();
    if check {
      assert_reads_as_the_model(&store, root, &model, 1 + at % 13);
    }
    if (at + 1) % batch == 0 {
      store.committed = store.nodes.len();
      if check || committed.len() < CHECK_EVERY {
        committed.push((root, model.clone()));
      }
    }
  }
  for (root, model) in committed {
    assert_eq!(
      store.read(root),
      model.into_iter().collect::<Vec<_>>(),
      "a committed map changed"
    );
  }
}

/// How often a run's map is read against the model: every 97th change, and the last (each read is the whole map).
const CHECK_EVERY: usize = 97;

/// A-759. Do: set 5,000 names in shuffled order (a map four levels deep at most), replace every third under the other
/// directory's path, then remove all but a few. Expect: after every change the map is the model's, in name order, and
/// every map made before reads as it did.
#[test]
fn a_large_map_stays_the_models_through_sets_replacements_and_removals() {
  let mut changes = Vec::new();
  let mut order: Vec<u16> = (0..5_000).collect();
  order.sort_by_key(|number| (u64::from(*number) * 2_654_435_761) % 5_003);
  for (at, number) in order.iter().enumerate() {
    changes.push(Change::Set(*number, false, at));
  }
  for number in (0..5_000).step_by(3) {
    changes.push(Change::Set(number, true, 100_000 + usize::from(number)));
  }
  for number in order.iter().skip(7) {
    changes.push(Change::Remove(*number));
  }
  changes.push(Change::Remove(9_999));
  for batch in [1, 7, 50] {
    run(&changes, batch);
  }
}

/// A-759. Do: a set of 33 names (one split), removals down to none, a removal from the empty map. Expect: the model's
/// map each time, empty at the end.
#[test]
fn a_map_splits_and_empties() {
  let mut changes: Vec<Change> = (0..33)
    .map(|number| Change::Set(number, false, usize::from(number)))
    .collect();
  changes.extend((0..33).map(Change::Remove));
  changes.push(Change::Remove(0));
  for batch in [1, 5] {
    run(&changes, batch);
  }
}

/// Oracle diff row: `(child_name, source_node_rev_id, target_node_rev_id)`.
type ModelDiffRow = (String, Option<usize>, Option<usize>);

/// Oracle diff of two ordered maps in byte order: `(name, source_id, target_id)`.
fn model_diff(
  source: &BTreeMap<String, usize>,
  target: &BTreeMap<String, usize>,
) -> Vec<ModelDiffRow> {
  let mut out = Vec::new();
  for (name, &s_id) in source {
    match target.get(name) {
      None => out.push((name.clone(), Some(s_id), None)),
      Some(&t_id) if t_id != s_id => out.push((name.clone(), Some(s_id), Some(t_id))),
      Some(_) => {}
    }
  }
  for (name, &t_id) in target {
    if !source.contains_key(name) {
      out.push((name.clone(), None, Some(t_id)));
    }
  }
  out.sort_by(|left, right| left.0.cmp(&right.0));
  out
}

/// Drives [`diff_after`] across pages `(most, step_budget)` until completion, returning all diffs
/// and total skipped subtrees.
fn diff_by_cursor(
  store: &Store,
  source_root: u32,
  target_root: u32,
  most: usize,
  step_budget: usize,
) -> (Vec<ModelDiffRow>, u64) {
  let mut out = Vec::new();
  let mut after: Option<String> = None;
  let mut skips = 0u64;
  loop {
    let step = diff_after(
      store,
      (source_root, target_root),
      after.as_deref(),
      (most, step_budget),
    )
    .unwrap();
    assert!(step.diffs.len() <= most.max(1));
    skips = skips.saturating_add(step.skipped_subtrees);
    for raw in step.diffs {
      let item = match raw {
        RawDiff::Removed { key, source } => (
          store.key_name(key).unwrap().to_owned(),
          Some(usize::try_from(source.0).unwrap()),
          None,
        ),
        RawDiff::Added { key, target } => (
          store.key_name(key).unwrap().to_owned(),
          None,
          Some(usize::try_from(target.0).unwrap()),
        ),
        RawDiff::Changed {
          key,
          source,
          target,
        } => (
          store.key_name(key).unwrap().to_owned(),
          Some(usize::try_from(source.0).unwrap()),
          Some(usize::try_from(target.0).unwrap()),
        ),
      };
      out.push(item);
    }
    if !step.more {
      return (out, skips);
    }
    let next = store
      .key_name(step.resume_key.expect("resume key when more"))
      .unwrap()
      .to_owned();
    if let Some(prev) = &after {
      assert!(
        next > *prev,
        "cursor must advance strictly: {prev} -> {next}"
      );
    }
    after = Some(next);
  }
}

/// W12-E structural B-tree diff. Do: build a 600-entry committed map, commit a 1-entry addition,
/// and diff source vs target with `diff_after`. Expect: exact 1-entry diff matching the oracle AND
/// non-vacuous shared subtree skips (`skipped_subtrees >= 10`) in a single step.
#[test]
fn diff_after_skips_unchanged_subtrees_on_single_entry_update() {
  let mut store = Store::default();
  let mut root = EMPTY;
  let mut source_model = BTreeMap::new();
  for number in 0..600u16 {
    let key = store.key("trunk", &name(number));
    root = set(&mut store, root, key, NodeRevisionId(u32::from(number) + 1)).unwrap();
    source_model.insert(name(number), usize::from(number) + 1);
  }
  store.committed = store.nodes.len();
  let source_root = root;

  let added_name = "clamber-svn.txt";
  let added_key = store.key("trunk", added_name);
  let target_root = set(&mut store, source_root, added_key, NodeRevisionId(9_999)).unwrap();
  store.committed = store.nodes.len();
  let mut target_model = source_model.clone();
  target_model.insert(added_name.to_owned(), 9_999);

  let step = diff_after(&store, (source_root, target_root), None, (16, 64)).unwrap();
  assert!(
    !step.more,
    "600-entry single-file diff must complete in one bounded step"
  );
  assert!(
    step.skipped_subtrees >= 10,
    "expected shared subtree skips, got {}",
    step.skipped_subtrees
  );
  let (got, _) = diff_by_cursor(&store, source_root, target_root, 16, 64);
  assert_eq!(got, model_diff(&source_model, &target_model));

  // Verify tight step budgets and page=1 still reproduce the exact oracle.
  for (most, budget) in [(1, 1), (1, 3), (4, 7), (16, 64)] {
    let (paged, _) = diff_by_cursor(&store, source_root, target_root, most, budget);
    assert_eq!(paged, model_diff(&source_model, &target_model));
  }
}

proptest! {
  #![proptest_config(slates_test_seeds::unseeded(ProptestConfig::default()))]

  /// W12-E structural diff oracle. Do: apply two random sequences of sets/removals producing
  /// committed maps of arbitrary height and split boundaries, then diff them across varied page
  /// sizes and step budgets. Expect: exact equality with the `BTreeMap` oracle in both directions.
  #[test]
  fn diff_after_matches_model_across_splits_and_step_budgets(
    base_changes in proptest::collection::vec(
      proptest::strategy::Union::new([
        (0u16..180, any::<bool>(), 1usize..500)
          .prop_map(|(n, c, id)| Change::Set(n, c, id))
          .boxed(),
        (0u16..180).prop_map(Change::Remove).boxed(),
      ]),
      0..260,
    ),
    delta_changes in proptest::collection::vec(
      proptest::strategy::Union::new([
        (0u16..180, any::<bool>(), 501usize..1_000)
          .prop_map(|(n, c, id)| Change::Set(n, c, id))
          .boxed(),
        (0u16..180).prop_map(Change::Remove).boxed(),
      ]),
      0..120,
    ),
    most in 1usize..17,
    step_budget in 1usize..40,
  ) {
    let mut store = Store::default();
    let mut root = EMPTY;
    let mut base_model = BTreeMap::new();
    for change in &base_changes {
      match *change {
        Change::Set(number, copy, id) => {
          let key = store.key(if copy { "source" } else { "own" }, &name(number));
          root = set(&mut store, root, key, NodeRevisionId(u32::try_from(id).unwrap())).unwrap();
          base_model.insert(name(number), id);
        }
        Change::Remove(number) => {
          root = remove(&mut store, root, &name(number)).unwrap();
          base_model.remove(&name(number));
        }
      }
    }
    store.committed = store.nodes.len();
    let base_root = root;
    let mut head_model = base_model.clone();
    for change in &delta_changes {
      match *change {
        Change::Set(number, copy, id) => {
          let key = store.key(if copy { "source" } else { "own" }, &name(number));
          root = set(&mut store, root, key, NodeRevisionId(u32::try_from(id).unwrap())).unwrap();
          head_model.insert(name(number), id);
        }
        Change::Remove(number) => {
          root = remove(&mut store, root, &name(number)).unwrap();
          head_model.remove(&name(number));
        }
      }
    }
    store.committed = store.nodes.len();
    let head_root = root;
    let (forward, _) = diff_by_cursor(&store, base_root, head_root, most, step_budget);
    prop_assert_eq!(forward, model_diff(&base_model, &head_model));
    let (reverse, _) = diff_by_cursor(&store, head_root, base_root, most, step_budget);
    prop_assert_eq!(reverse, model_diff(&head_model, &base_model));
  }
}

proptest! {
  #![proptest_config(slates_test_seeds::unseeded(ProptestConfig::default()))]

  /// A-759. Do: a generated run of sets (under either directory) and removals over 200 names. Expect: the model's map
  /// after every change, and every map made before unchanged.
  #[test]
  fn a_generated_run_is_the_models(
    changes in proptest::collection::vec(
      proptest::strategy::Union::new([
        (0u16..200, any::<bool>(), 0usize..1_000)
          .prop_map(|(n, c, id)| Change::Set(n, c, id))
          .boxed(),
        (0u16..200).prop_map(Change::Remove).boxed(),
      ]),
      0..400,
    ),
    batch in 1usize..20,
  ) {
    run(&changes, batch);
  }
}

/// W12-E R1 P4 #1 (height-aware structural diff descent): Do build a committed height-2 tree
/// (`source`, 500 entries) and grow it into a committed height-3 tree (`target`, 1,200 entries) by
/// appending new entries at the right tail so `source` and `target` share height-1 internal
/// subtrees at mismatched heights. Expect: forward (`height 2 -> height 3`) and reverse
/// (`height 3 -> height 2`) diffs match the oracle AND achieve identical minimal subtree skip
/// counts (skipping shared height-1 internal subtrees in 1 unit instead of 32 leaf skips).
#[test]
fn diff_after_descends_taller_side_first_for_mismatched_tree_heights() {
  let mut store = Store::default();
  let mut root = EMPTY;
  let mut source_model = BTreeMap::new();
  for idx in 0..500u16 {
    let key = store.key("d", &name(idx));
    root = set(&mut store, root, key, NodeRevisionId(u32::from(idx))).unwrap();
    source_model.insert(name(idx), usize::from(idx));
  }
  store.committed = store.nodes.len();
  let source_root = root;
  let source_height = height_of(&store, source_root).unwrap();

  let mut target_model = source_model.clone();
  for idx in 500..1_200u16 {
    let key = store.key("d", &name(idx));
    root = set(&mut store, root, key, NodeRevisionId(u32::from(idx))).unwrap();
    target_model.insert(name(idx), usize::from(idx));
  }
  store.committed = store.nodes.len();
  let target_root = root;
  let target_height = height_of(&store, target_root).unwrap();
  assert!(
    target_height > source_height,
    "non-vacuity: target height ({target_height}) must exceed source height ({source_height})"
  );

  let (forward, fwd_skips) = diff_by_cursor(&store, source_root, target_root, 1_000, 1_000);
  let (reverse, rev_skips) = diff_by_cursor(&store, target_root, source_root, 1_000, 1_000);
  assert_eq!(forward, model_diff(&source_model, &target_model));
  assert_eq!(reverse, model_diff(&target_model, &source_model));
  assert!(
    fwd_skips > 0 && fwd_skips == rev_skips,
    "height-aware descent must skip shared height-1 subtrees symmetrically: fwd={fwd_skips}, rev={rev_skips}"
  );
}

/// W12-E R2 P3 #1 (`last_key_of` height bound against corrupt rightmost cycles): Do build two
/// distinct height-2 roots sharing a corrupt inner child whose leftmost child is a valid leaf
/// (so `height_of` returns `Some(2)`) while its rightmost child cycles back to itself, plus verify
/// a premature leaf at non-zero height. Expect: `diff_after` and `last_key_of` both terminate
/// immediately with `None` (`IndexRefusal::Corrupt`) instead of looping infinitely.
#[test]
fn last_key_of_and_diff_after_refuse_corrupt_rightmost_cycle_and_mismatched_leaf_height() {
  let mut store = Store::default();
  let k0 = u32::try_from(store.key("d", "a")).unwrap();
  let k1 = u32::try_from(store.key("d", "b")).unwrap();
  let k2 = u32::try_from(store.key("d", "c")).unwrap();
  let k3 = u32::try_from(store.key("d", "d")).unwrap();

  let leaf = store.push_map_node(MapNode::Leaf(vec![(k0, 1)])).unwrap();
  let cyclic_handle = u32::try_from(store.nodes.len()).unwrap();
  let cyclic = store
    .push_map_node(MapNode::Inner(vec![(k0, leaf), (k1, cyclic_handle)]))
    .unwrap();
  assert_eq!(cyclic, cyclic_handle);
  let source_root = store
    .push_map_node(MapNode::Inner(vec![(k0, cyclic), (k2, leaf)]))
    .unwrap();
  let target_root = store
    .push_map_node(MapNode::Inner(vec![(k0, cyclic), (k3, leaf)]))
    .unwrap();
  store.committed = store.nodes.len();

  assert_eq!(
    height_of(&store, source_root),
    Some(2),
    "non-vacuity: leftmost chain must have valid height 2 so diff_after reaches last_key_of"
  );
  assert_eq!(
    last_key_of(&store, cyclic, 1),
    None,
    "rightmost self-cycle must return None when height budget runs out"
  );
  assert_eq!(
    last_key_of(&store, leaf, 1),
    None,
    "leaf encountered at non-zero height must return None"
  );
  assert_eq!(
    diff_after(&store, (source_root, target_root), None, (16, 64)),
    None,
    "diff_after skipping shared cyclic subtree must return None (Corrupt) instead of hanging"
  );
}
