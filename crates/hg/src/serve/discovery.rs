//! Discovery's answers (A-619; §4.17.3 "Pull and clone" item 1): `heads`, `known`, `between`, `branches` and
//! `branchmap`, each written as 7.2's `wireprotov1server.py` writes it, over the served view a [`Repository`] presents.
//!
//! A stock client discovers what it lacks with `heads` and batches of `known` (7.2's `setdiscovery.py`: its own heads
//! asked first, then samples of what is still undecided, heads and their exponentially distant ancestors and the
//! roots' descendants, until nothing is). The legacy `between` and `branches` serve older clients' tree discovery, and
//! `between` with the null pair is every SSH session's handshake probe. Every answer is read off the served view at
//! one cut: its heads newest first, the null node for an empty repository, as `localrepo.heads` reverses
//! `headrevs()`; a branch's heads oldest first with closed heads kept, as `branchmap.branchheads(closed=True)`, and
//! the branches by name, the order 7.2's branch cache takes once written.

use super::{Refusal, Repository, Rev, RevSet, node_list, node_of, parents_of};
use crate::quote::{self, PATH_SAFE};
use crate::read::to_u64;
use crate::{Admission, NULL_NODE, Node, pushkey};

/// Format: the separator of a node list's items (`wireprototypes.encodelist`), and of `between`'s pairs.
const SPACE: u8 = b' ';

/// Format: the separator of a `between` pair's two nodes.
const PAIR: u8 = b'-';

/// Format: the end of an answer's line.
const NEWLINE: u8 = b'\n';

/// Format: `known`'s answer for a node the served view holds, and for one it does not.
const KNOWN: [u8; 2] = *b"01";

/// Appends `heads`'s answer (`wireprotov1server.heads`): the served view's heads, newest first, as hexadecimal nodes
/// joined by spaces, then a newline; an empty repository answers the null node, as 7.2's does.
pub fn heads(
  repo: &impl Repository,
  admission: &mut Admission,
  out: &mut Vec<u8>,
) -> Result<(), Refusal> {
  let heads = head_revs(repo, admission)?;
  if heads.is_empty() {
    pushkey::encode_hex(&NULL_NODE, out);
  }
  for (position, rev) in heads.iter().rev().enumerate() {
    if position > 0 {
      out.push(SPACE);
    }
    pushkey::encode_hex(&node_of(repo, *rev)?, out);
  }
  out.push(NEWLINE);
  Ok(())
}

/// The served view's heads, oldest first: the revisions no other revision names as a parent.
pub fn head_revs(repo: &impl Repository, admission: &mut Admission) -> Result<Vec<Rev>, Refusal> {
  if let Some(heads) = repo.maintained_topological_heads() {
    admission.charge_items::<Rev>(heads.len())?;
    return Ok(heads);
  }
  walked_head_revs(repo, admission)
}

/// [`head_revs`] by scanning every served revision's parents: the fallback for filtered views and
/// views without maintained topological heads, and the oracle maintained heads are held to.
pub(crate) fn walked_head_revs(
  repo: &impl Repository,
  admission: &mut Admission,
) -> Result<Vec<Rev>, Refusal> {
  let count = repo.count();
  let mut parents = RevSet::new(count, admission)?;
  for rev in 0..count {
    for parent in parents_of(repo, rev)?.into_iter().flatten() {
      parents.insert(parent);
    }
  }
  let heads = (0..count).filter(|rev| !parents.contains(*rev));
  admission.charge_items::<Rev>(heads.clone().count())?;
  Ok(heads.collect())
}

/// Appends `known`'s answer (`wireprotov1server.known`, `localrepo.known`): for each node of the space-separated list
/// `nodes`, `1` where the served view holds it and `0` where it does not; the null node, which 7.2 always holds, is `1`.
pub fn known(
  repo: &impl Repository,
  nodes: &[u8],
  admission: &mut Admission,
  out: &mut Vec<u8>,
) -> Result<(), Refusal> {
  let nodes = node_list(nodes, SPACE, admission)?;
  for node in &nodes {
    let held = *node == NULL_NODE || repo.rev(node).is_some();
    out.extend(KNOWN.get(usize::from(held)));
  }
  Ok(())
}

