//! A persistent radix tree over keys' bytes, whose nodes live in an arena and are shared by holder counts (§4.17.1
//! shared piece 1; A-534): the structure that lets a green be made at another green's version without copying its
//! state, and a subtree of keys be grafted under another prefix by sharing it (Subversion's copy, §4.17.4).
//!
//! **What it is.** A radix tree (Morrison, "PATRICIA — Practical Algorithm To Retrieve Information Coded in
//! Alphanumeric", JACM 1968, tier A): each edge is labelled with a run of bytes, each node's children start with
//! distinct bytes, and a key's value sits at the node where its bytes end. A walk visits a node before its children
//! and children in the order of their first bytes, so keys come out in byte order: the order of an ordered map of the
//! same strings, which every encoding the merge engine writes relies on. Each node counts its holders: the maps whose
//! root it is, the parents whose child it is and the subtrees held for a graft. Nodes belong to an arena ([`Nodes`])
//! the maps made from one another share; there is no shared-ownership pointer (CLAUDE.md R2).
//!
//! **What it costs.** A fork ([`Ptrie::fork`]) is one count: O(1). A change to a map copies the nodes on the key's
//! path that another holder still names, and changes in place the ones only it names (path copying, Driscoll, Sarnak,
//! Sleator and Tarjan, "Making data structures persistent", JCSS 1989, tier A): a map nobody forked costs what a radix
//! tree does, and a forked one at most one node per edge of the key's path, counted in [`Nodes::copied`]. A subtree is
//! one held node ([`Ptrie::subtree`]); a graft ([`Ptrie::graft`]) copies the path to its destination and the subtree's
//! top node, and shares everything beneath: O(the destination's length + the top node's fan-out), whatever the subtree
//! holds. A cut ([`Ptrie::cut`], A-586) is a graft's inverse: the path to a prefix copied and the subtree beneath it
//! unlinked whole, held for the caller, O(the prefix's length). Each node keeps the number of values beneath it, so a
//! map's length, a graft's and a cut's are known without a walk.
//!
//! **Values with a resource.** A value that names something outside the arena (a sealed block of file bytes) is told
//! when a copy of a node makes one more holder of it and when the last node holding it is freed ([`Holders`]); a value
//! without one ignores both ([`Plain`]). A value a change takes out of a map ([`Ptrie::insert`]'s replaced value,
//! [`Ptrie::remove`]'s) goes back to the caller with the hold it had in that map.
//!
//! **Walks are counted.** Every node a walk visits is counted in [`Nodes::visited`], so a test can prove an operation
//! walked no tree (A-534's non-vacuity counter).
//!
//! **No panics.** Every slot and byte is read with `get`, every count saturates, and a link that names no node (a
//! corruption no operation here makes) is answered as absent and counted in [`Nodes::missing`].

use std::cell::Cell;
use std::marker::PhantomData;

mod label;
mod store;

/// A node's place in its arena.
type Slot = usize;

/// One node: the edge bytes from its parent, the value whose key ends here, and its children. Its label and its child
/// list are runs of its arena's stores ([`Nodes`]), no allocations of their own (A-920 unit 0).
#[derive(Debug)]
struct Node<V> {
  /// The edge's bytes from the parent, a run of the arena's labels: empty only at a map's root.
  label: label::Label,
  /// The value whose key ends here.
  value: Option<V>,
  /// The children, each under the first byte of its label (distinct), ascending: a run of the arena's child lists.
  children: store::Run,
  /// The values in this node's subtree, its own included.
  count: usize,
  /// The maps, parents and held subtrees that name this node.
  holders: u32,
}

/// What a map's values are told as nodes holding them are copied and freed (module docs, "Values with a resource").
pub trait Holders<V> {
  /// A copy of a node made one more holder of `value`.
  fn copied(&mut self, value: &V);
  /// The last node holding `value` was freed.
  fn freed(&mut self, value: V);
}

/// The holders of values that name nothing outside the arena: both events are nothing to them.
pub struct Plain;

impl<V> Holders<V> for Plain {
  fn copied(&mut self, _value: &V) {}
  fn freed(&mut self, _value: V) {}
}

/// The most children a node holds: one a byte value, as each child's label starts with a distinct byte.
///
/// Derived: a child list's first bytes are distinct bytes, so at most 256 (the byte's values).
const MOST_CHILDREN: usize = 256;

/// The child lists' chunk, in children: the widest child list a node can have.
///
/// Derived: [`MOST_CHILDREN`], so every child list's class fits one chunk.
const CHILD_CHUNK: usize = MOST_CHILDREN;

/// The labels' chunk, in bytes: as many as a child chunk holds.
///
/// Derived: [`CHILD_CHUNK`] times a child's bytes (a byte and a slot), so both stores grow by the same bytes a chunk; a
/// label wider than it (a key's tail past it) takes a chunk of its own class.
const LABEL_CHUNK: usize = CHILD_CHUNK * size_of::<(u8, Slot)>();

/// The arena of nodes the maps made from one another share, and the runs their labels and child lists are kept in.
///
/// **Its bound, uncharged and why** (main's ruling of 2026-11-28 00:03). No accounting charges a green's current maps'
/// structure (a green's retention charge is its histories, its change index and its rejected cache, beyond its current
/// files; GAPS records it as a finding), so the arena's bound is stated here. Each live entry costs at most one node, one
/// label run of its key's tail's class and one step up a class of its parent's child list; the stores hold under twice
/// their peak live items plus a part-used chunk a class (`store`, "Its bound"). The live entries are the paths a green
/// holds, and each path is admitted by a bound that refuses typed: a verdict's reservation (`Green::begin_reserving`,
/// `Green::reservation_shares`, secured by the service's `secure_green_retention`, refused `BudgetExceeded`), an import
/// batch's room (the server's `ImportBatch::judge_reserved`, refused `PastRoom`, a landing's `PastRetention`), and the
/// repository's caps (the partition's `green_chain_room`, refused `TableAtCapacity { table: "green_chains" }`). So the
/// arena is bounded by the paths those admit, times an entry's structure, within the stores' waste bound.
#[derive(Debug)]
pub struct Nodes<V> {
  slots: Vec<Option<Node<V>>>,
  /// Freed slots, reused before the arena grows.
  free: Vec<Slot>,
  /// The nodes' labels (A-920 unit 0: a node's label no allocation of its own, so a release frees none to the heap).
  labels: label::Labels,
  /// The nodes' child lists, likewise.
  kids: store::Store<(u8, Slot)>,
  /// Nodes copied because another holder named them (module docs, "What it costs").
  copied: u64,
  /// Nodes a walk visited (module docs, "Walks are counted"); a cell, as walks borrow the arena.
  visited: Cell<u64>,
  /// Links that named no node (module docs, "No panics"): zero in every correct use.
  missing: Cell<u64>,
}

impl<V> Default for Nodes<V> {
  fn default() -> Self {
    Nodes {
      slots: Vec::new(),
      free: Vec::new(),
      labels: label::Labels::new(LABEL_CHUNK),
      kids: store::Store::new(CHILD_CHUNK),
      copied: 0,
      visited: Cell::new(0),
      missing: Cell::new(0),
    }
  }
}

impl<V> Nodes<V> {
  /// Nodes copied because another holder named them.
  pub fn copied(&self) -> u64 {
    self.copied
  }

  /// Nodes a walk visited.
  pub fn visited(&self) -> u64 {
    self.visited.get()
  }

  /// Links that named no node: zero in every correct use.
  pub fn missing(&self) -> u64 {
    self.missing.get()
  }

  /// The nodes alive in the arena.
  pub fn live(&self) -> usize {
    self.slots.len().saturating_sub(self.free.len())
  }

  /// The bytes the arena's label and child-list stores hold, exactly: what the arena's runs take (A-920 unit 0).
  pub fn run_bytes(&self) -> usize {
    self.labels.bytes().saturating_add(self.kids.bytes())
  }

  /// Of both stores, the runs taken from a free list, the runs bumped into a chunk, and the chunks added: the
  /// non-vacuity counts of the runs' reuse (A-920 unit 0).
  pub fn run_counts(&self) -> (u64, u64, u64) {
    let (a, b) = (self.labels.counts(), self.kids.counts());
    (
      a.0.saturating_add(b.0),
      a.1.saturating_add(b.1),
      a.2.saturating_add(b.2),
    )
  }

  /// Takes the node at `slot` out and gives its label's and child list's runs back: a node no map names any more.
  fn discard(&mut self, slot: Slot) {
    if let Some(node) = self.take(slot) {
      self.labels.free(node.label);
      self.kids.free(node.children);
    }
  }

  fn node(&self, slot: Slot) -> Option<&Node<V>> {
    let node = self.slots.get(slot).and_then(Option::as_ref);
    if node.is_none() {
      self.missing.set(self.missing.get().saturating_add(1));
    }
    node
  }

  fn node_mut(&mut self, slot: Slot) -> Option<&mut Node<V>> {
    let node = self.slots.get_mut(slot).and_then(Option::as_mut);
    if node.is_none() {
      self.missing.set(self.missing.get().saturating_add(1));
    }
    node
  }

  /// A new node, in a freed slot when there is one.
  fn alloc(&mut self, node: Node<V>) -> Slot {
    if let Some(slot) = self.free.pop()
      && let Some(place) = self.slots.get_mut(slot)
    {
      *place = Some(node);
      return slot;
    }
    self.slots.push(Some(node));
    self.slots.len().saturating_sub(1)
  }

