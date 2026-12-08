//! A directory node-revision's children (A-759): a persistent ordered map, each entry a child's name (held as the
//! number of a path the name ends) and its node-revision, kept in a flat contiguous arena the index owns and named by
//! handle, so a directory's successor shares every node its change does not touch and a copy shares its source's map
//! whole (main's ruling: a listing costs O(live children), not O(history beneath the directory)).
//!
//! **Shape.** A B-tree of at most [`MOST_ENTRIES`] entries a node, leaves holding (path number, node-revision) pairs
//! and inner nodes (first path number, child handle) pairs, both in the byte order of the names their path numbers
//! end with. Committed nodes live in two flat vectors (`Vec<FlatNode>` + `Vec<(u32, u32)>`) with zero per-node heap
//! allocations and zero wasted capacity; staged nodes for the single revision being built edit in place and flatten
//! into the arena on commit. A change copies the nodes from the root down to its entry and splits a node past
//! [`MOST_ENTRIES`]; a removal drops a node left empty and lets a root with one child go to it. [`EMPTY`] is the
//! empty map.
//!
//! **Copied once a revision.** A node the revision being built made itself (a staged node, `MapWrite::staged`) is
//! reachable from that revision's own directory rows alone (a copy's source is always a committed revision), so a
//! later change in the same revision edits it in place: a revision copies each node it touches once, however many of
//! the directory's children it changes. A committed node is never written again.
//!
//! **Why a name by path number.** Every path a row is made at is interned once already (`Index::intern`), so an entry
//! is two 32-bit numbers with no string of its own. A copied directory's map keeps its source's path numbers: their
//! last names are the same, and a change beneath the copy replaces the entry by name with the copy's own path.
//!
//! No I/O, no clock, no randomness, no panic.

use super::NodeRevisionId;

/// The empty map's handle.
pub(super) const EMPTY: u32 = u32::MAX;

/// The most entries a node holds; a node past it splits in two.
/// Derived: 32 entries of 8 bytes are 256 bytes, four cache lines, so a node's search stays within a few lines; a
/// change to a 10,000-entry map (three levels) copies about 768 bytes.
pub(super) const MOST_ENTRIES: usize = 32;

/// The bytes one flat node header costs in the committed arena.
/// Derived: `size_of::<FlatNode>()` (8 bytes: start offset `u32`, length `u16`, inner flag `bool`, 1 byte padding).
pub(super) const NODE_BYTES: usize = core::mem::size_of::<FlatNode>();

/// The bytes one entry costs: two 32-bit numbers.
/// Derived: `size_of::<(u32, u32)>()`.
pub(super) const ENTRY_BYTES: usize = core::mem::size_of::<(u32, u32)>();

/// One committed node descriptor in the flat arena (zero per-node heap allocations).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FlatNode {
  /// First entry index in the arena's flat `(u32, u32)` item buffer.
  pub(super) start: u32,
  /// Entry count (at most [`MOST_ENTRIES`]).
  pub(super) len: u16,
  /// `true` for an inner node, `false` for a leaf node.
  pub(super) inner: bool,
}

impl FlatNode {
  /// The exact bytes this committed node costs in the flat arena: header plus its entries.
  pub(super) fn bytes(self) -> usize {
    NODE_BYTES.saturating_add(usize::from(self.len).saturating_mul(ENTRY_BYTES))
  }

  /// Borrows this node's slice from `items`.
  pub(super) fn as_ref(self, items: &[(u32, u32)]) -> Option<NodeRef<'_>> {
    let start = usize::try_from(self.start).ok()?;
    let end = start.checked_add(usize::from(self.len))?;
    let slice = items.get(start..end)?;
    Some(if self.inner {
      NodeRef::Inner(slice)
    } else {
      NodeRef::Leaf(slice)
    })
  }
}