/// Appends `between`'s answer (`wireprotov1server.between`, `localrepo.between`): for each space-separated pair
/// `top-bottom`, a line of the first-parent ancestors of `top` at distances 1, 2, 4, 8 and on, before `bottom` or the
/// root is reached, as hexadecimal nodes joined by spaces. A top the served view does not hold is refused, as 7.2's
/// lookup of its parents fails; the bottom is compared, not looked up.
pub fn between(
  repo: &impl Repository,
  pairs: &[u8],
  admission: &mut Admission,
  out: &mut Vec<u8>,
) -> Result<(), Refusal> {
  if pairs.is_empty() {
    return Ok(());
  }
  for (at, pair) in pairs.split(|byte| *byte == SPACE).enumerate() {
    let nodes = node_list(pair, PAIR, admission)?;
    let [top, bottom] =
      <[Node; 2]>::try_from(nodes).map_err(|_| Refusal::Pair { at: to_u64(at) })?;
    between_pair(repo, top, bottom, out)?;
    out.push(NEWLINE);
  }
  Ok(())
}

/// One pair's line: walks first parents from `top`, writing the revision met at each power-of-two distance.
fn between_pair(
  repo: &impl Repository,
  top: Node,
  bottom: Node,
  out: &mut Vec<u8>,
) -> Result<(), Refusal> {
  let mut current = top;
  let mut distance: u64 = 0;
  let mut next_written: u64 = 1;
  let mut written = false;
  while current != bottom && current != NULL_NODE {
    let rev = repo
      .rev(&current)
      .ok_or(Refusal::UnknownNode { node: current })?;
    if distance == next_written {
      if written {
        out.push(SPACE);
      }
      pushkey::encode_hex(&current, out);
      written = true;
      next_written = next_written.saturating_mul(2);
    }
    current = match parents_of(repo, rev)? {
      [Some(first), _] => node_of(repo, first)?,
      [None, _] => NULL_NODE,
    };
    distance = distance.saturating_add(1);
  }
  Ok(())
}

/// Appends `branches`'s answer (`wireprotov1server.branches`, `localrepo.branches`): for each node of the
/// space-separated list `nodes` (the served view's tip when it is empty), a line of four hexadecimal nodes: the node,
/// the last of its first-parent run before a merge or a root, and that one's two parents. A node the served view does
/// not hold is refused, as 7.2's lookup of its parents fails.
pub fn branches(
  repo: &impl Repository,
  nodes: &[u8],
  admission: &mut Admission,
  out: &mut Vec<u8>,
) -> Result<(), Refusal> {
  let mut nodes = node_list(nodes, SPACE, admission)?;
  if nodes.is_empty() {
    admission.charge_items::<Node>(1)?;
    nodes.push(match repo.count().checked_sub(1) {
      Some(tip) => node_of(repo, tip)?,
      None => NULL_NODE,
    });
  }
  for top in nodes {
    let run = first_parent_run(repo, top)?;
    for (position, node) in run.iter().enumerate() {
      if position > 0 {
        out.push(SPACE);
      }
      pushkey::encode_hex(node, out);
    }
    out.push(NEWLINE);
  }
  Ok(())
}

/// `top`, the last revision of its first-parent run (where a revision has a second parent or no first one), and that
/// revision's parents, the null node for each that is missing.
fn first_parent_run(repo: &impl Repository, top: Node) -> Result<[Node; 4], Refusal> {
  if top == NULL_NODE {
    return Ok([NULL_NODE; 4]);
  }
  let mut rev = repo.rev(&top).ok_or(Refusal::UnknownNode { node: top })?;
  loop {
    match parents_of(repo, rev)? {
      [Some(first), None] => rev = first,
      [first, second] => {
        let node =
          |parent: Option<Rev>| parent.map_or(Ok(NULL_NODE), |parent| node_of(repo, parent));
        return Ok([top, node_of(repo, rev)?, node(first)?, node(second)?]);
      }
    }
  }
}