  /// Takes a node out of its slot, which is freed.
  fn take(&mut self, slot: Slot) -> Option<Node<V>> {
    let node = self.slots.get_mut(slot).and_then(Option::take);
    match node {
      Some(_) => self.free.push(slot),
      None => self.missing.set(self.missing.get().saturating_add(1)),
    }
    node
  }

  /// One more holder of the node at `slot`.
  fn hold(&mut self, slot: Slot) {
    if let Some(node) = self.node_mut(slot) {
      node.holders = node.holders.saturating_add(1);
    }
  }

  /// The values in the subtree at `slot`.
  fn count(&self, slot: Slot) -> usize {
    self.node(slot).map_or(0, |node| node.count)
  }

  /// Gives one hold on the subtree at `slot` back: each node no holder names any more is freed, its value told.
  fn release(&mut self, slot: Slot, holders: &mut impl Holders<V>) {
    let mut releasing = Releasing {
      pending: vec![slot],
    };
    while self.release_step(&mut releasing, holders) {}
  }

  /// One step of a release ([`Releasing`]): one hold given back on the next node, which is freed, its value told and
  /// its children queued, when no other holder names it. False once nothing is left to give back.
  pub fn release_step(&mut self, releasing: &mut Releasing, holders: &mut impl Holders<V>) -> bool {
    let Some(slot) = releasing.pending.pop() else {
      return false;
    };
    let Some(node) = self.node_mut(slot) else {
      return true;
    };
    node.holders = node.holders.saturating_sub(1);
    if node.holders > 0 {
      return true;
    }
    if let Some(node) = self.take(slot) {
      let Node {
        label,
        value,
        children,
        ..
      } = node;
      releasing
        .pending
        .extend(self.kids.get(children).iter().map(|(_, child)| *child));
      // The runs go back to the arena's stores, never to the heap (A-920 unit 0).
      self.kids.free(children);
      self.labels.free(label);
      if let Some(value) = value {
        holders.freed(value);
      }
    }
    true
  }
}

/// A map's hold on its nodes being given back a node a step ([`Ptrie::releasing`], [`Nodes::release_step`]), so a
/// release as large as the map runs in a shard's slices (A-575: a green's retire from its lineage). The nodes still to
/// visit: each a node whose hold is still to give back; bounded by the nodes of the map.
#[derive(Debug, Default)]
pub struct Releasing {
  pending: Vec<Slot>,
}

impl Releasing {
  /// Whether every hold has been given back.
  pub fn is_done(&self) -> bool {
    self.pending.is_empty()
  }
}

/// The child of `node` whose label starts with `byte`: its index in the children and its slot.
/// The child of `node` whose label starts with `byte`: its index in the children and its slot.
fn child_of<V>(nodes: &Nodes<V>, node: &Node<V>, byte: u8) -> Option<(usize, Slot)> {
  let children = nodes.kids.get(node.children);
  children
    .binary_search_by_key(&byte, |(first, _)| *first)
    .ok()
    .and_then(|index| children.get(index).map(|(_, slot)| (index, *slot)))
}

/// Puts `child` among `children`, keeping them ordered by first byte.
/// `children` with `child` put among them, keeping them ordered by first byte.
fn with_child(
  kids: &mut store::Store<(u8, Slot)>,
  children: store::Run,
  first: u8,
  child: Slot,
) -> store::Run {
  let at = kids
    .get(children)
    .partition_point(|(byte, _)| *byte < first);
  kids.inserted(children, at, (first, child))
}

/// Puts `child` among the children of the unique-made node at `slot`, keeping them ordered by first byte.
fn add_child<V>(nodes: &mut Nodes<V>, slot: Slot, first: u8, child: Slot) {
  let Some(children) = nodes.node(slot).map(|node| node.children) else {
    return;
  };
  let children = with_child(&mut nodes.kids, children, first, child);
  if let Some(node) = nodes.node_mut(slot) {
    node.children = children;
  }
}

/// One more hold on each child of the list `children`.
fn hold_children<V>(nodes: &mut Nodes<V>, children: store::Run) {
  for at in 0..children.len() {
    if let Some(&(_, child)) = nodes.kids.get(children).get(at) {
      nodes.hold(child);
    }
  }
}

/// The bytes `a` and `b` begin with alike.
fn common_prefix(a: &[u8], b: &[u8]) -> usize {
  a.iter().zip(b).take_while(|(x, y)| x == y).count()
}

/// The node at `slot` with its referrer as its only holder: itself when it is, otherwise a copy that takes the
/// referrer's hold from it, holding the same children once more and telling its value it has one more holder.
fn unique<V: Clone>(nodes: &mut Nodes<V>, slot: Slot, holders: &mut impl Holders<V>) -> Slot {
  let Some(node) = nodes.node_mut(slot) else {
    return slot;
  };
  if node.holders <= 1 {
    return slot;
  }
  node.holders = node.holders.saturating_sub(1);
  let (label, value, children, count) = (node.label, node.value.clone(), node.children, node.count);
  let copy = Node {
    label: nodes.labels.duplicate(label, 0),
    value,
    children: nodes.kids.duplicate(children, 0),
    count,
    holders: 1,
  };
  if let Some(value) = &copy.value {
    holders.copied(value);
  }
  hold_children(nodes, copy.children);
  nodes.copied = nodes.copied.saturating_add(1);
  nodes.alloc(copy)
}

/// A persistent map from byte strings to values: a root in its arena.
#[derive(Debug)]
pub struct Ptrie<V> {
  root: Option<Slot>,
  marker: PhantomData<V>,
}

impl<V> Default for Ptrie<V> {
  fn default() -> Self {
    Ptrie {
      root: None,
      marker: PhantomData,
    }
  }
}

/// A subtree held for a graft ([`Ptrie::subtree`]): its top node, and how many leading bytes of that node's label lie
/// above the prefix it was taken under, so its keys below that prefix are the rest of the label and what hangs from it.
#[derive(Debug)]
pub struct Shared {
  slot: Slot,
  skip: usize,
}

impl Shared {
  /// The values the held subtree holds: its top node's count, no walk.
  pub fn len<V>(&self, nodes: &Nodes<V>) -> usize {
    nodes.count(self.slot)
  }

  /// Whether the held subtree holds no value (never, for one [`Ptrie::subtree`] or [`Ptrie::cut`] gave).
  pub fn is_empty<V>(&self, nodes: &Nodes<V>) -> bool {
    self.len(nodes) == 0
  }
}

/// Why a graft was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GraftRefused {
  /// A key already starts with the destination prefix: a graft never mixes with what is there.
  Occupied,
}

impl<V: Clone> Ptrie<V> {
  /// An empty map.
  pub fn new() -> Self {
    Ptrie::default()
  }

  /// The values the map holds: its root's count, no walk.
  pub fn len(&self, nodes: &Nodes<V>) -> usize {
    self.root.map_or(0, |root| nodes.count(root))
  }

  /// Whether the map holds none.
  pub fn is_empty(&self, nodes: &Nodes<V>) -> bool {
    self.len(nodes) == 0
  }