/// A borrowed view of a committed or staged map node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NodeRef<'a> {
  /// Leaf entries: `(path_number, node_revision_id)` in name order.
  Leaf(&'a [(u32, u32)]),
  /// Inner children: `(first_path_number, child_handle)` in name order.
  Inner(&'a [(u32, u32)]),
}

impl<'a> NodeRef<'a> {
  /// Its entries or children.
  fn items(self) -> &'a [(u32, u32)] {
    match self {
      Self::Leaf(items) | Self::Inner(items) => items,
    }
  }

  /// Clones the borrowed slice into a mutable staged node for in-revision edits.
  fn to_staged(self) -> MapNode {
    match self {
      Self::Leaf(items) => MapNode::Leaf(items.to_vec()),
      Self::Inner(items) => MapNode::Inner(items.to_vec()),
    }
  }
}

/// One mutable staged node held during a single revision build; flattened into [`FlatNode`] on finish.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum MapNode {
  /// Entries: each child's path number and node-revision, in name order.
  Leaf(Vec<(u32, u32)>),
  /// Children: each subtree's first path number and handle, in name order.
  Inner(Vec<(u32, u32)>),
}

impl MapNode {
  /// Borrows this staged node as a [`NodeRef`].
  pub(super) fn as_ref(&self) -> NodeRef<'_> {
    match self {
      Self::Leaf(items) => NodeRef::Leaf(items),
      Self::Inner(items) => NodeRef::Inner(items),
    }
  }

  /// Appends this staged node's exact entries into `items` and returns its compact [`FlatNode`] descriptor.
  pub(super) fn into_flat(self, items: &mut Vec<(u32, u32)>) -> Option<FlatNode> {
    let (inner, entries) = match self {
      Self::Leaf(entries) => (false, entries),
      Self::Inner(entries) => (true, entries),
    };
    let start = u32::try_from(items.len()).ok()?;
    let len = u16::try_from(entries.len()).ok()?;
    items.extend_from_slice(&entries);
    Some(FlatNode { start, len, inner })
  }
}

/// Where maps are read: their nodes by handle and the paths their keys name.
pub(super) trait MapRead {
  /// The node of `handle`.
  fn map_node(&self, handle: u32) -> Option<NodeRef<'_>>;
  /// The path numbered `key`.
  fn key_path(&self, key: usize) -> Option<&str>;

  /// The name `key` ends with: its path's last component.
  fn key_name(&self, key: u32) -> Option<&str> {
    self
      .key_path(usize::try_from(key).ok()?)
      .map(|path| path.rsplit('/').next().unwrap_or(path))
  }
}

/// Where maps are made: [`MapRead`], a node pushed, and the revision's own nodes edited in place.
pub(super) trait MapWrite: MapRead {
  /// Pushes `node` and answers its handle; none past the arena's numbering.
  fn push_map_node(&mut self, node: MapNode) -> Option<u32>;
  /// Whether the node of `handle` is one the revision being built made, and so its own to edit.
  fn staged(&self, handle: u32) -> bool;
  /// The node of `handle`, a staged one, to edit.
  fn map_node_mut(&mut self, handle: u32) -> Option<&mut MapNode>;
}

/// The map of `root` with `key`'s name set to `value`, replacing an entry of that name.
pub(super) fn set(
  store: &mut impl MapWrite,
  root: u32,
  key: usize,
  value: NodeRevisionId,
) -> Option<u32> {
  let entry = (u32::try_from(key).ok()?, value.0);
  if root == EMPTY {
    return store.push_map_node(MapNode::Leaf(vec![entry]));
  }
  let name = store.key_name(entry.0)?.to_owned();
  let (left, right) = insert(store, root, entry, &name)?;
  match right {
    None => Some(left),
    Some(right) => {
      let children = vec![
        (first_of(store, left)?, left),
        (first_of(store, right)?, right),
      ];
      store.push_map_node(MapNode::Inner(children))
    }
  }
}