/// Appends `branchmap`'s answer (`wireprotov1server.branchmap`): a line for each named branch of the served view, by
/// name, of its name quoted as `urlreq.quote` quotes it and its heads (closed ones too) oldest first, as hexadecimal
/// nodes, the lines joined by newlines. A revision is its branch's head when no revision on its branch descends from it
/// ([`branch_head_revs`]).
pub fn branchmap(
  repo: &impl Repository,
  admission: &mut Admission,
  out: &mut Vec<u8>,
) -> Result<(), Refusal> {
  let mut heads = branch_head_revs(repo, admission)?;
  heads.sort_unstable_by(|left, right| {
    repo
      .branch(*left)
      .cmp(repo.branch(*right))
      .then(left.cmp(right))
  });
  let mut previous: Option<&[u8]> = None;
  for rev in heads {
    let branch = repo.branch(rev);
    if previous == Some(branch) {
      out.push(SPACE);
    } else {
      if previous.is_some() {
        out.push(NEWLINE);
      }
      quote::quote(branch, PATH_SAFE, out);
      out.push(SPACE);
      previous = Some(branch);
    }
    pushkey::encode_hex(&node_of(repo, rev)?, out);
  }
  Ok(())
}

/// Every branch's heads, oldest first, by 7.2's rule (A-667; `branchmap.py`, `_BaseBranchCache._process_new`: "A
/// branchhead is a revision such that no descendant is on the same branch"), closed heads kept, as the wire's
/// `branchmap` and `check:updated-heads` read them (`branchheads(closed=True)`, `all_nodes_are_heads`).
///
/// A revision with a child on its branch is no head. One without is a head unless a revision on its branch descends
/// from it through other branches: then it is an ancestor of a parent from another branch of a revision on its branch
/// (7.2's `uncertain`), since the path leaves its branch and the last revision off it is such a parent. So only a
/// branch whose candidates have children, all on other branches, is walked, and only from its highest such parent at or
/// above its lowest such candidate down to that candidate, as 7.2 walks `cl.ancestors(uncertain, floorrev)`; a
/// candidate with no child at all is a head, as 7.2 skips a branch whose heads are all topological ones.
///
/// Apart from 7.2 in one shape, on purpose: a merge whose parent on its branch is an ancestor of its other parent (as
/// `hg debugsetparents` makes one). 7.2's shortcut for one known head and one parent on the branch (`branchmap.py`
/// 478-483) never looks at the other parent, so it keeps a head the rule ends, and whether it does depends on how its
/// cache was updated (A-667's measurements); the rule is the one answer a server can give.
pub fn branch_head_revs(
  repo: &impl Repository,
  admission: &mut Admission,
) -> Result<Vec<Rev>, Refusal> {
  // Kept as its changesets landed, where the view keeps them (goal 93): O(branches), never the walk below.
  if let Some(heads) = repo.maintained_branch_heads() {
    admission.charge_items::<Rev>(heads.len())?;
    return Ok(heads);
  }
  walked_branch_head_revs(repo, admission)
}

/// [`branch_head_revs`] by its walk of the whole served view: the rule's own reading, which a view that keeps no heads
/// takes, and the oracle the kept heads are held to.
pub(crate) fn walked_branch_head_revs(
  repo: &impl Repository,
  admission: &mut Admission,
) -> Result<Vec<Rev>, Refusal> {
  let count = repo.count();
  let edges = Edges::of(repo, admission)?;
  let suspected = (0..count).filter(|rev| edges.suspect(*rev));
  admission.charge_items::<Rev>(suspected.clone().count())?;
  let mut suspects: Vec<Rev> = suspected.collect();
  suspects.sort_unstable_by(|left, right| {
    repo
      .branch(*left)
      .cmp(repo.branch(*right))
      .then(left.cmp(right))
  });
  let mut reach = RevSet::new(count, admission)?;
  let mut ended = RevSet::new(count, admission)?;
  for group in suspects.chunk_by(|left, right| repo.branch(*left) == repo.branch(*right)) {
    end_reached(repo, &edges, group, &mut reach, &mut ended)?;
  }
  let heads = (0..count).filter(|rev| !edges.continued.contains(*rev) && !ended.contains(*rev));
  admission.charge_items::<Rev>(heads.clone().count())?;
  Ok(heads.collect())
}

/// A parent from another branch of a revision on a branch (7.2's `uncertain`): that branch, and the parent.
type Reentry<'r> = (&'r [u8], Rev);

/// What one walk of the served view's parents finds for its branch heads.
struct Edges<'r> {
  /// The revisions a child on their own branch names as a parent: no heads.
  continued: RevSet,
  /// The revisions any child names as a parent: no topological heads.
  parented: RevSet,
  /// Every branch's parents from other branches, by branch and then revision.
  reentries: Vec<Reentry<'r>>,
}