  /// The value under `key`.
  pub fn get<'a>(&self, nodes: &'a Nodes<V>, key: &[u8]) -> Option<&'a V> {
    let mut at = self.root?;
    let mut rest = key;
    loop {
      let node = nodes.node(at)?;
      let Some(first) = rest.first() else {
        return node.value.as_ref();
      };
      let (_, child) = child_of(nodes, node, *first)?;
      let label = nodes.labels.get(&nodes.node(child)?.label);
      rest = rest.strip_prefix(label)?;
      at = child;
    }
  }

  /// Whether the map holds `key`.
  pub fn contains_key(&self, nodes: &Nodes<V>, key: &[u8]) -> bool {
    self.get(nodes, key).is_some()
  }

  /// Whether `key` exists in this map and every node from the root down to `key`'s node has `holders == 1`
  /// (so no fork, branch, or grafted subtree can reach `key`'s value through any shared ancestor).
  pub fn is_unique_path(&self, nodes: &Nodes<V>, key: &[u8]) -> bool {
    self.unique_value(nodes, key).is_some()
  }

  /// The value under `key`, only when every node from the root down to `key`'s node has `holders == 1`.
  fn unique_value<'a>(&self, nodes: &'a Nodes<V>, key: &[u8]) -> Option<&'a V> {
    let mut at = self.root?;
    let mut rest = key;
    loop {
      let node = nodes.node(at)?;
      if node.holders != 1 {
        return None;
      }
      let Some(first) = rest.first() else {
        return node.value.as_ref();
      };
      let (_, child) = child_of(nodes, node, *first)?;
      let label = nodes.labels.get(&nodes.node(child)?.label);
      rest = rest.strip_prefix(label)?;
      at = child;
    }
  }

  /// Another map holding exactly these values, sharing every node: O(1).
  pub fn fork(&self, nodes: &mut Nodes<V>) -> Self {
    if let Some(root) = self.root {
      nodes.hold(root);
    }
    Ptrie {
      root: self.root,
      marker: PhantomData,
    }
  }

  /// The root, made if the map has none.
  fn root_slot(&mut self, nodes: &mut Nodes<V>) -> Slot {
    match self.root {
      Some(root) => root,
      None => {
        let root = nodes.alloc(Node {
          label: label::Label::EMPTY,
          value: None,
          children: store::Run::EMPTY,
          count: 0,
          holders: 1,
        });
        self.root = Some(root);
        root
      }
    }
  }

  /// Sets `key` to `value`, the replaced value back to the caller with its hold.
  pub fn insert(
    &mut self,
    nodes: &mut Nodes<V>,
    key: &[u8],
    value: V,
    holders: &mut impl Holders<V>,
  ) -> Option<V> {
    let root = self.root_slot(nodes);
    let (root, replaced) = insert_at(nodes, root, key, value, holders);
    self.root = Some(root);
    replaced
  }

  /// The value under `key`, to change in place: every node on its path made this map's own first, as an insert makes
  /// them ([`unique`]), so the change shows in no other map that shares them. A key the map does not hold copies
  /// nothing.
  pub fn get_mut<'a>(
    &mut self,
    nodes: &'a mut Nodes<V>,
    key: &[u8],
    holders: &mut impl Holders<V>,
  ) -> Option<&'a mut V> {
    let root = self.root?;
    if !self.contains_key(nodes, key) {
      return None;
    }
    let root = unique_path(nodes, root, key, holders);
    self.root = Some(root);
    let mut at = root;
    let mut rest = key;
    while let Some(first) = rest.first() {
      let node = nodes.node(at)?;
      let (_, child) = child_of(nodes, node, *first)?;
      rest = rest.strip_prefix(nodes.labels.get(&nodes.node(child)?.label))?;
      at = child;
    }
    nodes.node_mut(at)?.value.as_mut()
  }

  /// Takes `key` out, its value back to the caller with its hold. A key the map does not hold copies nothing.
  pub fn remove(
    &mut self,
    nodes: &mut Nodes<V>,
    key: &[u8],
    holders: &mut impl Holders<V>,
  ) -> Option<V> {
    let root = self.root?;
    if !self.contains_key(nodes, key) {
      return None;
    }
    let (root, removed) = remove_at(nodes, root, key, true, holders);
    self.root = root;
    removed
  }

  /// Gives this map's hold on its nodes back: every node no other holder names is freed, its value told
  /// ([`Holders::freed`]). The map is empty after.
  pub fn release(&mut self, nodes: &mut Nodes<V>, holders: &mut impl Holders<V>) {
    if let Some(root) = self.root.take() {
      nodes.release(root, holders);
    }
  }

  /// This map's hold on its nodes, to give back a node a step ([`Nodes::release_step`]): the map is empty after, and
  /// no node is touched until the steps run.
  pub fn releasing(&mut self) -> Releasing {
    Releasing {
      pending: self.root.take().into_iter().collect(),
    }
  }

  /// Every key and value, in byte order.
  pub fn iter<'a>(&self, nodes: &'a Nodes<V>) -> Iter<'a, V> {
    Iter::start(nodes, self.root, Vec::new())
  }

  /// The top node of the keys that start with `prefix`, and the key bytes above that node's label: `None` when no key
  /// starts with it. One descent.
  fn under(&self, nodes: &Nodes<V>, prefix: &[u8]) -> Option<(Slot, Vec<u8>, usize)> {
    let found = self.under_any(nodes, prefix)?;
    (nodes.count(found.0) > 0).then_some(found)
  }

  /// [`Ptrie::under`] before the empty check: an empty map's root answers the empty prefix.
  fn under_any(&self, nodes: &Nodes<V>, prefix: &[u8]) -> Option<(Slot, Vec<u8>, usize)> {
    let mut at = self.root?;
    let mut above: Vec<u8> = Vec::new();
    let mut rest = prefix;
    loop {
      let node = nodes.node(at)?;
      let Some(first) = rest.first() else {
        let label = node.label.len();
        let before = above.len().saturating_sub(label);
        above.truncate(before);
        return Some((at, above, label));
      };
      let (_, child) = child_of(nodes, node, *first)?;
      let label = nodes.labels.get(&nodes.node(child)?.label);
      let common = common_prefix(label, rest);
      if common == rest.len() {
        return Some((child, above, common));
      }
      if common < label.len() {
        return None;
      }
      above.extend_from_slice(label);
      rest = rest.get(label.len()..)?;
      at = child;
    }
  }

  /// The keys that start with `prefix` and their values, in byte order: one descent, then the keys it answers.
  pub fn prefix<'a>(&self, nodes: &'a Nodes<V>, prefix: &[u8]) -> Iter<'a, V> {
    Iter {
      nodes,
      cursor: self.prefix_cursor(nodes, prefix),
    }
  }

  /// [`Ptrie::prefix`] as a [`Cursor`], which borrows no arena between its keys: one descent now, then a key a
  /// [`Cursor::next`].
  pub fn prefix_cursor(&self, nodes: &Nodes<V>, prefix: &[u8]) -> Cursor {
    match self.under(nodes, prefix) {
      Some((slot, above, _)) => Cursor::start(Some(slot), above),
      None => Cursor::start(None, Vec::new()),
    }
  }

  /// The keys that start with `prefix`, held as one subtree for a graft: one descent and one count, whatever the
  /// subtree holds. `None` when no key starts with it.
  pub fn subtree(&self, nodes: &mut Nodes<V>, prefix: &[u8]) -> Option<Shared> {
    let (slot, _, skip) = self.under(nodes, prefix)?;
    nodes.hold(slot);
    Some(Shared { slot, skip })
  }

  /// How many keys start with `prefix`: one descent and the count its top node keeps, no walk (A-626).
  pub fn prefix_len(&self, nodes: &Nodes<V>, prefix: &[u8]) -> usize {
    self
      .under(nodes, prefix)
      .map_or(0, |(slot, _, _)| nodes.count(slot))
  }

  /// Whether a key starts with `prefix`: one descent, no walk and no count taken.
  pub fn has_prefix(&self, nodes: &Nodes<V>, prefix: &[u8]) -> bool {
    self.under(nodes, prefix).is_some()
  }

  /// Takes every key that starts with `prefix` out of this map, held as one subtree for a graft or to be given back
  /// ([`Ptrie::drop_subtree`]): one descent, the nodes on the prefix's path copied where another holder names them, and
  /// the subtree's top node unlinked, whatever the subtree holds; the link's hold becomes the subtree's. `None`, and
  /// nothing copied, when no key starts with it. The inverse of a graft: what a green made at a version before a copy
  /// takes away (A-586).
  pub fn cut(
    &mut self,
    nodes: &mut Nodes<V>,
    prefix: &[u8],
    holders: &mut impl Holders<V>,
  ) -> Option<Shared> {
    self.under(nodes, prefix)?;
    let root = self.root?;
    if prefix.is_empty() {
      // Every key starts with the empty prefix: the whole map goes, the map's hold on its root the subtree's.
      self.root = None;
      return Some(Shared {
        slot: root,
        skip: 0,
      });
    }
    let (root, cut) = cut_at(nodes, root, prefix, true, holders);
    self.root = root;
    cut
  }

  /// Gives a held subtree back without grafting it.
  pub fn drop_subtree(nodes: &mut Nodes<V>, shared: Shared, holders: &mut impl Holders<V>) {
    nodes.release(shared.slot, holders);
  }

  /// Makes the subtree's keys reappear under `prefix` in this map, sharing its nodes: the path to `prefix` and the
  /// subtree's top node are copied, everything beneath is shared. Refused, the subtree given back, when a key already
  /// starts with `prefix`.
  pub fn graft(
    &mut self,
    nodes: &mut Nodes<V>,
    prefix: &[u8],
    shared: Shared,
    holders: &mut impl Holders<V>,
  ) -> Result<(), GraftRefused> {
    if self.under(nodes, prefix).is_some() {
      Ptrie::drop_subtree(nodes, shared, holders);
      return Err(GraftRefused::Occupied);
    }
    let top = graft_top(nodes, shared, holders);
    let root = self.root_slot(nodes);
    let root = graft_at(nodes, root, prefix, top, holders);
    self.root = Some(root);
    Ok(())
  }

  /// A copy of this map whose nodes are all `to`'s own: O(values), for a map that will not share `from` (a replica on
  /// another shard). Each value is told it has one more holder.
  pub fn copy_into(
    &self,
    from: &Nodes<V>,
    to: &mut Nodes<V>,
    holders: &mut impl Holders<V>,
  ) -> Self {
    let mut copy = Ptrie::new();
    for (key, value) in self.iter(from) {
      holders.copied(value);
      copy.insert(to, &key, value.clone(), &mut Plain);
    }
    copy
  }
}

/// The node a held subtree grafts as: a copy of its top node, its label's first `skip` bytes dropped, holding the same
/// children once more. The subtree's hold on its top node is given back.
/// The node a held subtree grafts as: a copy of its top node, its label's first `skip` bytes dropped, holding the same
/// children once more. The subtree's hold on its top node is given back.
fn graft_top<V: Clone>(
  nodes: &mut Nodes<V>,
  shared: Shared,
  holders: &mut impl Holders<V>,
) -> Node<V> {
  let top = copy_of(nodes, shared.slot, shared.skip, holders);
  nodes.release(shared.slot, holders);
  // A map's root may be a bare edge (no value, one child); a grafted node may not, so the child takes its place, the
  // edge's bytes before its own.
  let only = (top.value.is_none() && top.children.len() == 1)
    .then(|| nodes.kids.get(top.children).first().map(|(_, only)| *only))
    .flatten();
  let Some(only) = only else {
    return top;
  };
  let below = copy_of(nodes, only, 0, holders);
  nodes.release(only, holders);
  nodes.kids.free(top.children);
  let label = nodes.labels.joined(top.label, below.label);
  Node { label, ..below }
}