/// The map of `root` with the entry named `name` removed; the same map when it holds none.
pub(super) fn remove(store: &mut impl MapWrite, root: u32, name: &str) -> Option<u32> {
  if root == EMPTY {
    return Some(EMPTY);
  }
  let mut handle = match removed(store, root, name)? {
    Removed::Unchanged => return Some(root),
    Removed::Empty => return Some(EMPTY),
    Removed::Node(handle) => handle,
  };
  // A root left with one child gives way to it.
  while let Some(NodeRef::Inner(children)) = store.map_node(handle) {
    match children {
      [(_, only)] => handle = *only,
      _ => break,
    }
  }
  Some(handle)
}

/// Every entry of the map of `root` in name order: each child's path number and node-revision (the tests' read).
#[cfg(test)]
pub(super) fn entries(store: &impl MapRead, root: u32) -> Option<Vec<(usize, NodeRevisionId)>> {
  let mut out = Vec::new();
  if root == EMPTY {
    return Some(out);
  }
  let mut stack = vec![root];
  while let Some(handle) = stack.pop() {
    match store.map_node(handle)? {
      NodeRef::Leaf(entries) => {
        for &(key, value) in entries {
          out.push((usize::try_from(key).ok()?, NodeRevisionId(value)));
        }
      }
      NodeRef::Inner(children) => stack.extend(children.iter().rev().map(|(_, child)| *child)),
    }
  }
  Some(out)
}

/// Looks up `name` in the directory map rooted at `root`; returns `Some(Some(id))` if found,
/// `Some(None)` if absent, or `None` on a corrupt map node.
pub(super) fn get(store: &impl MapRead, root: u32, name: &str) -> Option<Option<NodeRevisionId>> {
  if root == EMPTY {
    return Some(None);
  }
  let mut handle = root;
  loop {
    match store.map_node(handle)? {
      NodeRef::Leaf(entries) => {
        let (place, found) = place_of(store, entries, name)?;
        return Some(
          found
            .then(|| entries.get(place).map(|&(_, id)| NodeRevisionId(id)))
            .flatten(),
        );
      }
      NodeRef::Inner(children) => {
        let idx = child_for(store, children, name)?;
        handle = children.get(idx)?.1;
      }
    }
  }
}

/// Up to `most` entries of the map of `root` in name order, those whose names come after `after` (all, without one),
/// and whether more follow: a cursor's read, which descends past the subtrees at or before `after` and reads only the
/// entries it gives, and one more.
pub(super) fn entries_after(
  store: &impl MapRead,
  root: u32,
  after: Option<&str>,
  most: usize,
) -> Option<(Vec<(usize, NodeRevisionId)>, bool)> {
  let mut out = Vec::new();
  if root != EMPTY {
    collect_after(store, root, after, most.saturating_add(1), &mut out)?;
  }
  let more = out.len() > most;
  out.truncate(most);
  Some((out, more))
}

/// One difference between two persistent directory child maps (`source` vs `target`), in name order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RawDiff {
  /// Entry present in `source` and absent in `target`.
  Removed {
    /// Interned path key in `source`.
    key: u32,
    /// Node-revision in `source`.
    source: NodeRevisionId,
  },
  /// Entry absent in `source` and present in `target`.
  Added {
    /// Interned path key in `target`.
    key: u32,
    /// Node-revision in `target`.
    target: NodeRevisionId,
  },
  /// Entry present in both maps with distinct node-revisions.
  Changed {
    /// Interned path key in `target`.
    key: u32,
    /// Node-revision in `source`.
    source: NodeRevisionId,
    /// Node-revision in `target`.
    target: NodeRevisionId,
  },
}

/// Output of one bounded structural diff step over two persistent directory child maps.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DiffStep {
  /// Differences discovered in byte order (at most `most`).
  pub(super) diffs: Vec<RawDiff>,
  /// Path key of the last entry or skipped subtree inspected, used to resume when `more` is true.
  pub(super) resume_key: Option<u32>,
  /// Whether entries remain past `resume_key` in either map.
  pub(super) more: bool,
  /// Non-vacuity count of identical committed subtrees skipped in O(1) by handle equality.
  pub(super) skipped_subtrees: u64,
}