impl<'r> Edges<'r> {
  /// The edges of `repo`'s served view, each charged before it is kept.
  fn of<R: Repository>(repo: &'r R, admission: &mut Admission) -> Result<Self, Refusal> {
    let count = repo.count();
    let mut edges = Edges {
      continued: RevSet::new(count, admission)?,
      parented: RevSet::new(count, admission)?,
      reentries: Vec::new(),
    };
    for rev in 0..count {
      let branch = repo.branch(rev);
      for parent in parents_of(repo, rev)?.into_iter().flatten() {
        edges.parented.insert(parent);
        if repo.branch(parent) == branch {
          edges.continued.insert(parent);
        } else {
          admission.charge_items::<Reentry<'r>>(1)?;
          edges.reentries.push((branch, parent));
        }
      }
    }
    edges.reentries.sort_unstable();
    Ok(edges)
  }

  /// Whether `rev` has no child on its branch but a child on another: a head unless a walk ends it.
  fn suspect(&self, rev: Rev) -> bool {
    !self.continued.contains(rev) && self.parented.contains(rev)
  }

  /// `branch`'s parents from other branches at or above `floor`, lowest first.
  fn reentries_of(&self, branch: &[u8], floor: Rev) -> &[Reentry<'r>] {
    let start = self
      .reentries
      .partition_point(|(of, parent)| (*of, *parent) < (branch, floor));
    let end = self.reentries.partition_point(|(of, _)| *of <= branch);
    self.reentries.get(start..end).unwrap_or_default()
  }
}

/// Marks in `ended` each of `group`, one branch's suspects lowest first, that is an ancestor of a parent from another
/// branch of a revision on that branch; `reach` is left empty, as it was found.
fn end_reached(
  repo: &impl Repository,
  edges: &Edges<'_>,
  group: &[Rev],
  reach: &mut RevSet,
  ended: &mut RevSet,
) -> Result<(), Refusal> {
  let Some(&floor) = group.first() else {
    return Ok(());
  };
  let reentries = edges.reentries_of(repo.branch(floor), floor);
  let Some(&(_, top)) = reentries.last() else {
    return Ok(());
  };
  for (_, parent) in reentries {
    reach.insert(*parent);
  }
  mark_ancestors(repo, reach, floor, top)?;
  for suspect in group {
    if reach.contains(*suspect) {
      ended.insert(*suspect);
    }
  }
  for rev in floor..=top {
    reach.remove(rev);
  }
  Ok(())
}

/// Adds to `reach` every ancestor at or above `floor` of what it holds from `top` down, walking each revision's parents
/// once, from the highest.
fn mark_ancestors(
  repo: &impl Repository,
  reach: &mut RevSet,
  floor: Rev,
  top: Rev,
) -> Result<(), Refusal> {
  for rev in (floor..=top).rev() {
    if reach.contains(rev) {
      for parent in parents_of(repo, rev)?.into_iter().flatten() {
        if parent >= floor {
          reach.insert(parent);
        }
      }
    }
  }
  Ok(())
}

#[cfg(test)]
#[path = "discovery_tests.rs"]
mod tests;

#[cfg(test)]
mod maintained_heads_tests {
  use core::cell::Cell;

  use proptest::prelude::*;
  use slates_vcs::ContentStore;

  use super::super::indexed::{Indexed, State};
  use super::super::{Refusal, Repository, Rev};
  use super::{NEWLINE, SPACE, head_revs, heads, walked_head_revs};
  use crate::index::{HgIndex, Log, NewChangeset};
  use crate::obsmarkers::{self, Date, Format, Marker, Metadata};
  use crate::phases::{Phase, PhaseHead};
  use crate::{Admission, NULL_NODE, Node, pushkey};