/// A new node like the one at `slot`, its label's first `skip` bytes dropped: its value told it has one more holder
/// and each child held once more.
/// A new node like the one at `slot`, its label's first `skip` bytes dropped: its value told it has one more holder
/// and each child held once more.
fn copy_of<V: Clone>(
  nodes: &mut Nodes<V>,
  slot: Slot,
  skip: usize,
  holders: &mut impl Holders<V>,
) -> Node<V> {
  let Some((label, value, children, count)) = nodes
    .node(slot)
    .map(|node| (node.label, node.value.clone(), node.children, node.count))
  else {
    return Node {
      label: label::Label::EMPTY,
      value: None,
      children: store::Run::EMPTY,
      count: 0,
      holders: 1,
    };
  };
  let copy = Node {
    label: nodes.labels.duplicate(label, skip),
    value,
    children: nodes.kids.duplicate(children, 0),
    count,
    holders: 1,
  };
  if let Some(value) = &copy.value {
    holders.copied(value);
  }
  hold_children(nodes, copy.children);
  copy
}

/// The node at `slot` and every node below it on `rest`'s path made the referrer's own ([`unique`]), each made child
/// linked from its made parent: the path a change in place of `rest`'s value writes ([`Ptrie::get_mut`], which checks
/// first that the map holds `rest`).
fn unique_path<V: Clone>(
  nodes: &mut Nodes<V>,
  slot: Slot,
  rest: &[u8],
  holders: &mut impl Holders<V>,
) -> Slot {
  let slot = unique(nodes, slot, holders);
  let Some(first) = rest.first().copied() else {
    return slot;
  };
  let found = nodes
    .node(slot)
    .and_then(|node| child_of(nodes, node, first));
  if let Some((index, child)) = found {
    let skip = nodes.node(child).map_or(0, |node| node.label.len());
    let below = rest.get(skip..).unwrap_or_default();
    let child = unique_path(nodes, child, below, holders);
    set_child(nodes, slot, index, child);
  }
  slot
}

/// Points the child at `index` of the node at `slot` at `child`: the node's slot is unique-made already, so the
/// edit touches no other map's node.
/// Points the child at `index` of the node at `slot` at `child`: the node's slot is unique-made already, so the
/// edit touches no other map's node.
fn set_child<V>(nodes: &mut Nodes<V>, slot: Slot, index: usize, child: Slot) {
  let Some(children) = nodes.node(slot).map(|node| node.children) else {
    return;
  };
  if let Some(entry) = nodes.kids.get_mut(children).get_mut(index) {
    entry.1 = child;
  }
}

/// The label of the node at `slot`: empty for a slot that names no node.
fn label_of<V>(nodes: &Nodes<V>, slot: Slot) -> label::Label {
  nodes
    .node(slot)
    .map_or(label::Label::EMPTY, |node| node.label)
}

/// The unique-made node at `slot`'s label split after its first `common` bytes, for a key that leaves it there: the
/// split's first part (a new run), the node's label made its rest, and the rest's first byte.
fn split_label<V>(nodes: &mut Nodes<V>, slot: Slot, common: usize) -> (label::Label, u8) {
  let label = label_of(nodes, slot);
  let head = nodes.labels.prefix(label, common);
  let tail = nodes.labels.suffix(label, common);
  let tail_first = nodes.labels.get(&tail).first().copied().unwrap_or_default();
  if let Some(node) = nodes.node_mut(slot) {
    node.label = tail;
  }
  (head, tail_first)
}

/// Hangs `top` (a subtree's top node, its label relative to the graft point) under `rest` below the unique-made node
/// at `slot`, where no key starts with `rest`: the node's new slot.
/// Hangs `top` (a subtree's top node, its label relative to the graft point) under `rest` below the unique-made node
/// at `slot`, where no key starts with `rest`: the node's new slot.
fn graft_at<V: Clone>(
  nodes: &mut Nodes<V>,
  slot: Slot,
  rest: &[u8],
  mut top: Node<V>,
  holders: &mut impl Holders<V>,
) -> Slot {
  let slot = unique(nodes, slot, holders);
  let added = top.count;
  if let Some(node) = nodes.node_mut(slot) {
    node.count = node.count.saturating_add(added);
  }
  let Some(first) = rest.first().copied() else {
    // Only an empty map's root stands where `rest` is empty and nothing starts with it: the subtree's top takes the
    // root's place, or hangs from it under its own label's bytes.
    match nodes.labels.get(&top.label).first().copied() {
      None => {
        let replaced = nodes.node_mut(slot).map(|node| {
          node.value = top.value;
          std::mem::replace(&mut node.children, top.children)
        });
        if let Some(replaced) = replaced {
          nodes.kids.free(replaced);
        }
      }
      Some(first) => {
        let child = nodes.alloc(top);
        add_child(nodes, slot, first, child);
      }
    }
    return slot;
  };
  let found = nodes
    .node(slot)
    .and_then(|node| child_of(nodes, node, first));
  match found {
    None => {
      top.label = nodes.labels.prepended(rest, top.label);
      let child = nodes.alloc(top);
      add_child(nodes, slot, first, child);
    }
    Some((index, child)) => {
      let label = label_of(nodes, child);
      let common = common_prefix(nodes.labels.get(&label), rest);
      if common == label.len() {
        let below = rest.get(common..).unwrap_or_default();
        let child = graft_at(nodes, child, below, top, holders);
        set_child(nodes, slot, index, child);
      } else {
        // The destination and the child part within the child's label: split it there.
        let child = unique(nodes, child, holders);
        let (head, tail_first) = split_label(nodes, child, common);
        let child_count = nodes.count(child);
        let grafted_rest = rest.get(common..).unwrap_or_default();
        let grafted_first = grafted_rest.first().copied().unwrap_or_default();
        top.label = nodes.labels.prepended(grafted_rest, top.label);
        let grafted = nodes.alloc(top);
        let children = nodes.kids.alloc(&[(tail_first, child)]);
        let children = with_child(&mut nodes.kids, children, grafted_first, grafted);
        let middle = nodes.alloc(Node {
          label: head,
          value: None,
          children,
          count: child_count.saturating_add(added),
          holders: 1,
        });
        set_child(nodes, slot, index, middle);
      }
    }
  }
  slot
}

/// Inserts `rest` below the node at `slot` (whose own label is matched already): the node's new slot and the value the
/// key held before, if any.
/// Inserts `rest` below the node at `slot` (whose own label is matched already): the node's new slot and the value the
/// key held before, if any.
fn insert_at<V: Clone>(
  nodes: &mut Nodes<V>,
  slot: Slot,
  rest: &[u8],
  value: V,
  holders: &mut impl Holders<V>,
) -> (Slot, Option<V>) {
  let slot = unique(nodes, slot, holders);
  let Some(first) = rest.first().copied() else {
    let replaced = nodes
      .node_mut(slot)
      .and_then(|node| node.value.replace(value));
    if replaced.is_none()
      && let Some(node) = nodes.node_mut(slot)
    {
      node.count = node.count.saturating_add(1);
    }
    return (slot, replaced);
  };
  let found = nodes
    .node(slot)
    .and_then(|node| child_of(nodes, node, first));
  let replaced = match found {
    None => {
      let leaf = leaf_of(nodes, rest, value);
      add_child(nodes, slot, first, leaf);
      None
    }
    Some((index, child)) => {
      let label = label_of(nodes, child);
      let common = common_prefix(nodes.labels.get(&label), rest);
      if common == label.len() {
        let below = rest.get(common..).unwrap_or_default();
        let (child, replaced) = insert_at(nodes, child, below, value, holders);
        set_child(nodes, slot, index, child);
        replaced
      } else {
        // The key leaves the child's label partway: split the label there.
        let child = unique(nodes, child, holders);
        let (head, tail_first) = split_label(nodes, child, common);
        let child_count = nodes.count(child);
        let mut children = nodes.kids.alloc(&[(tail_first, child)]);
        let mut middle_value = None;
        match rest.get(common..) {
          Some(below) if !below.is_empty() => {
            let below_first = below.first().copied().unwrap_or_default();
            let leaf = leaf_of(nodes, below, value);
            children = with_child(&mut nodes.kids, children, below_first, leaf);
          }
          _ => middle_value = Some(value),
        }
        let middle = nodes.alloc(Node {
          label: head,
          value: middle_value,
          children,
          count: child_count.saturating_add(1),
          holders: 1,
        });
        set_child(nodes, slot, index, middle);
        None
      }
    }
  };
  if replaced.is_none()
    && let Some(node) = nodes.node_mut(slot)
  {
    node.count = node.count.saturating_add(1);
  }
  (slot, replaced)
}

/// A new leaf holding `value` under the label `label`: its slot.
fn leaf_of<V>(nodes: &mut Nodes<V>, label: &[u8], value: V) -> Slot {
  let label = nodes.labels.alloc(label);
  nodes.alloc(Node {
    label,
    value: Some(value),
    children: store::Run::EMPTY,
    count: 1,
    holders: 1,
  })
}