/// One unexpanded or partially scanned node on a [`DiffCursor`] stack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CursorFrame {
  /// Committed map node handle.
  handle: u32,
  /// Next entry or child index within `handle` (`next_idx < len`).
  next_idx: usize,
  /// Subtree height above leaves (`0` for `Leaf`, `1` for `Inner` over leaves, ...).
  height: u8,
}

/// Computes the uniform leaf height of committed node `handle` (`0` for a leaf).
fn height_of(store: &impl MapRead, mut handle: u32) -> Option<u8> {
  let mut height = 0u8;
  loop {
    match store.map_node(handle)? {
      NodeRef::Leaf(_) => return Some(height),
      NodeRef::Inner(children) => {
        handle = children.first()?.1;
        height = height.checked_add(1)?;
      }
    }
  }
}

/// Lazy in-order cursor over a persistent child B-tree positioned strictly after an optional name.
struct DiffCursor {
  /// Remaining node segments in ascending key order; smallest remaining key is at `stack.last()`.
  stack: Vec<CursorFrame>,
}

impl DiffCursor {
  /// Positions a cursor over `root` strictly after `after` (or at the first entry when `None`).
  fn after(store: &impl MapRead, root: u32, after: Option<&str>) -> Option<Self> {
    if root == EMPTY {
      return Some(Self { stack: Vec::new() });
    }
    let mut height = height_of(store, root)?;
    let Some(bound) = after else {
      return Some(Self {
        stack: vec![CursorFrame {
          handle: root,
          next_idx: 0,
          height,
        }],
      });
    };
    let mut stack = Vec::new();
    let mut handle = root;
    loop {
      match store.map_node(handle)? {
        NodeRef::Inner(children) => {
          let child_height = height.checked_sub(1)?;
          let idx = child_for(store, children, bound)?;
          let next = idx.saturating_add(1);
          if next < children.len() {
            stack.push(CursorFrame {
              handle,
              next_idx: next,
              height,
            });
          }
          handle = children.get(idx)?.1;
          height = child_height;
        }
        NodeRef::Leaf(entries) => {
          if height != 0 {
            return None;
          }
          let (place, found) = place_of(store, entries, bound)?;
          let start = if found {
            place.saturating_add(1)
          } else {
            place
          };
          if start < entries.len() {
            stack.push(CursorFrame {
              handle,
              next_idx: start,
              height: 0,
            });
          }
          return Some(Self { stack });
        }
      }
    }
  }

  /// Whether no entries remain in this cursor.
  fn is_empty(&self) -> bool {
    self.stack.is_empty()
  }

  /// Height of the top frame (`0` for a leaf or empty cursor).
  fn top_height(&self) -> u8 {
    self.stack.last().map_or(0, |frame| frame.height)
  }

  /// Advances the top frame past its current entry/child, popping it when exhausted.
  fn advance_top(&mut self, len: usize) {
    if let Some(top) = self.stack.last_mut() {
      top.next_idx = top.next_idx.saturating_add(1);
      if top.next_idx >= len {
        self.stack.pop();
      }
    }
  }

  /// If the top frame is an inner node, replaces its next child slot with that child at index 0.
  fn descend_if_inner(&mut self, store: &impl MapRead) -> Option<bool> {
    let Some(&top) = self.stack.last() else {
      return Some(false);
    };
    let NodeRef::Inner(children) = store.map_node(top.handle)? else {
      return Some(false);
    };
    let child_height = top.height.checked_sub(1)?;
    let child = children.get(top.next_idx)?.1;
    self.advance_top(children.len());
    self.stack.push(CursorFrame {
      handle: child,
      next_idx: 0,
      height: child_height,
    });
    Some(true)
  }