  /// Wrapper over [`Indexed`] counting every `parents()` call to prove O(H) unfiltered `heads`
  /// skips the O(N) parent scan.
  struct ParentCounted<'a> {
    view: &'a Indexed<'a>,
    parent_reads: Cell<u64>,
  }

  impl<'a> ParentCounted<'a> {
    fn new(view: &'a Indexed<'a>) -> Self {
      Self {
        view,
        parent_reads: Cell::new(0),
      }
    }
  }

  impl Repository for ParentCounted<'_> {
    fn count(&self) -> Rev {
      self.view.count()
    }
    fn node(&self, rev: Rev) -> Option<Node> {
      self.view.node(rev)
    }
    fn rev(&self, node: &Node) -> Option<Rev> {
      self.view.rev(node)
    }
    fn parents(&self, rev: Rev) -> [Option<Rev>; 2] {
      self
        .parent_reads
        .set(self.parent_reads.get().saturating_add(1));
      self.view.parents(rev)
    }
    fn branch(&self, rev: Rev) -> &[u8] {
      self.view.branch(rev)
    }
    fn closes(&self, rev: Rev) -> bool {
      self.view.closes(rev)
    }
    fn maintained_branch_heads(&self) -> Option<Vec<Rev>> {
      self.view.maintained_branch_heads()
    }
    fn maintained_topological_heads(&self) -> Option<Vec<Rev>> {
      self.view.maintained_topological_heads()
    }
    fn phase(&self, rev: Rev) -> Phase {
      self.view.phase(rev)
    }
    fn publishing(&self) -> bool {
      self.view.publishing()
    }
    fn bookmarks(&self) -> impl Iterator<Item = (&[u8], Node)> {
      self.view.bookmarks()
    }
    fn draft_roots(&self) -> impl Iterator<Item = Node> {
      self.view.draft_roots()
    }
    fn tags_file(&self, rev: Rev, admission: &mut Admission) -> Result<Option<Node>, Refusal> {
      self.view.tags_file(rev, admission)
    }
    fn markers(&self) -> impl Iterator<Item = Marker<'_>> {
      self.view.markers()
    }
  }

  fn room() -> Admission {
    Admission::new(1 << 24)
  }

  fn node_for(tag: u64) -> Node {
    let mut node = [0u8; 20];
    let bytes = tag.to_le_bytes();
    node[..8].copy_from_slice(&bytes);
    node[19] = u8::try_from((tag % 251).saturating_add(1)).unwrap_or(1);
    node
  }

  fn obs_marker(predecessor: &Node, successors: &[u8]) -> Vec<u8> {
    let marker = Marker {
      flags: 0,
      predecessor,
      successors,
      parents: None,
      date: Some(Date {
        seconds_bits: 0,
        offset_minutes: 0,
      }),
      metadata: Metadata::Sized {
        sizes: &[],
        bytes: &[],
      },
    };
    let mut payload = Vec::new();
    obsmarkers::encode(Format::V1, &[marker], &mut payload).expect("encode obsmarker");
    payload
  }

  fn walked_heads_wire(repo: &impl Repository) -> Vec<u8> {
    let revs = walked_head_revs(repo, &mut room()).expect("walked head revs");
    let mut out = Vec::new();
    if revs.is_empty() {
      pushkey::encode_hex(&NULL_NODE, &mut out);
    }
    for (pos, rev) in revs.iter().rev().enumerate() {
      if pos > 0 {
        out.push(SPACE);
      }
      pushkey::encode_hex(&repo.node(*rev).expect("head node"), &mut out);
    }
    out.push(NEWLINE);
    out
  }

  type CommitSpec = ([Option<usize>; 2], &'static [u8], bool);

  fn build_index(specs: &[CommitSpec]) -> (HgIndex, ContentStore, Vec<Node>) {
    let mut store = ContentStore::new(1 << 26, 1 << 12).expect("content store");
    let mut index = HgIndex::new();
    let mut nodes = Vec::with_capacity(specs.len());
    for (idx, (parents, branch, closed)) in specs.iter().enumerate() {
      let node = node_for(u64::try_from(idx).unwrap_or(0).saturating_add(1));
      let p1 = parents[0].map_or(NULL_NODE, |r| nodes[r]);
      let p2 = parents[1].map_or(NULL_NODE, |r| nodes[r]);
      let text = store
        .put(format!("commit-{idx}\n").as_bytes())
        .expect("put text");
      index
        .append_changesets(
          &mut store,
          &[NewChangeset {
            node,
            p1,
            p2,
            flags: 0,
            len: 8,
            text,
            manifest: NULL_NODE,
            closed: *closed,
            branch,
          }],
        )
        .expect("append changeset");
      nodes.push(node);
    }
    (index, store, nodes)
  }

  fn assert_view_matches_walk(
    index: &HgIndex,
    store: &ContentStore,
    state: State<'_>,
    expect_zero_parent_scans: bool,
  ) {
    let mut admission = room();
    let view = Indexed::new(
      index,
      store,
      state,
      (
        crate::render::StepCopy::unlearned(1 << 20, 64),
        &mut admission,
      ),
    )
    .expect("indexed view");
    let expected_revs = walked_head_revs(&view, &mut room()).expect("walked revs");
    let expected_wire = walked_heads_wire(&view);

    let counted = ParentCounted::new(&view);
    let actual_revs = head_revs(&counted, &mut room()).expect("head revs");
    let mut actual_wire = Vec::new();
    heads(&counted, &mut room(), &mut actual_wire).expect("heads wire");

    assert_eq!(
      actual_revs, expected_revs,
      "head_revs must match full DAG walk"
    );
    assert_eq!(
      actual_wire, expected_wire,
      "heads wire must match full DAG walk"
    );
    if expect_zero_parent_scans {
      assert_eq!(
        counted.parent_reads.get(),
        0,
        "unfiltered view must answer heads in O(H) without scanning parents"
      );
    }
  }

  /// Leap H3: do answer `discovery::heads` and `discovery::head_revs` over a 128-commit unfiltered
  /// `Indexed` repository with branches, closed heads, merges, and a second root. Expect exact
  /// equality with `walked_head_revs` and ZERO `parents()` calls (proving O(H) fast path runs).
  #[test]
  fn unfiltered_discovery_heads_uses_maintained_topological_heads_without_scanning_parents() {
    let mut specs: Vec<CommitSpec> = Vec::new();
    specs.push(([None, None], b"default", false));
    for rev in 1..120usize {
      specs.push(([Some(rev - 1), None], b"default", false));
    }
    specs.push(([Some(50), None], b"feature", false));
    specs.push(([Some(120), None], b"feature", false));
    specs.push(([Some(119), Some(121)], b"default", false));
    specs.push(([Some(80), None], b"closed-br", true));
    specs.push(([None, None], b"orphan-root", false));

    let (index, store, _nodes) = build_index(&specs);
    let state = State {
      roots: &[],
      bookmarks: &[],
      publishing: true,
      markers: &[],
    };
    assert_view_matches_walk(&index, &store, state, true);
  }

  /// Leap H3 oracle: do answer `discovery::heads` across empty, unfiltered, visible-draft,
  /// obsolete-pruned, secret-hidden, bookmark-pinned, revealed-ancestor, and rewrite-marker views.
  /// Expect exact match with the full DAG walk on every view and zero parent scans when unfiltered.
  #[test]
  fn discovery_heads_matches_full_dag_walk_across_unfiltered_and_filtered_views() {
    let (empty_idx, empty_store, _) = build_index(&[]);
    assert_view_matches_walk(
      &empty_idx,
      &empty_store,
      State {
        roots: &[],
        bookmarks: &[],
        publishing: true,
        markers: &[],
      },
      true,
    );

    // 0 -> 1 -> 2 (default), 0 -> 3 (feat), 1 -> 4 (rewritten successor)
    let (index, store, nodes) = build_index(&[
      ([None, None], b"default", false),
      ([Some(0), None], b"default", false),
      ([Some(1), None], b"default", false),
      ([Some(0), None], b"feat", false),
      ([Some(1), None], b"default", false),
    ]);

    // Visible draft root (nothing hidden): still unfiltered and exact.
    assert_view_matches_walk(
      &index,
      &store,
      State {
        roots: &[PhaseHead {
          phase: Phase::Draft,
          node: nodes[2],
        }],
        bookmarks: &[],
        publishing: false,
        markers: &[],
      },
      true,
    );

    // Obsolete pruned draft tip (node 2 pruned -> node 2 hidden, node 4 & node 3 remain heads).
    let prune_2 = obs_marker(&nodes[2], &[]);
    assert_view_matches_walk(
      &index,
      &store,
      State {
        roots: &[PhaseHead {
          phase: Phase::Draft,
          node: nodes[2],
        }],
        bookmarks: &[],
        publishing: false,
        markers: core::slice::from_ref(&prune_2),
      },
      false,
    );

    // Secret branch root (node 3 secret -> hidden).
    assert_view_matches_walk(
      &index,
      &store,
      State {
        roots: &[PhaseHead {
          phase: Phase::Secret,
          node: nodes[3],
        }],
        bookmarks: &[],
        publishing: false,
        markers: &[],
      },
      false,
    );

    // Bookmark pins obsolete draft node 2 -> stays visible, unfiltered.
    assert_view_matches_walk(
      &index,
      &store,
      State {
        roots: &[PhaseHead {
          phase: Phase::Draft,
          node: nodes[2],
        }],
        bookmarks: &[(b"pin".to_vec(), nodes[2])],
        publishing: false,
        markers: &[prune_2],
      },
      true,
    );

    // Obsolete draft ancestor (node 1 pruned, visible draft child node 2 reveals node 1).
    let prune_1 = obs_marker(&nodes[1], &[]);
    assert_view_matches_walk(
      &index,
      &store,
      State {
        roots: &[PhaseHead {
          phase: Phase::Draft,
          node: nodes[1],
        }],
        bookmarks: &[],
        publishing: false,
        markers: &[prune_1],
      },
      true,
    );

    // Rewrite marker: node 2 replaced by node 4 (draft root at 1; node 2 hidden, 4 visible).
    let rewrite_2_to_4 = obs_marker(&nodes[2], &nodes[4]);
    assert_view_matches_walk(
      &index,
      &store,
      State {
        roots: &[PhaseHead {
          phase: Phase::Draft,
          node: nodes[1],
        }],
        bookmarks: &[],
        publishing: false,
        markers: &[rewrite_2_to_4],
      },
      false,
    );
  }

  proptest! {
    #![proptest_config(slates_test_seeds::unseeded(proptest::test_runner::Config::default()))]

    /// Leap H3 proptest oracle: over random multi-branch DAGs with random phase roots (Draft/Secret),
    /// obsolescence prunes, bookmarks, and publishing flags, expect `discovery::heads` and
    /// `discovery::head_revs` to match the full DAG walk byte-for-byte, using zero parent scans
    /// whenever the served view serves the full changelog.
    #[test]
    fn proptest_discovery_heads_matches_full_walk_filtered_and_unfiltered(
      choices in proptest::collection::vec((any::<u32>(), any::<u32>(), any::<bool>(), 0u8..4, any::<bool>()), 0..24),
      publishing in any::<bool>(),
    ) {
      let mut specs = Vec::with_capacity(choices.len());
      for (rev, (p1_raw, p2_raw, merges, _, _)) in choices.iter().enumerate() {
        let p1 = (rev > 0 && !p1_raw.is_multiple_of(7)).then(|| usize::try_from(*p1_raw).unwrap_or(0) % rev);
        let p2 = (rev > 1 && *merges)
          .then(|| usize::try_from(*p2_raw).unwrap_or(0) % rev)
          .filter(|p| p1.is_some() && Some(*p) != p1);
        specs.push(([p1, p2], if rev % 2 == 0 { &b"default"[..] } else { &b"stable"[..] }, false));
      }
      let (index, store, nodes) = build_index(&specs);
      let mut roots = Vec::new();
      let mut markers = Vec::new();
      let mut bookmarks = Vec::new();
      for (idx, (_, _, _, tag, pinned)) in choices.iter().enumerate() {
        let node = nodes[idx];
        match tag {
          1 => roots.push(PhaseHead { phase: Phase::Draft, node }),
          2 => {
            roots.push(PhaseHead { phase: Phase::Draft, node });
            markers.push(obs_marker(&node, &[]));
          }
          3 => roots.push(PhaseHead { phase: Phase::Secret, node }),
          _ => {}
        }
        if *pinned {
          bookmarks.push((format!("bm-{idx}").into_bytes(), node));
        }
      }
      let state = State {
        roots: &roots,
        bookmarks: &bookmarks,
        publishing,
        markers: &markers,
      };
      let mut admission = room();
      let view = Indexed::new(
        &index,
        &store,
        state,
        (crate::render::StepCopy::unlearned(1 << 20, 64), &mut admission),
      )
      .expect("indexed view");
      let unfiltered = view.count() == index.len(&store, Log::Changelog);
      let counted = ParentCounted::new(&view);
      let expected_revs = walked_head_revs(&view, &mut room()).expect("walked revs");
      let expected_wire = walked_heads_wire(&view);
      let actual_revs = head_revs(&counted, &mut room()).expect("head revs");
      let mut actual_wire = Vec::new();
      heads(&counted, &mut room(), &mut actual_wire).expect("heads wire");
      prop_assert_eq!(actual_revs, expected_revs);
      prop_assert_eq!(actual_wire, expected_wire);
      if unfiltered {
        prop_assert_eq!(counted.parent_reads.get(), 0);
      }
    }
  }
}