/// Removes `rest` below the node at `slot`, which holds it: the node's replacement (none when it is left empty, its
/// only child when it is left a bare edge) and the value. The root is never merged or dropped.
fn remove_at<V: Clone>(
  nodes: &mut Nodes<V>,
  slot: Slot,
  rest: &[u8],
  is_root: bool,
  holders: &mut impl Holders<V>,
) -> (Option<Slot>, Option<V>) {
  let slot = unique(nodes, slot, holders);
  let removed = match rest.first().copied() {
    None => nodes.node_mut(slot).and_then(|node| node.value.take()),
    Some(first) => {
      let found = nodes
        .node(slot)
        .and_then(|node| child_of(nodes, node, first));
      let Some((index, child)) = found else {
        return (Some(slot), None);
      };
      // The key goes on below the child only where it holds the child's whole label, as `get` matches it: a key that
      // leaves the label or ends inside it is not held, and takes nothing (red before: removing "ax" beside "ab" took
      // "ab"'s value; [`Ptrie::remove`] asks `get` first, so no caller met it).
      let label = label_of(nodes, child);
      if !rest.starts_with(nodes.labels.get(&label)) {
        return (Some(slot), None);
      }
      let below = rest.get(label.len()..).unwrap_or_default();
      let (child, removed) = remove_at(nodes, child, below, false, holders);
      match child {
        Some(child) => set_child(nodes, slot, index, child),
        None => remove_child(nodes, slot, index),
      }
      removed
    }
  };
  if removed.is_some()
    && let Some(node) = nodes.node_mut(slot)
  {
    node.count = node.count.saturating_sub(1);
  }
  if is_root {
    return (Some(slot), removed);
  }
  (tidied(nodes, slot, holders), removed)
}

/// Drops the child at `index` of the unique-made node at `slot`.
fn remove_child<V>(nodes: &mut Nodes<V>, slot: Slot, index: usize) {
  let Some(children) = nodes.node(slot).map(|node| node.children) else {
    return;
  };
  let children = nodes.kids.removed(children, index);
  if let Some(node) = nodes.node_mut(slot) {
    node.children = children;
  }
}

/// The node at `slot`, below a map's root, after a change beneath it: freed when it is left with no value and no child,
/// replaced by its only child when it is left a bare edge (the child takes the edge's bytes before its own), else itself.
fn tidied<V: Clone>(
  nodes: &mut Nodes<V>,
  slot: Slot,
  holders: &mut impl Holders<V>,
) -> Option<Slot> {
  let node = nodes.node(slot)?;
  let (bare, children) = (node.value.is_none(), node.children);
  if !bare {
    return Some(slot);
  }
  match children.len() {
    0 => {
      nodes.discard(slot);
      None
    }
    1 => {
      let only = nodes.kids.get(children).first().map(|(_, only)| *only)?;
      let only = unique(nodes, only, holders);
      let label = nodes
        .labels
        .joined(label_of(nodes, slot), label_of(nodes, only));
      if let Some(node) = nodes.node_mut(only) {
        node.label = label;
      }
      // Its label went into the child's; its child list goes back to the store with its slot.
      if let Some(node) = nodes.take(slot) {
        nodes.kids.free(node.children);
      }
      Some(only)
    }
    _ => Some(slot),
  }
}

/// Takes the keys that start with `rest` out from below the node at `slot` (whose own label is matched already), where
/// some key starts with it ([`Ptrie::cut`]): the node's replacement ([`tidied`] below the root; the root stays) and the
/// subtree taken out, its top node's count off every node on the way.
fn cut_at<V: Clone>(
  nodes: &mut Nodes<V>,
  slot: Slot,
  rest: &[u8],
  is_root: bool,
  holders: &mut impl Holders<V>,
) -> (Option<Slot>, Option<Shared>) {
  let slot = unique(nodes, slot, holders);
  let found = rest.first().and_then(|first| {
    nodes
      .node(slot)
      .and_then(|node| child_of(nodes, node, *first))
  });
  let Some((index, child)) = found else {
    return (Some(slot), None);
  };
  let label = label_of(nodes, child).len();
  let common = common_prefix(nodes.labels.get(&label_of(nodes, child)), rest);
  let (replacement, cut) = if common == rest.len() {
    // The prefix ends inside the child's label or at its end: every key below the child starts with it, and the link
    // to the child is the subtree's hold.
    (
      None,
      Some(Shared {
        slot: child,
        skip: common,
      }),
    )
  } else if common == label {
    cut_at(
      nodes,
      child,
      rest.get(label..).unwrap_or_default(),
      false,
      holders,
    )
  } else {
    return (Some(slot), None);
  };
  let taken = cut.as_ref().map_or(0, |shared| shared.len(nodes));
  relink_child(nodes, slot, index, replacement, taken);
  if is_root {
    return (Some(slot), cut);
  }
  (tidied(nodes, slot, holders), cut)
}

/// Points the child at `index` of the node at `slot` to `replacement`, or drops it when there is none, and takes the
/// `taken` values that left with it off the node's count ([`cut_at`]).
fn relink_child<V>(
  nodes: &mut Nodes<V>,
  slot: Slot,
  index: usize,
  replacement: Option<Slot>,
  taken: usize,
) {
  match replacement {
    Some(replacement) => set_child(nodes, slot, index, replacement),
    None => remove_child(nodes, slot, index),
  }
  if let Some(node) = nodes.node_mut(slot) {
    node.count = node.count.saturating_sub(taken);
  }
}

/// A walk of a map in byte order, each node it visits counted.
pub struct Iter<'a, V> {
  nodes: &'a Nodes<V>,
  /// Where the walk is, the arena lent it a key at a time.
  cursor: Cursor,
}

impl<'a, V> Iter<'a, V> {
  /// A walk of the subtree at `top`, whose label starts after the key bytes `above`.
  fn start(nodes: &'a Nodes<V>, top: Option<Slot>, above: Vec<u8>) -> Self {
    Iter {
      nodes,
      cursor: Cursor::start(top, above),
    }
  }
}

impl<'a, V> Iterator for Iter<'a, V> {
  type Item = (Vec<u8>, &'a V);

  fn next(&mut self) -> Option<Self::Item> {
    self.cursor.next(self.nodes)
  }
}

/// A walk of a map's keys in byte order that borrows no arena between its keys ([`Ptrie::prefix_cursor`]): what a walk
/// taken over steps keeps between them, each [`Cursor::next`] lent the arena it walks (A-920: a deleted directory's
/// every node listed in one unit of a build, 2.2 ms for 9,000, debug). [`Iter`] is a cursor and the arena it is lent.
/// The arena must not change between the cursor's keys (a node freed between them is passed over, as a link that names
/// no node is).
#[derive(Debug, Default)]
pub struct Cursor {
  /// The key bytes down to the current node.
  key: Vec<u8>,
  /// Each node being walked: its slot, its next child, the key's length above its label, whether it was visited.
  stack: Vec<(Slot, usize, usize, bool)>,
}

impl Cursor {
  /// A walk of the subtree at `top`, whose label starts after the key bytes `above`.
  fn start(top: Option<Slot>, above: Vec<u8>) -> Self {
    let base = above.len();
    Cursor {
      key: above,
      stack: top.map(|slot| (slot, 0, base, false)).into_iter().collect(),
    }
  }

  /// The walk's next key and its value in `nodes`, the arena the walk began in: none once it has ended.
  pub fn next<'a, V>(&mut self, nodes: &'a Nodes<V>) -> Option<(Vec<u8>, &'a V)> {
    loop {
      let (slot, next, base, visited) = *self.stack.last()?;
      let Some(node) = nodes.node(slot) else {
        self.stack.pop();
        continue;
      };
      if !visited {
        if let Some(top) = self.stack.last_mut() {
          top.3 = true;
        }
        nodes.visited.set(nodes.visited.get().saturating_add(1));
        self.key.truncate(base);
        self.key.extend_from_slice(nodes.labels.get(&node.label));
        if let Some(value) = &node.value {
          return Some((self.key.clone(), value));
        }
        continue;
      }
      match nodes.kids.get(node.children).get(next) {
        Some((_, child)) => {
          if let Some(top) = self.stack.last_mut() {
            top.1 = next.saturating_add(1);
          }
          let below = base.saturating_add(node.label.len());
          self.key.truncate(below);
          self.stack.push((*child, 0, below, false));
        }
        None => {
          self.stack.pop();
        }
      }
    }
  }
}

#[cfg(test)]
// proptest's strategy types carry `Arc` (D-8's harness exception).
#[allow(clippy::disallowed_types)]
mod tests {
  use std::collections::BTreeMap;

  use proptest::prelude::*;

  use super::*;

  /// The holds each value has, as a resource would count them: one per insert, one per copy, less one per free and per
  /// value handed back.
  #[derive(Default)]
  struct Counted {
    holds: BTreeMap<u32, i64>,
  }

  impl Holders<u32> for Counted {
    fn copied(&mut self, value: &u32) {
      *self.holds.entry(*value).or_default() += 1;
    }
    fn freed(&mut self, value: u32) {
      *self.holds.entry(value).or_default() -= 1;
    }
  }