  /// Pops the next `(key, node_revision)` leaf entry from this cursor, descending inner nodes first.
  fn next_leaf_entry(&mut self, store: &impl MapRead) -> Option<Option<(u32, NodeRevisionId)>> {
    while self.descend_if_inner(store)? {}
    let Some(&top) = self.stack.last() else {
      return Some(None);
    };
    let NodeRef::Leaf(entries) = store.map_node(top.handle)? else {
      return None;
    };
    let &(key, value) = entries.get(top.next_idx)?;
    self.advance_top(entries.len());
    Some(Some((key, NodeRevisionId(value))))
  }
}

/// Returns the rightmost path key held anywhere under committed node `handle` at exact subtree
/// `height` (`0` for a leaf), returning `None` if the chain violates `height` (e.g. a corrupt
/// rightmost cycle).
fn last_key_of(store: &impl MapRead, mut handle: u32, mut height: u8) -> Option<u32> {
  loop {
    match store.map_node(handle)? {
      NodeRef::Inner(children) => {
        height = height.checked_sub(1)?;
        handle = children.last()?.1;
      }
      NodeRef::Leaf(entries) => {
        if height != 0 {
          return None;
        }
        return entries.last().map(|&(key, _)| key);
      }
    }
  }
}

/// Skips one shared committed subtree or shared node suffix when both cursors point to the exact
/// same handle at their next position, returning the rightmost skipped key.
fn try_skip_shared(
  store: &impl MapRead,
  source: &mut DiffCursor,
  target: &mut DiffCursor,
) -> Option<Option<u32>> {
  let (Some(&sf), Some(&tf)) = (source.stack.last(), target.stack.last()) else {
    return Some(None);
  };
  if sf == tf {
    let end = last_key_of(store, sf.handle, sf.height)?;
    source.stack.pop();
    target.stack.pop();
    return Some(Some(end));
  }
  try_skip_child_handles(store, (source, sf), (target, tf))
}

/// Returns `(children.len(), next_child_handle)` when `frame` points at an inner node,
/// `Some(None)` for a leaf, or `None` on a corrupt handle/index.
fn next_inner_child(store: &impl MapRead, frame: CursorFrame) -> Option<Option<(usize, u32)>> {
  match store.map_node(frame.handle)? {
    NodeRef::Inner(children) => Some(Some((children.len(), children.get(frame.next_idx)?.1))),
    NodeRef::Leaf(_) => Some(None),
  }
}

/// Checks whether either cursor's next inner-node child handle matches the other cursor's next
/// child or whole top node, popping both sides in O(1) when identical.
fn try_skip_child_handles(
  store: &impl MapRead,
  (source, sf): (&mut DiffCursor, CursorFrame),
  (target, tf): (&mut DiffCursor, CursorFrame),
) -> Option<Option<u32>> {
  let s_child = next_inner_child(store, sf)?;
  let t_child = next_inner_child(store, tf)?;
  if let (Some((slen, sh)), Some((tlen, th))) = (s_child, t_child)
    && sh == th
  {
    let end = last_key_of(store, sh, sf.height.checked_sub(1)?)?;
    source.advance_top(slen);
    target.advance_top(tlen);
    return Some(Some(end));
  }
  if let Some((slen, sh)) = s_child
    && tf.next_idx == 0
    && sh == tf.handle
  {
    let end = last_key_of(store, tf.handle, tf.height)?;
    source.advance_top(slen);
    target.stack.pop();
    return Some(Some(end));
  }
  if let Some((tlen, th)) = t_child
    && sf.next_idx == 0
    && th == sf.handle
  {
    let end = last_key_of(store, sf.handle, sf.height)?;
    target.advance_top(tlen);
    source.stack.pop();
    return Some(Some(end));
  }
  Some(None)
}

/// Compares the next leaf entry at the top of `source` and `target`, emitting any diff and
/// returning the key of the advanced entry.
fn step_leaf_pair(
  store: &impl MapRead,
  source: &mut DiffCursor,
  target: &mut DiffCursor,
  diffs: &mut Vec<RawDiff>,
) -> Option<u32> {
  let (sf, tf) = (*source.stack.last()?, *target.stack.last()?);
  let (NodeRef::Leaf(se), NodeRef::Leaf(te)) =
    (store.map_node(sf.handle)?, store.map_node(tf.handle)?)
  else {
    return None;
  };
  let (sk, sv) = *se.get(sf.next_idx)?;
  let (tk, tv) = *te.get(tf.next_idx)?;
  match store.key_name(sk)?.cmp(store.key_name(tk)?) {
    std::cmp::Ordering::Equal => {
      source.advance_top(se.len());
      target.advance_top(te.len());
      if sv != tv {
        diffs.push(RawDiff::Changed {
          key: tk,
          source: NodeRevisionId(sv),
          target: NodeRevisionId(tv),
        });
      }
      Some(tk)
    }
    std::cmp::Ordering::Less => {
      source.advance_top(se.len());
      diffs.push(RawDiff::Removed {
        key: sk,
        source: NodeRevisionId(sv),
      });
      Some(sk)
    }
    std::cmp::Ordering::Greater => {
      target.advance_top(te.len());
      diffs.push(RawDiff::Added {
        key: tk,
        target: NodeRevisionId(tv),
      });
      Some(tk)
    }
  }
}

/// Descends whichever cursor's top frame has greater subtree height (`Some(true)`), or returns
/// `Some(false)` once both cursors sit at leaf frames (`height == 0`). Keeping heights aligned
/// ensures shared internal subtrees in mismatched-height trees skip in 1 unit instead of 32 leaf
/// skips.
fn descend_higher(
  store: &impl MapRead,
  source: &mut DiffCursor,
  target: &mut DiffCursor,
) -> Option<bool> {
  let s_height = source.top_height();
  let t_height = target.top_height();
  if s_height == 0 && t_height == 0 {
    return Some(false);
  }
  let cursor = if s_height >= t_height { source } else { target };
  cursor.descend_if_inner(store)?.then_some(true)
}

/// Advances a dual-cursor structural diff by one unit (shared subtree skip, single-side drain, or
/// leaf pair comparison), returning the key advanced and whether a shared subtree was skipped.
fn advance_diff_unit(
  store: &impl MapRead,
  source: &mut DiffCursor,
  target: &mut DiffCursor,
  diffs: &mut Vec<RawDiff>,
) -> Option<(u32, bool)> {
  if source.is_empty() {
    let (key, id) = target.next_leaf_entry(store)??;
    diffs.push(RawDiff::Added { key, target: id });
    return Some((key, false));
  }
  if target.is_empty() {
    let (key, id) = source.next_leaf_entry(store)??;
    diffs.push(RawDiff::Removed { key, source: id });
    return Some((key, false));
  }
  loop {
    if let Some(skipped) = try_skip_shared(store, source, target)? {
      return Some((skipped, true));
    }
    if descend_higher(store, source, target)? {
      continue;
    }
    let key = step_leaf_pair(store, source, target, diffs)?;
    return Some((key, false));
  }
}

/// Structurally diffs two persistent child maps `source_root` and `target_root` strictly after
/// `after` in name order, skipping shared committed subtrees in O(1) by handle equality. Stops
/// once `most` differences are collected or `step_budget` units (shared skips or leaf comparisons)
/// are spent, keeping work cooperatively bounded per shard turn.
pub(super) fn diff_after(
  store: &impl MapRead,
  (source_root, target_root): (u32, u32),
  after: Option<&str>,
  (most, step_budget): (usize, usize),
) -> Option<DiffStep> {
  if source_root == target_root {
    return Some(DiffStep {
      diffs: Vec::new(),
      resume_key: None,
      more: false,
      skipped_subtrees: u64::from(source_root != EMPTY),
    });
  }
  let mut source = DiffCursor::after(store, source_root, after)?;
  let mut target = DiffCursor::after(store, target_root, after)?;
  let mut diffs = Vec::new();
  let mut resume_key = None;
  let mut skipped_subtrees = 0u64;
  let mut steps = 0usize;
  let max_diffs = most.max(1);
  let max_steps = step_budget.max(1);
  while (!source.is_empty() || !target.is_empty()) && diffs.len() < max_diffs && steps < max_steps {
    let (key, skipped) = advance_diff_unit(store, &mut source, &mut target, &mut diffs)?;
    resume_key = Some(key);
    skipped_subtrees = skipped_subtrees.saturating_add(u64::from(skipped));
    steps = steps.saturating_add(1);
  }
  let more = !source.is_empty() || !target.is_empty();
  Some(DiffStep {
    diffs,
    resume_key,
    more,
    skipped_subtrees,
  })
}