  impl Counted {
    fn put(&mut self, value: u32) {
      *self.holds.entry(value).or_default() += 1;
    }
  }

  #[derive(Clone, Debug)]
  enum Step {
    Insert {
      map: usize,
      key: Vec<u8>,
      value: u32,
    },
    Remove {
      map: usize,
      key: Vec<u8>,
    },
    Change {
      map: usize,
      key: Vec<u8>,
      value: u32,
    },
    Fork {
      map: usize,
    },
    Release {
      map: usize,
    },
    Graft {
      from: usize,
      src: Vec<u8>,
      to: usize,
      dst: Vec<u8>,
    },
    Cut {
      map: usize,
      prefix: Vec<u8>,
    },
  }

  /// Shape: the most maps a history keeps live, so forks of forks happen.
  const MAPS: usize = 6;

  /// Keys over a small alphabet with shared prefixes, so edges split and merge often, the separator among them.
  fn key() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(
      prop_oneof![Just(b'a'), Just(b'b'), Just(b'/'), Just(b'.')],
      0..6,
    )
  }

  fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
      5 => (0..MAPS, key(), 0u32..64).prop_map(|(map, key, value)| Step::Insert { map, key, value }),
      2 => (0..MAPS, key()).prop_map(|(map, key)| Step::Remove { map, key }),
      2 => (0..MAPS, key(), 0u32..64).prop_map(|(map, key, value)| Step::Change { map, key, value }),
      1 => (0..MAPS).prop_map(|map| Step::Fork { map }),
      1 => (0..MAPS).prop_map(|map| Step::Release { map }),
      1 => (0..MAPS, key(), 0..MAPS, key()).prop_map(|(from, src, to, dst)| Step::Graft { from, src, to, dst }),
      1 => (0..MAPS, key()).prop_map(|(map, prefix)| Step::Cut { map, prefix }),
    ]
  }

  /// Every node's count is its subtree's values, and every non-root node has a label and is not a bare single edge.
  fn checked(nodes: &Nodes<u32>, slot: Slot, root: bool) -> usize {
    let node = nodes.node(slot).expect("a live node");
    let children = nodes.kids.get(node.children);
    let below: usize = children
      .iter()
      .map(|(_, child)| checked(nodes, *child, false))
      .sum();
    let count = below + usize::from(node.value.is_some());
    assert_eq!(node.count, count, "a stale count");
    if !root {
      assert!(!node.label.is_empty(), "an empty label below the root");
      assert!(
        node.value.is_some() || children.len() > 1,
        "a bare edge left in place"
      );
    }
    for pair in children.windows(2) {
      assert!(pair[0].0 < pair[1].0, "children out of order");
    }
    for (first, child) in children {
      let label = nodes.node(*child).expect("a child").label;
      assert_eq!(nodes.labels.get(&label).first(), Some(first));
    }
    count
  }

  /// The sibling of the git-2000 r593 fix (main's order of 2026-11-27 19:34): a removal's descent found its child by the
  /// key's first byte and went on past the child's label without checking the key holds it. Do: hold "ab" alone, then
  /// remove, below the root, the absent keys "ax" (the first byte shared), "a" (shorter than the label) and "abc" (longer
  /// than it); and the same keys through the map's own `remove`. Expect each answered none and "ab" still held. Red
  /// before, below the root: "ax" and "a" took "ab"'s value. The map's own `remove` was never reached so, as it asks
  /// whether it holds the key first (by `get`, which matches each label whole), so this was latent.
  #[test]
  fn a_removal_of_an_absent_key_beside_a_held_one_takes_nothing() {
    for absent in [&b"ax"[..], b"a", b"abc"] {
      let mut nodes: Nodes<u32> = Nodes::default();
      let mut counted = Counted::default();
      let mut trie = Ptrie::new();
      counted.put(7);
      trie.insert(&mut nodes, b"ab", 7, &mut counted);
      let root = trie.root.expect("a root");
      let (root, removed) = remove_at(&mut nodes, root, absent, true, &mut counted);
      trie.root = root;
      assert_eq!(removed, None, "below the root, {absent:?} took a value");
      assert_eq!(
        trie.get(&nodes, b"ab"),
        Some(&7),
        "below the root, {absent:?} took \"ab\""
      );
      assert_eq!(trie.remove(&mut nodes, absent, &mut counted), None);
      assert_eq!(trie.get(&nodes, b"ab"), Some(&7), "{absent:?} took \"ab\"");
      assert_eq!(trie.len(&nodes), 1);
      trie.release(&mut nodes, &mut counted);
    }
  }

  /// Shape: the paths of A-920's wide revision, whose retired member's release this test stands for.
  const WIDE_PATHS: usize = 9000;

  /// The `n` keys of a source tree's paths, 30 files a directory.
  fn tree_paths(n: usize) -> Vec<Vec<u8>> {
    (0..n)
      .map(|at| format!("trunk/src/dir{:04}/file{:03}.c", at / 30, at % 30).into_bytes())
      .collect()
  }

  /// A-920 unit 0 (main's ruling of 2026-11-27 23:08). Do: make a map of [`WIDE_PATHS`] source-tree paths, then
  /// release it a node a step ([`Ptrie::releasing`], [`Nodes::release_step`]), counting the heap frees the release
  /// makes on this thread. Expect every node freed, and at most one heap free a doubling of the release's own walk
  /// stack (64, a `usize`'s bits): the nodes' labels and child lists go back to the arena's runs, never to the heap.
  /// Red before: every node's label and child list was a heap block of its own (9,905 at a wide import's release).
  #[test]
  fn a_released_map_of_a_wide_revisions_paths_frees_no_label_or_child_list_to_the_heap() {
    let mut nodes: Nodes<u32> = Nodes::default();
    let mut map = Ptrie::new();
    for (at, key) in (0u32..).zip(&tree_paths(WIDE_PATHS)) {
      map.insert(&mut nodes, key, at, &mut Plain);
    }
    let live = nodes.live();
    let mut releasing = map.releasing();
    let before = crate::counting::frees();
    while nodes.release_step(&mut releasing, &mut Plain) {}
    let freed = crate::counting::frees() - before;
    assert_eq!(nodes.live(), 0, "every node freed");
    assert!(
      freed <= u64::from(usize::BITS),
      "the release of {live} nodes freed {freed} heap blocks"
    );
  }

  /// A-920 unit 0's reuse, non-vacuous. Do: make a map of [`WIDE_PATHS`] paths, release it, and make it again in the
  /// same arena. Expect the second making to take every run it needs from the freed ones (as many reused as the first
  /// bumped, none bumped anew), and the arena's run bytes no more after it than after the first.
  #[test]
  fn a_map_made_again_in_its_arena_takes_the_runs_its_release_gave_back() {
    let mut nodes: Nodes<u32> = Nodes::default();
    let keys = tree_paths(WIDE_PATHS);
    let mut first = Ptrie::new();
    for (at, key) in (0u32..).zip(&keys) {
      first.insert(&mut nodes, key, at, &mut Plain);
    }
    let bytes = nodes.run_bytes();
    let (reused_before, bumped, _) = nodes.run_counts();
    first.release(&mut nodes, &mut Plain);
    let mut again = Ptrie::new();
    for (at, key) in (0u32..).zip(&keys) {
      again.insert(&mut nodes, key, at, &mut Plain);
    }
    let (reused, bumped_after, _) = nodes.run_counts();
    assert!(bumped > 0, "the first making took runs");
    assert!(
      reused - reused_before >= bumped,
      "{} runs reused for the {bumped} the first making bumped",
      reused - reused_before
    );
    assert_eq!(bumped_after, bumped, "the second making bumped new runs");
    assert_eq!(
      nodes.run_bytes(),
      bytes,
      "the arena grew making the map again"
    );
  }

  /// Shape: the most bytes a label keeps in its node, and one past it: the boundary of a label's two forms.
  const BOUNDARY: [usize; 2] = [label::INLINE, label::INLINE + 1];

  /// A-920 unit 0's inline labels (main's ruling of 2026-11-28 00:38). Do: for keys whose labels sit at the boundary of
  /// the two forms (15 bytes in the node, 16 a run), insert keys sharing a prefix so their labels split, fork the map
  /// and change every key in the fork, then remove every key from the fork. Expect each map to read as its ordered model
  /// after every step, the original untouched by the fork's changes, and the fork empty at the end.
  #[test]
  fn labels_at_the_inline_boundary_round_trip_through_insert_fork_and_remove() {
    for len in BOUNDARY {
      let mut nodes: Nodes<u32> = Nodes::default();
      let (mut map, model) = boundary_map(&mut nodes, len);
      let listed: Vec<(Vec<u8>, u32)> =
        map.iter(&nodes).map(|(key, value)| (key, *value)).collect();
      assert_eq!(
        listed,
        model
          .iter()
          .map(|(k, v)| (k.clone(), *v))
          .collect::<Vec<_>>(),
        "len {len}"
      );
      let mut fork = forked_changed_and_emptied(&mut nodes, &map, &model, len);
      assert_eq!(map.len(&nodes), model.len());
      if let Some(root) = map.root {
        checked(&nodes, root, true);
      }
      fork.release(&mut nodes, &mut Plain);
      map.release(&mut nodes, &mut Plain);
      assert_eq!(nodes.live(), 0);
    }
  }

  /// The map the inline-boundary test starts from, with its ordered model: for each of eight tails, a key of `len`
  /// bytes and the tail, taken from three split points and followed by the `len` bytes again, so the keys share
  /// prefixes and their labels split at and around the boundary of a label's two forms.
  fn boundary_map(nodes: &mut Nodes<u32>, len: usize) -> Modeled {
    let mut map = Ptrie::new();
    let mut model = BTreeMap::new();
    let base = vec![b'a'; len];
    for tail in 0u8..8 {
      let mut key = base.clone();
      key.push(b'0' + tail);
      for split in [0, len / 2, len] {
        let key: Vec<u8> = key[split.min(key.len())..]
          .iter()
          .chain(&base)
          .copied()
          .collect();
        map.insert(nodes, &key, u32::from(tail), &mut Plain);
        model.insert(key, u32::from(tail));
      }
    }
    (map, model)
  }

  /// The inline-boundary test's fork: every key of `model` changed in a fork of `map`, the original read as `model`
  /// and the fork as the change after it, then every key removed from the fork. Returns the fork, empty, for the test
  /// to release after it checks the original.
  fn forked_changed_and_emptied(
    nodes: &mut Nodes<u32>,
    map: &Ptrie<u32>,
    model: &BTreeMap<Vec<u8>, u32>,
    len: usize,
  ) -> Ptrie<u32> {
    let mut fork = map.fork(nodes);
    for key in model.keys() {
      fork.insert(nodes, key, u32::MAX, &mut Plain);
    }
    for (key, value) in model {
      assert_eq!(
        map.get(nodes, key),
        Some(value),
        "the original at len {len}"
      );
      assert_eq!(
        fork.get(nodes, key),
        Some(&u32::MAX),
        "the fork at len {len}"
      );
    }
    for key in model.keys() {
      assert_eq!(fork.remove(nodes, key, &mut Plain), Some(u32::MAX));
    }
    assert!(fork.is_empty(nodes), "the fork emptied at len {len}");
    fork
  }

  /// A-920 unit 0's node growth, stated (main's ruling of 2026-11-28 00:38). Do: measure a node's bytes and count a
  /// 9,000-path and a 100,000-path map's nodes. Expect a node's label to take no more room than a run, and print the
  /// node's bytes and what the nodes take at each size.
  #[test]
  fn a_nodes_bytes_and_what_they_take_at_a_wide_and_a_large_map() {
    assert!(
      size_of::<label::Label>() <= size_of::<store::Run>() + 4,
      "an inline label past a run's room"
    );
    for n in [WIDE_PATHS, 100_000] {
      let mut nodes: Nodes<u32> = Nodes::default();
      let mut map = Ptrie::new();
      for (at, key) in (0u32..).zip(&tree_paths(n)) {
        map.insert(&mut nodes, key, at, &mut Plain);
      }
      eprintln!(
        "NODE n={n}: {} nodes of {} bytes ({} bytes a label, {} a run), {} bytes of nodes, {} bytes of runs",
        nodes.live(),
        size_of::<Option<Node<u32>>>(),
        size_of::<label::Label>(),
        size_of::<store::Run>(),
        nodes.live() * size_of::<Option<Node<u32>>>(),
        nodes.run_bytes()
      );
      map.release(&mut nodes, &mut Plain);
    }
  }

  /// A map of the oracle's and the ordered map it is held to.
  type Modeled = (Ptrie<u32>, BTreeMap<Vec<u8>, u32>);

  proptest! {
    #![proptest_config(slates_test_seeds::unseeded(ProptestConfig { cases: slates_test_seeds::cases(400), ..ProptestConfig::default() }))]

    /// A-534, A-586, A-920 unit 1 (a value changed in place). Do: run generated histories of inserts, removes, changes in
    /// place, forks, releases, grafts and cuts over several maps sharing one arena. Expect: every map reads as its own copied ordered map would after every step (each key, the byte
    /// order, every prefix, the length), the tree's shape holds, a change to one map never shows in another, a graft into
    /// an occupied prefix is refused and changes nothing, a cut takes exactly the keys that start with its prefix (held as
    /// a subtree of that many values, nothing when none does), and once every map is released the arena holds no node and
    /// every value has been freed as many times as it was held.
    #[test]
    fn every_fork_and_graft_reads_as_its_own_copy_over_every_history(
      steps in proptest::collection::vec(step(), 0..200),
    ) {
      let mut nodes: Nodes<u32> = Nodes::default();
      let mut counted = Counted::default();
      let mut maps: Vec<Option<Modeled>> = (0..MAPS).map(|_| None).collect();
      maps[0] = Some((Ptrie::new(), BTreeMap::new()));
      for step in &steps {
        match step.clone() {
          Step::Insert { map, key, value } => {
            if let Some((trie, model)) = maps[map].as_mut() {
              counted.put(value);
              let replaced = trie.insert(&mut nodes, &key, value, &mut counted);
              prop_assert_eq!(replaced, model.insert(key, value));
              if let Some(replaced) = replaced {
                counted.freed(replaced);
              }
            }
          }
          Step::Remove { map, key } => {
            if let Some((trie, model)) = maps[map].as_mut() {
              let copied = nodes.copied();
              let removed = trie.remove(&mut nodes, &key, &mut counted);
              let held = model.remove(&key);
              // A key the map does not hold, however near one it holds (a first byte shared, a prefix, an extension),
              // copies nothing and takes nothing.
              if held.is_none() {
                prop_assert_eq!(nodes.copied(), copied, "removing absent {:?} copied a node", key);
              }
              prop_assert_eq!(removed, held);
              if let Some(removed) = removed {
                counted.freed(removed);
              }
            }
          }
          Step::Change { map, key, value } => {
            if let Some((trie, model)) = maps[map].as_mut() {
              let copied = nodes.copied();
              let held = model.get_mut(&key);
              // A key the map does not hold copies nothing; a held one is changed in this map alone.
              match (trie.get_mut(&mut nodes, &key, &mut counted), held) {
                (Some(slot), Some(modeled)) => {
                  counted.freed(*slot);
                  counted.put(value);
                  *slot = value;
                  *modeled = value;
                }
                (None, None) => prop_assert_eq!(nodes.copied(), copied, "changing absent {:?} copied a node", key),
                (found, modeled) => prop_assert!(false, "{:?} found {:?}, the model {:?}", key, found, modeled),
              }
            }
          }
          Step::Fork { map } => {
            let forked = maps[map].as_ref().map(|(trie, model)| (trie.fork(&mut nodes), model.clone()));
            if let Some(forked) = forked {
              match maps.iter().position(Option::is_none) {
                Some(slot) => maps[slot] = Some(forked),
                None => {
                  let (mut forked, _) = forked;
                  forked.release(&mut nodes, &mut counted);
                }
              }
            }
          }
          Step::Release { map } => {
            if let Some((mut trie, _)) = maps[map].take() {
              trie.release(&mut nodes, &mut counted);
            }
          }
          Step::Graft { from, src, to, dst } => {
            let shared = maps[from].as_ref().and_then(|(trie, _)| trie.subtree(&mut nodes, &src));
            let moved: Vec<(Vec<u8>, u32)> = maps[from].as_ref().map(|(_, model)| {
              model.iter().filter(|(key, _)| key.starts_with(&src))
                .map(|(key, value)| ([dst.as_slice(), &key[src.len()..]].concat(), *value)).collect()
            }).unwrap_or_default();
            if let Some(shared) = shared {
              match maps[to].as_mut() {
                Some((trie, model)) => {
                  let occupied = model.keys().any(|key| key.starts_with(&dst));
                  let result = trie.graft(&mut nodes, &dst, shared, &mut counted);
                  prop_assert_eq!(result.is_err(), occupied);
                  if !occupied {
                    for (key, value) in moved {
                      model.insert(key, value);
                    }
                  }
                }
                None => Ptrie::drop_subtree(&mut nodes, shared, &mut counted),
              }
            }
          }
          Step::Cut { map, prefix } => {
            if let Some((trie, model)) = maps[map].as_mut() {
              let taken: Vec<Vec<u8>> = model.keys().filter(|key| key.starts_with(&prefix)).cloned().collect();
              let cut = trie.cut(&mut nodes, &prefix, &mut counted);
              prop_assert_eq!(cut.is_some(), !taken.is_empty());
              if let Some(cut) = cut {
                prop_assert_eq!(cut.len(&nodes), taken.len());
                Ptrie::drop_subtree(&mut nodes, cut, &mut counted);
              }
              for key in taken {
                model.remove(&key);
              }
            }
          }
        }
        for (trie, model) in maps.iter().flatten() {
          prop_assert_eq!(trie.len(&nodes), model.len());
          let listed: Vec<(Vec<u8>, u32)> = trie.iter(&nodes).map(|(key, value)| (key, *value)).collect();
          let expected: Vec<(Vec<u8>, u32)> = model.iter().map(|(key, value)| (key.clone(), *value)).collect();
          prop_assert_eq!(listed, expected);
          for probe in [&b""[..], b"a", b"a/", b"ab", b"b.", b"a/b"] {
            prop_assert_eq!(trie.get(&nodes, probe), model.get(probe));
            let prefixed: Vec<Vec<u8>> = trie.prefix(&nodes, probe).map(|(key, _)| key).collect();
            let expected: Vec<Vec<u8>> = model.keys().filter(|key| key.starts_with(probe)).cloned().collect();
            prop_assert_eq!(prefixed, expected);
          }
          if let Some(root) = trie.root {
            checked(&nodes, root, true);
          }
        }
        prop_assert_eq!(nodes.missing(), 0);
      }
      for (mut trie, _) in maps.into_iter().flatten() {
        trie.release(&mut nodes, &mut counted);
      }
      prop_assert_eq!(nodes.live(), 0);
      for (value, held) in &counted.holds {
        prop_assert_eq!(*held, 0, "value {} was freed {} times fewer than it was held", value, held);
      }
    }
  }

  /// A-575. Do: fill a map, fork it, change a tenth of the fork's keys, then give the fork's hold back a step at a time
  /// and the original's after it. Expect: no step frees more than one node; the original reads the same after the
  /// fork's release; and once both are released the arena holds no node and every value was freed as often as it was
  /// held.
  #[test]
  fn a_release_a_node_a_step_frees_what_its_map_alone_held() {
    let mut nodes: Nodes<u32> = Nodes::default();
    let mut counted = Counted::default();
    let mut map = filled_counted(&mut nodes, &mut counted);
    let alone = nodes.live();
    let mut fork = map.fork(&mut nodes);
    change_a_tenth(&mut fork, &mut nodes, &mut counted);
    release_a_step_at_a_time(&mut fork, &mut nodes, &mut counted);
    assert_eq!(
      nodes.live(),
      alone,
      "the fork's release freed other than what it alone held"
    );
    for n in 0..500u32 {
      assert_eq!(map.get(&nodes, release_key(n).as_bytes()), Some(&n));
    }
    release_a_step_at_a_time(&mut map, &mut nodes, &mut counted);
    assert_eq!(nodes.live(), 0);
    assert_eq!(nodes.missing(), 0);
    every_hold_freed(&counted);
  }

  /// The release test's key for `n`.
  fn release_key(n: u32) -> String {
    format!("d{}/f{n}", n % 7)
  }

  /// The release test's map: five hundred keys, each holding its own number, every hold counted.
  fn filled_counted(nodes: &mut Nodes<u32>, counted: &mut Counted) -> Ptrie<u32> {
    let mut map: Ptrie<u32> = Ptrie::new();
    for n in 0..500u32 {
      counted.put(n);
      map.insert(nodes, release_key(n).as_bytes(), n, counted);
    }
    map
  }

  /// Change every tenth key of `fork` to a value of its own.
  fn change_a_tenth(fork: &mut Ptrie<u32>, nodes: &mut Nodes<u32>, counted: &mut Counted) {
    for n in (0..500u32).step_by(10) {
      let value = n + 1_000;
      counted.put(value);
      if let Some(replaced) = fork.insert(nodes, release_key(n).as_bytes(), value, counted) {
        counted.freed(replaced);
      }
    }
  }

  /// Give `map`'s hold back a step at a time, each step freeing at most one node.
  fn release_a_step_at_a_time(map: &mut Ptrie<u32>, nodes: &mut Nodes<u32>, counted: &mut Counted) {
    let mut releasing = map.releasing();
    loop {
      let before = nodes.live();
      let more = nodes.release_step(&mut releasing, counted);
      assert!(
        before - nodes.live() <= 1,
        "a step freed more than one node"
      );
      if !more {
        break;
      }
    }
  }

  /// Every value counted was freed as often as it was held.
  fn every_hold_freed(counted: &Counted) {
    for (value, held) in &counted.holds {
      assert_eq!(
        *held, 0,
        "value {value} was freed {held} times fewer than it was held"
      );
    }
  }

  /// A-534. Do: fill a map with ten thousand path-like keys, fork it, and change one key of the fork. Expect: the fork
  /// makes no node, the change copies no more nodes than the key has edges, no node is visited by a walk, and the
  /// original reads unchanged.
  #[test]
  fn a_fork_costs_nothing_and_a_change_copies_one_path() {
    let mut nodes: Nodes<u32> = Nodes::default();
    let mut map: Ptrie<u32> = Ptrie::new();
    for n in 0..10_000u32 {
      let key = format!("src/dir{}/file{}.rs", n % 97, n);
      map.insert(&mut nodes, key.as_bytes(), n, &mut Plain);
    }
    let live = nodes.live();
    let visited = nodes.visited();
    let mut fork = map.fork(&mut nodes);
    assert_eq!(nodes.live(), live, "a fork made a node");
    let key = b"src/dir5/file5.rs";
    fork.insert(&mut nodes, key, 0, &mut Plain);
    let copied = nodes.copied();
    assert!(
      copied > 0 && copied <= key.len() as u64,
      "{copied} nodes copied for one change"
    );
    assert_eq!(
      nodes.visited(),
      visited,
      "a fork or a change walked the tree"
    );
    assert_eq!(map.get(&nodes, key), Some(&5));
    assert_eq!(fork.get(&nodes, key), Some(&0));
    assert_eq!(fork.len(&nodes), map.len(&nodes));
  }

  /// A-534 (for Subversion's copy, §4.17.4). Do: hold the subtree under `trunk/` of a map of ten thousand keys and
  /// graft it under `branches/x/` of the same map. Expect: every key under `trunk/` also reads under `branches/x/`, the
  /// graft made at most a handful of nodes (the destination's path and the subtree's top), and no node was walked.
  #[test]
  fn a_graft_shares_its_subtree_and_walks_nothing() {
    let mut nodes: Nodes<u32> = Nodes::default();
    let mut map: Ptrie<u32> = Ptrie::new();
    for n in 0..10_000u32 {
      let key = format!("trunk/dir{}/file{}", n % 31, n);
      map.insert(&mut nodes, key.as_bytes(), n, &mut Plain);
    }
    let live = nodes.live();
    let visited = nodes.visited();
    let shared = map.subtree(&mut nodes, b"trunk/").expect("a subtree");
    map
      .graft(&mut nodes, b"branches/x/", shared, &mut Plain)
      .unwrap();
    assert_eq!(nodes.visited(), visited, "the graft walked the subtree");
    assert!(
      nodes.live() - live <= 4,
      "the graft made {} nodes",
      nodes.live() - live
    );
    assert_eq!(map.len(&nodes), 20_000);
    assert_eq!(map.get(&nodes, b"branches/x/dir3/file3"), Some(&3));
    assert_eq!(map.get(&nodes, b"trunk/dir3/file3"), Some(&3));
    map.insert(&mut nodes, b"branches/x/dir3/file3", 7, &mut Plain);
    assert_eq!(
      map.get(&nodes, b"trunk/dir3/file3"),
      Some(&3),
      "a change under the graft showed in its source"
    );
  }

  /// A-586 (a green made at a version before a copy takes the copy away). Do: fork a map of ten thousand keys under
  /// `trunk/` and two under `tags/`, then cut `trunk/` from the fork. Expect: the cut holds the ten thousand values,
  /// visits no node, copies no more nodes than the prefix has bytes, and leaves the fork with the two keys under `tags/`;
  /// the original still reads every key; and once the cut is given back and both maps released, no node is left.
  /// What the cut test expects once `fork`'s `trunk/` was cut: the fork holds the two keys under `tags/` and cuts
  /// nothing more there, and `map` still reads every key.
  fn after_the_cut(nodes: &mut Nodes<u32>, fork: &mut Ptrie<u32>, map: &Ptrie<u32>) {
    assert_eq!(fork.len(nodes), 2);
    assert_eq!(fork.get(nodes, b"trunk/dir3/file3"), None);
    assert_eq!(fork.get(nodes, b"tags/b"), Some(&2));
    assert_eq!(map.len(nodes), 10_002);
    assert_eq!(map.get(nodes, b"trunk/dir3/file3"), Some(&3));
    assert!(fork.cut(nodes, b"trunk/", &mut Plain).is_none());
  }

  #[test]
  fn a_cut_takes_a_prefix_away_and_walks_nothing() {
    let mut nodes: Nodes<u32> = Nodes::default();
    let mut map: Ptrie<u32> = Ptrie::new();
    for n in 0..10_000u32 {
      let key = format!("trunk/dir{}/file{}", n % 31, n);
      map.insert(&mut nodes, key.as_bytes(), n, &mut Plain);
    }
    map.insert(&mut nodes, b"tags/a", 1, &mut Plain);
    map.insert(&mut nodes, b"tags/b", 2, &mut Plain);
    let mut fork = map.fork(&mut nodes);
    let (visited, copied) = (nodes.visited(), nodes.copied());
    let cut = fork
      .cut(&mut nodes, b"trunk/", &mut Plain)
      .expect("keys under trunk/");
    assert_eq!(cut.len(&nodes), 10_000);
    assert_eq!(nodes.visited(), visited, "the cut walked the subtree");
    assert!(
      nodes.copied() - copied <= b"trunk/".len() as u64,
      "the cut copied {} nodes",
      nodes.copied() - copied
    );
    after_the_cut(&mut nodes, &mut fork, &map);
    Ptrie::drop_subtree(&mut nodes, cut, &mut Plain);
    fork.release(&mut nodes, &mut Plain);
    map.release(&mut nodes, &mut Plain);
    assert_eq!(nodes.live(), 0);
    assert_eq!(nodes.missing(), 0);
  }
}