/// The entries of the node of `handle` after `after` into `out`, until it holds `most`.
fn collect_after(
  store: &impl MapRead,
  handle: u32,
  after: Option<&str>,
  most: usize,
  out: &mut Vec<(usize, NodeRevisionId)>,
) -> Option<()> {
  match store.map_node(handle)? {
    NodeRef::Leaf(entries) => collect_leaf(store, entries, after, most, out)?,
    NodeRef::Inner(children) => {
      let start = match after {
        Some(after) => child_for(store, children, after)?,
        None => 0,
      };
      for &(_, child) in children.get(start..)? {
        if out.len() >= most {
          break;
        }
        collect_after(store, child, after, most, out)?;
      }
    }
  }
  Some(())
}

/// A leaf's entries after `after` into `out`, until it holds `most`.
fn collect_leaf(
  store: &impl MapRead,
  entries: &[(u32, u32)],
  after: Option<&str>,
  most: usize,
  out: &mut Vec<(usize, NodeRevisionId)>,
) -> Option<()> {
  let start = match after {
    Some(after) => {
      let (place, found) = place_of(store, entries, after)?;
      if found {
        place.saturating_add(1)
      } else {
        place
      }
    }
    None => 0,
  };
  for &(key, value) in entries.get(start..)? {
    if out.len() >= most {
      break;
    }
    out.push((usize::try_from(key).ok()?, NodeRevisionId(value)));
  }
  Some(())
}

/// What a removal left of a node.
enum Removed {
  /// The name was not there: the node as it was.
  Unchanged,
  /// The node is left empty.
  Empty,
  /// The node with the name removed.
  Node(u32),
}

/// The first path number of the node of `handle`.
fn first_of(store: &impl MapRead, handle: u32) -> Option<u32> {
  store.map_node(handle)?.items().first().map(|(key, _)| *key)
}

/// Where `name` goes among sorted `items` (by their keys' names): binary search returning `(place, found)`.
fn place_of(store: &impl MapRead, items: &[(u32, u32)], name: &str) -> Option<(usize, bool)> {
  let (mut lo, mut hi) = (0usize, items.len());
  while lo < hi {
    let mid = lo.saturating_add((hi.saturating_sub(lo)) / 2);
    let key = items.get(mid)?.0;
    match store.key_name(key)?.cmp(name) {
      std::cmp::Ordering::Less => lo = mid.saturating_add(1),
      std::cmp::Ordering::Equal => return Some((mid, true)),
      std::cmp::Ordering::Greater => hi = mid,
    }
  }
  Some((lo, false))
}

/// The child of an inner node `name` goes beneath: the last whose first name is at or before it, else the first.
fn child_for(store: &impl MapRead, children: &[(u32, u32)], name: &str) -> Option<usize> {
  let (place, found) = place_of(store, children, name)?;
  Some(if found {
    place
  } else {
    place.saturating_sub(1)
  })
}

/// The node of `handle` to change: taken out of a staged node (to be put back in place), else a copy.
fn taken(store: &mut impl MapWrite, handle: u32) -> Option<MapNode> {
  if store.staged(handle) {
    let node = store.map_node_mut(handle)?;
    return Some(std::mem::replace(node, MapNode::Leaf(Vec::new())));
  }
  store.map_node(handle).map(NodeRef::to_staged)
}

/// `node`, changed from the node of `handle`, put back: in place where that node is staged, else pushed.
fn put(store: &mut impl MapWrite, handle: u32, node: MapNode) -> Option<u32> {
  if store.staged(handle) {
    *store.map_node_mut(handle)? = node;
    return Some(handle);
  }
  store.push_map_node(node)
}

/// The node of `handle` with `entry` (named `name`) set beneath it, and the right half where it split.
fn insert(
  store: &mut impl MapWrite,
  handle: u32,
  entry: (u32, u32),
  name: &str,
) -> Option<(u32, Option<u32>)> {
  match taken(store, handle)? {
    MapNode::Leaf(mut entries) => {
      let (place, found) = place_of(store, &entries, name)?;
      if found {
        *entries.get_mut(place)? = entry;
      } else {
        entries.insert(place, entry);
      }
      split(store, handle, MapNode::Leaf, entries)
    }
    MapNode::Inner(mut children) => {
      let at = child_for(store, &children, name)?;
      let (_, child) = *children.get(at)?;
      let (left, right) = insert(store, child, entry, name)?;
      *children.get_mut(at)? = (first_of(store, left)?, left);
      if let Some(right) = right {
        children.insert(at.saturating_add(1), (first_of(store, right)?, right));
      }
      split(store, handle, MapNode::Inner, children)
    }
  }
}

/// A node of `items` put back for the node of `handle`, split in two halves first when past [`MOST_ENTRIES`].
fn split(
  store: &mut impl MapWrite,
  handle: u32,
  make: fn(Vec<(u32, u32)>) -> MapNode,
  mut items: Vec<(u32, u32)>,
) -> Option<(u32, Option<u32>)> {
  if items.len() <= MOST_ENTRIES {
    return Some((put(store, handle, make(items))?, None));
  }
  let right = items.split_off(items.len() / 2);
  let left = put(store, handle, make(items))?;
  let right = store.push_map_node(make(right))?;
  Some((left, Some(right)))
}

/// The node of `handle` with the entry named `name` removed beneath it; taken to change only once a change is due.
fn removed(store: &mut impl MapWrite, handle: u32, name: &str) -> Option<Removed> {
  let below = match store.map_node(handle)? {
    NodeRef::Leaf(entries) => {
      if !place_of(store, entries, name)?.1 {
        return Some(Removed::Unchanged);
      }
      None
    }
    NodeRef::Inner(children) => {
      let at = child_for(store, children, name)?;
      Some((at, children.get(at)?.1))
    }
  };
  let below = match below {
    None => None,
    Some((at, child)) => match removed(store, child, name)? {
      Removed::Unchanged => return Some(Removed::Unchanged),
      changed => Some((at, changed)),
    },
  };
  removed_here(store, handle, name, below)
}

/// The node of `handle`, taken, with the removal applied: a leaf's entry named `name` removed, or an inner node's child
/// at `below`'s place replaced by what the removal beneath left (dropped when it left nothing).
fn removed_here(
  store: &mut impl MapWrite,
  handle: u32,
  name: &str,
  below: Option<(usize, Removed)>,
) -> Option<Removed> {
  match (taken(store, handle)?, below) {
    (MapNode::Leaf(mut entries), None) => {
      let (place, _) = place_of(store, &entries, name)?;
      entries.remove(place);
      if entries.is_empty() {
        return Some(Removed::Empty);
      }
      Some(Removed::Node(put(store, handle, MapNode::Leaf(entries))?))
    }
    (MapNode::Inner(mut children), Some((at, changed))) => {
      match changed {
        Removed::Empty => {
          children.remove(at);
        }
        Removed::Node(left) => *children.get_mut(at)? = (first_of(store, left)?, left),
        Removed::Unchanged => {}
      }
      if children.is_empty() {
        return Some(Removed::Empty);
      }
      Some(Removed::Node(put(store, handle, MapNode::Inner(children))?))
    }
    _ => None,
  }
}

#[cfg(test)]
mod tests;
