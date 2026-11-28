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

/// A node's place in its arena: 32-bit index halves child-slot and free-list footprint while
/// addressing up to `u32::MAX` live trie nodes.
type Slot = u32;

/// Converts a 32-bit arena slot to a slice index.
#[inline]
fn slot_index(slot: Slot) -> usize {
  usize::try_from(slot).unwrap_or(usize::MAX)
}

/// Format: inline edge-label bytes fitting inside `size_of::<Vec<u8>>()` (24B on 64-bit:
/// 1B enum tag + 1B length + 22B inline payload = 24B; eliminates heap allocations for ~95% of path edges).
const INLINE_LABEL_BYTES: usize = size_of::<Vec<u8>>().saturating_sub(2);

/// Compact edge label stored inline up to [`INLINE_LABEL_BYTES`] bytes and boxed on the heap beyond.
#[derive(Clone, Debug)]
enum CompactLabel {
  Inline {
    len: u8,
    bytes: [u8; INLINE_LABEL_BYTES],
  },
  Heap(Box<[u8]>),
}

impl Default for CompactLabel {
  fn default() -> Self {
    Self::Inline {
      len: 0,
      bytes: [0u8; INLINE_LABEL_BYTES],
    }
  }
}

impl CompactLabel {
  fn from_slice(bytes: &[u8]) -> Self {
    if bytes.len() <= INLINE_LABEL_BYTES {
      let mut buf = [0u8; INLINE_LABEL_BYTES];
      if let Some(dst) = buf.get_mut(..bytes.len()) {
        dst.copy_from_slice(bytes);
      }
      Self::Inline {
        len: u8::try_from(bytes.len()).unwrap_or(0),
        bytes: buf,
      }
    } else {
      Self::Heap(bytes.into())
    }
  }

  fn from_concat(head: &[u8], tail: &[u8]) -> Self {
    let total = head.len().saturating_add(tail.len());
    if total <= INLINE_LABEL_BYTES {
      let mut buf = [0u8; INLINE_LABEL_BYTES];
      if let Some(dst) = buf.get_mut(..head.len()) {
        dst.copy_from_slice(head);
      }
      if let Some(dst) = buf.get_mut(head.len()..total) {
        dst.copy_from_slice(tail);
      }
      Self::Inline {
        len: u8::try_from(total).unwrap_or(0),
        bytes: buf,
      }
    } else {
      let mut vec = Vec::with_capacity(total);
      vec.extend_from_slice(head);
      vec.extend_from_slice(tail);
      Self::Heap(vec.into_boxed_slice())
    }
  }

  #[inline]
  fn as_slice(&self) -> &[u8] {
    match self {
      Self::Inline { len, bytes } => bytes.get(..usize::from(*len)).unwrap_or_default(),
      Self::Heap(bytes) => bytes,
    }
  }

  #[inline]
  fn len(&self) -> usize {
    self.as_slice().len()
  }

  #[cfg(test)]
  #[inline]
  fn is_empty(&self) -> bool {
    self.len() == 0
  }

  #[inline]
  fn first(&self) -> Option<&u8> {
    self.as_slice().first()
  }

  /// Moves any heap label buffer into a `Vec<u8>` without copying or dropping on the shard.
  fn into_heap_vec(self) -> Vec<u8> {
    match self {
      Self::Inline { .. } => Vec::new(),
      Self::Heap(bytes) => bytes.into_vec(),
    }
  }
}

/// Format: inline child entries fitting within `size_of::<Vec<(u8, Slot)>>()` (24B on 64-bit:
/// 1B tag + 1B len + 3B keys + 12B slots = 20B <= 24B; avoids heap allocations for leaf and low-fanout nodes).
const SMALL_CHILDREN_CAP: usize = 3;

/// Compact ascending child table keyed by each child edge's first byte.
#[derive(Clone, Debug, Default)]
enum CompactChildren {
  #[default]
  Empty,
  One(u8, Slot),
  Small {
    len: u8,
    keys: [u8; SMALL_CHILDREN_CAP],
    slots: [Slot; SMALL_CHILDREN_CAP],
  },
  Many(Vec<(u8, Slot)>),
}

impl CompactChildren {
  #[inline]
  fn len(&self) -> usize {
    match self {
      Self::Empty => 0,
      Self::One(_, _) => 1,
      Self::Small { len, .. } => usize::from(*len),
      Self::Many(vec) => vec.len(),
    }
  }

  #[inline]
  fn get(&self, index: usize) -> Option<(u8, Slot)> {
    match self {
      Self::Empty => None,
      Self::One(first, slot) => (index == 0).then_some((*first, *slot)),
      Self::Small { len, keys, slots } => {
        if index < usize::from(*len) {
          Some((*keys.get(index)?, *slots.get(index)?))
        } else {
          None
        }
      }
      Self::Many(vec) => vec.get(index).copied(),
    }
  }

  #[inline]
  fn only(&self) -> Option<(u8, Slot)> {
    match self {
      Self::One(first, slot) => Some((*first, *slot)),
      Self::Small {
        len: 1,
        keys,
        slots,
      } => Some((*keys.first()?, *slots.first()?)),
      Self::Many(vec) => match vec.as_slice() {
        [entry] => Some(*entry),
        _ => None,
      },
      _ => None,
    }
  }

  #[inline]
  fn find(&self, byte: u8) -> Option<(usize, Slot)> {
    match self {
      Self::Empty => None,
      Self::One(first, slot) => (*first == byte).then_some((0, *slot)),
      Self::Small { len, keys, slots } => {
        let count = usize::from(*len).min(SMALL_CHILDREN_CAP);
        for index in 0..count {
          if keys.get(index) == Some(&byte) {
            return slots.get(index).copied().map(|slot| (index, slot));
          }
        }
        None
      }
      Self::Many(vec) => vec
        .binary_search_by_key(&byte, |(first, _)| *first)
        .ok()
        .and_then(|index| vec.get(index).map(|(_, slot)| (index, *slot))),
    }
  }

  #[inline]
  fn set_slot(&mut self, index: usize, child: Slot) {
    match self {
      Self::Empty => {}
      Self::One(_, slot) => {
        if index == 0 {
          *slot = child;
        }
      }
      Self::Small { len, slots, .. } => {
        if index < usize::from(*len)
          && let Some(slot) = slots.get_mut(index)
        {
          *slot = child;
        }
      }
      Self::Many(vec) => {
        if let Some(entry) = vec.get_mut(index) {
          entry.1 = child;
        }
      }
    }
  }

  fn insert(&mut self, first: u8, child: Slot) {
    match self {
      Self::Empty => *self = Self::One(first, child),
      Self::One(k0, s0) => {
        let (k0, s0) = (*k0, *s0);
        let mut keys = [0u8; SMALL_CHILDREN_CAP];
        let mut slots = [0 as Slot; SMALL_CHILDREN_CAP];
        if first < k0 {
          keys[0] = first;
          slots[0] = child;
          keys[1] = k0;
          slots[1] = s0;
        } else {
          keys[0] = k0;
          slots[0] = s0;
          keys[1] = first;
          slots[1] = child;
        }
        *self = Self::Small {
          len: 2,
          keys,
          slots,
        };
      }
      Self::Small { len, keys, slots } => {
        let count = usize::from(*len).min(SMALL_CHILDREN_CAP);
        if count < SMALL_CHILDREN_CAP {
          let at = keys
            .get(..count)
            .map_or(count, |ks| ks.partition_point(|byte| *byte < first));
          for idx in (at..count).rev() {
            let next = idx.saturating_add(1);
            if let (Some(&k), Some(&s)) = (keys.get(idx), slots.get(idx))
              && let (Some(kd), Some(sd)) = (keys.get_mut(next), slots.get_mut(next))
            {
              *kd = k;
              *sd = s;
            }
          }
          if let (Some(kd), Some(sd)) = (keys.get_mut(at), slots.get_mut(at)) {
            *kd = first;
            *sd = child;
          }
          *len = u8::try_from(count.saturating_add(1)).unwrap_or(*len);
        } else {
          let mut vec = Vec::with_capacity(SMALL_CHILDREN_CAP.saturating_add(1));
          for idx in 0..count {
            if let (Some(&k), Some(&s)) = (keys.get(idx), slots.get(idx)) {
              vec.push((k, s));
            }
          }
          let at = vec.partition_point(|(byte, _)| *byte < first);
          vec.insert(at, (first, child));
          *self = Self::Many(vec);
        }
      }
      Self::Many(vec) => {
        let at = vec.partition_point(|(byte, _)| *byte < first);
        vec.insert(at, (first, child));
      }
    }
  }

  fn remove_small(&mut self, index: usize) {
    let Self::Small { len, keys, slots } = self else {
      return;
    };
    let count = usize::from(*len).min(SMALL_CHILDREN_CAP);
    if index >= count {
      return;
    }
    let next_count = count.saturating_sub(1);
    for idx in index..next_count {
      let src = idx.saturating_add(1);
      if let (Some(&k), Some(&s)) = (keys.get(src), slots.get(src))
        && let (Some(kd), Some(sd)) = (keys.get_mut(idx), slots.get_mut(idx))
      {
        *kd = k;
        *sd = s;
      }
    }
    match next_count {
      0 => *self = Self::Empty,
      1 => {
        if let (Some(&k), Some(&s)) = (keys.first(), slots.first()) {
          *self = Self::One(k, s);
        }
      }
      _ => *len = u8::try_from(next_count).unwrap_or(0),
    }
  }

  fn remove(&mut self, index: usize) {
    match self {
      Self::Empty => {}
      Self::One(_, _) => {
        if index == 0 {
          *self = Self::Empty;
        }
      }
      Self::Small { .. } => self.remove_small(index),
      Self::Many(vec) => {
        if index < vec.len() {
          vec.remove(index);
          match vec.as_slice() {
            [] => *self = Self::Empty,
            [entry] => *self = Self::One(entry.0, entry.1),
            _ => {}
          }
        }
      }
    }
  }

  fn for_each(&self, mut visit: impl FnMut(u8, Slot)) {
    for index in 0..self.len() {
      if let Some((first, slot)) = self.get(index) {
        visit(first, slot);
      }
    }
  }

  /// Moves any heap child list out without copying or dropping on the shard.
  fn into_heap_vec(self) -> Vec<(u8, Slot)> {
    match self {
      Self::Empty | Self::One(_, _) | Self::Small { .. } => Vec::new(),
      Self::Many(vec) => vec,
    }
  }
}

/// One node: the edge bytes from its parent, the value whose key ends here, and its children.
#[derive(Debug)]
struct Node<V> {
  /// The edge's bytes from the parent: empty only at a map's root.
  label: CompactLabel,
  /// The value whose key ends here.
  value: Option<V>,
  /// The children, each under the first byte of its label (distinct), ascending.
  children: CompactChildren,
  /// The values in this node's subtree, its own included.
  count: u32,
  /// The maps, parents and held subtrees that name this node.
  holders: u32,
}

/// What a map's values are told as nodes holding them are copied and freed (module docs, "Values with a resource").
pub trait Holders<V> {
  /// A copy of a node made one more holder of `value`.
  fn copied(&mut self, value: &V);
  /// The last node holding `value` was freed.
  fn freed(&mut self, value: V);
  /// A node no holder names any more was freed by a release ([`Nodes::release_step`]): its label and its child list,
  /// which a release moves out to be dropped on another thread ([`crate::reaped`]). Dropped here by default.
  fn node_freed(&mut self, _label: Vec<u8>, _children: Vec<(u8, u32)>) {}
}

/// The holders of values that name nothing outside the arena: both events are nothing to them.
pub struct Plain;

impl<V> Holders<V> for Plain {
  fn copied(&mut self, _value: &V) {}
  fn freed(&mut self, _value: V) {}
}

/// The arena of nodes the maps made from one another share.
#[derive(Debug)]
pub struct Nodes<V> {
  slots: Vec<Option<Node<V>>>,
  /// Freed slots, reused before the arena grows.
  free: Vec<Slot>,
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

  fn node(&self, slot: Slot) -> Option<&Node<V>> {
    let node = self.slots.get(slot_index(slot)).and_then(Option::as_ref);
    if node.is_none() {
      self.missing.set(self.missing.get().saturating_add(1));
    }
    node
  }

  fn node_mut(&mut self, slot: Slot) -> Option<&mut Node<V>> {
    let node = self
      .slots
      .get_mut(slot_index(slot))
      .and_then(Option::as_mut);
    if node.is_none() {
      self.missing.set(self.missing.get().saturating_add(1));
    }
    node
  }

  /// A new node, in a freed slot when there is one.
  fn alloc(&mut self, node: Node<V>) -> Slot {
    if let Some(slot) = self.free.pop()
      && let Some(place) = self.slots.get_mut(slot_index(slot))
    {
      *place = Some(node);
      return slot;
    }
    let slot = u32::try_from(self.slots.len()).unwrap_or(u32::MAX);
    self.slots.push(Some(node));
    slot
  }

  /// Takes a node out of its slot, which is freed.
  fn take(&mut self, slot: Slot) -> Option<Node<V>> {
    let node = self.slots.get_mut(slot_index(slot)).and_then(Option::take);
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
    self
      .node(slot)
      .map_or(0, |node| usize::try_from(node.count).unwrap_or(usize::MAX))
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
      children.for_each(|_, child| releasing.pending.push(child));
      if let Some(value) = value {
        holders.freed(value);
      }
      holders.node_freed(label.into_heap_vec(), children.into_heap_vec());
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
fn child_of<V>(node: &Node<V>, byte: u8) -> Option<(usize, Slot)> {
  node.children.find(byte)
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
  let copy = Node {
    label: node.label.clone(),
    value: node.value.clone(),
    children: node.children.clone(),
    count: node.count,
    holders: 1,
  };
  if let Some(value) = &copy.value {
    holders.copied(value);
  }
  copy.children.for_each(|_, child| nodes.hold(child));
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
      let (_, child) = child_of(node, *first)?;
      let label = &nodes.node(child)?.label;
      rest = rest.strip_prefix(label.as_slice())?;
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
    let Some(mut at) = self.root else {
      return false;
    };
    let mut rest = key;
    loop {
      let Some(node) = nodes.node(at) else {
        return false;
      };
      if node.holders != 1 {
        return false;
      }
      let Some(first) = rest.first() else {
        return node.value.is_some();
      };
      let Some((_, child)) = child_of(node, *first) else {
        return false;
      };
      let Some(child_node) = nodes.node(child) else {
        return false;
      };
      let Some(next) = rest.strip_prefix(child_node.label.as_slice()) else {
        return false;
      };
      rest = next;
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
          label: CompactLabel::default(),
          value: None,
          children: CompactChildren::Empty,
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
      let (_, child) = child_of(node, *first)?;
      let label = nodes.node(child)?.label.as_slice();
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
fn graft_top<V: Clone>(
  nodes: &mut Nodes<V>,
  shared: Shared,
  holders: &mut impl Holders<V>,
) -> Node<V> {
  let mut top = copy_of(nodes, shared.slot, shared.skip, holders);
  nodes.release(shared.slot, holders);
  // A map's root may be a bare edge (no value, one child); a grafted node may not, so the child takes its place, the
  // edge's bytes before its own.
  if top.value.is_none()
    && let Some((_, only)) = top.children.only()
  {
    let mut below = copy_of(nodes, only, 0, holders);
    nodes.release(only, holders);
    below.label = CompactLabel::from_concat(top.label.as_slice(), below.label.as_slice());
    top = below;
  }
  top
}

/// A new node like the one at `slot`, its label's first `skip` bytes dropped: its value told it has one more holder
/// and each child held once more.
fn copy_of<V: Clone>(
  nodes: &mut Nodes<V>,
  slot: Slot,
  skip: usize,
  holders: &mut impl Holders<V>,
) -> Node<V> {
  let copy = nodes.node(slot).map(|node| Node {
    label: CompactLabel::from_slice(node.label.as_slice().get(skip..).unwrap_or_default()),
    value: node.value.clone(),
    children: node.children.clone(),
    count: node.count,
    holders: 1,
  });
  let Some(copy) = copy else {
    return Node {
      label: CompactLabel::default(),
      value: None,
      children: CompactChildren::Empty,
      count: 0,
      holders: 1,
    };
  };
  if let Some(value) = &copy.value {
    holders.copied(value);
  }
  copy.children.for_each(|_, child| nodes.hold(child));
  copy
}

/// Points the child at `index` of the node at `slot` at `child`: the node's slot is unique-made already, so the
/// edit touches no other map's node.
fn set_child<V>(nodes: &mut Nodes<V>, slot: Slot, index: usize, child: Slot) {
  if let Some(node) = nodes.node_mut(slot) {
    node.children.set_slot(index, child);
  }
}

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
    match top.label.first().copied() {
      None => {
        if let Some(node) = nodes.node_mut(slot) {
          node.value = top.value;
          node.children = top.children;
        }
      }
      Some(first) => {
        let child = nodes.alloc(top);
        if let Some(node) = nodes.node_mut(slot) {
          node.children.insert(first, child);
        }
      }
    }
    return slot;
  };
  let found = nodes.node(slot).and_then(|node| child_of(node, first));
  match found {
    None => {
      top.label = CompactLabel::from_concat(rest, top.label.as_slice());
      let child = nodes.alloc(top);
      if let Some(node) = nodes.node_mut(slot) {
        node.children.insert(first, child);
      }
    }
    Some((index, child)) => {
      let (label_len, common) = nodes.node(child).map_or((0, 0), |node| {
        let slice = node.label.as_slice();
        (slice.len(), common_prefix(slice, rest))
      });
      if common == label_len {
        let below = rest.get(common..).unwrap_or_default();
        let child = graft_at(nodes, child, below, top, holders);
        set_child(nodes, slot, index, child);
      } else {
        // The destination and the child part within the child's label: split it there.
        let child = unique(nodes, child, holders);
        let (prefix_label, tail_label, child_count) = nodes
          .node(child)
          .map(|node| {
            let slice = node.label.as_slice();
            (
              CompactLabel::from_slice(slice.get(..common).unwrap_or_default()),
              CompactLabel::from_slice(slice.get(common..).unwrap_or_default()),
              node.count,
            )
          })
          .unwrap_or_default();
        let tail_first = tail_label.first().copied().unwrap_or_default();
        if let Some(node) = nodes.node_mut(child) {
          node.label = tail_label;
        }
        let rest_tail = rest.get(common..).unwrap_or_default();
        let grafted_first = rest_tail.first().copied().unwrap_or_default();
        top.label = CompactLabel::from_concat(rest_tail, top.label.as_slice());
        let grafted = nodes.alloc(top);
        let mut children = CompactChildren::One(tail_first, child);
        children.insert(grafted_first, grafted);
        let middle = nodes.alloc(Node {
          label: prefix_label,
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
  let found = nodes.node(slot).and_then(|node| child_of(node, first));
  let replaced = match found {
    None => {
      let leaf = nodes.alloc(Node {
        label: CompactLabel::from_slice(rest),
        value: Some(value),
        children: CompactChildren::Empty,
        count: 1,
        holders: 1,
      });
      if let Some(node) = nodes.node_mut(slot) {
        node.children.insert(first, leaf);
      }
      None
    }
    Some((index, child)) => {
      let (label_len, common) = nodes.node(child).map_or((0, 0), |node| {
        let slice = node.label.as_slice();
        (slice.len(), common_prefix(slice, rest))
      });
      if common == label_len {
        let below = rest.get(common..).unwrap_or_default();
        let (child, replaced) = insert_at(nodes, child, below, value, holders);
        set_child(nodes, slot, index, child);
        replaced
      } else {
        // The key leaves the child's label partway: split the label there.
        let child = unique(nodes, child, holders);
        let (prefix_label, tail_label, child_count) = nodes
          .node(child)
          .map(|node| {
            let slice = node.label.as_slice();
            (
              CompactLabel::from_slice(slice.get(..common).unwrap_or_default()),
              CompactLabel::from_slice(slice.get(common..).unwrap_or_default()),
              node.count,
            )
          })
          .unwrap_or_default();
        let tail_first = tail_label.first().copied().unwrap_or_default();
        if let Some(node) = nodes.node_mut(child) {
          node.label = tail_label;
        }
        let mut middle = Node {
          label: prefix_label,
          value: None,
          children: CompactChildren::One(tail_first, child),
          count: child_count.saturating_add(1),
          holders: 1,
        };
        match rest.get(common..) {
          Some(below) if !below.is_empty() => {
            let leaf = nodes.alloc(Node {
              label: CompactLabel::from_slice(below),
              value: Some(value),
              children: CompactChildren::Empty,
              count: 1,
              holders: 1,
            });
            middle
              .children
              .insert(below.first().copied().unwrap_or_default(), leaf);
          }
          _ => middle.value = Some(value),
        }
        let middle = nodes.alloc(middle);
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
      let found = nodes.node(slot).and_then(|node| child_of(node, first));
      let Some((index, child)) = found else {
        return (Some(slot), None);
      };
      let label = nodes.node(child).map_or(0, |node| node.label.len());
      let below = rest.get(label..).unwrap_or_default();
      let (child, removed) = remove_at(nodes, child, below, false, holders);
      if let Some(node) = nodes.node_mut(slot) {
        match child {
          Some(child) => node.children.set_slot(index, child),
          None => node.children.remove(index),
        }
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

/// The node at `slot`, below a map's root, after a change beneath it: freed when it is left with no value and no child,
/// replaced by its only child when it is left a bare edge (the child takes the edge's bytes before its own), else itself.
fn tidied<V: Clone>(
  nodes: &mut Nodes<V>,
  slot: Slot,
  holders: &mut impl Holders<V>,
) -> Option<Slot> {
  let node = nodes.node(slot)?;
  if node.value.is_some() {
    return Some(slot);
  }
  match node.children.len() {
    0 => {
      nodes.take(slot);
      None
    }
    1 => {
      let (_, only) = node.children.only()?;
      let only = unique(nodes, only, holders);
      let prefix = nodes
        .node(slot)
        .map(|n| n.label.clone())
        .unwrap_or_default();
      if let Some(node) = nodes.node_mut(only) {
        node.label = CompactLabel::from_concat(prefix.as_slice(), node.label.as_slice());
      }
      nodes.take(slot);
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
  let found = rest
    .first()
    .and_then(|first| nodes.node(slot).and_then(|node| child_of(node, *first)));
  let Some((index, child)) = found else {
    return (Some(slot), None);
  };
  let label = nodes.node(child).map_or(0, |node| node.label.len());
  let common = nodes
    .node(child)
    .map_or(0, |node| common_prefix(node.label.as_slice(), rest));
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
  let Some(node) = nodes.node_mut(slot) else {
    return;
  };
  match replacement {
    Some(replacement) => node.children.set_slot(index, replacement),
    None => node.children.remove(index),
  }
  node.count = node
    .count
    .saturating_sub(u32::try_from(taken).unwrap_or(u32::MAX));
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
        self.key.extend_from_slice(node.label.as_slice());
        if let Some(value) = &node.value {
          return Some((self.key.clone(), value));
        }
        continue;
      }
      match node.children.get(next) {
        Some((_, child)) => {
          if let Some(top) = self.stack.last_mut() {
            top.1 = next.saturating_add(1);
          }
          let below = base.saturating_add(node.label.len());
          self.key.truncate(below);
          self.stack.push((child, 0, below, false));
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
      1 => (0..MAPS).prop_map(|map| Step::Fork { map }),
      1 => (0..MAPS).prop_map(|map| Step::Release { map }),
      1 => (0..MAPS, key(), 0..MAPS, key()).prop_map(|(from, src, to, dst)| Step::Graft { from, src, to, dst }),
      1 => (0..MAPS, key()).prop_map(|(map, prefix)| Step::Cut { map, prefix }),
    ]
  }

  /// Every node's count is its subtree's values, and every non-root node has a label and is not a bare single edge.
  fn checked(nodes: &Nodes<u32>, slot: Slot, root: bool) -> usize {
    let node = nodes.node(slot).expect("a live node");
    let mut entries = Vec::with_capacity(node.children.len());
    node
      .children
      .for_each(|first, child| entries.push((first, child)));
    let below: usize = entries
      .iter()
      .map(|(_, child)| checked(nodes, *child, false))
      .sum();
    let count = below + usize::from(node.value.is_some());
    assert_eq!(usize::try_from(node.count).unwrap(), count, "a stale count");
    if !root {
      assert!(!node.label.is_empty(), "an empty label below the root");
      assert!(
        node.value.is_some() || node.children.len() > 1,
        "a bare edge left in place"
      );
    }
    for pair in entries.windows(2) {
      assert!(pair[0].0 < pair[1].0, "children out of order");
    }
    for (first, child) in &entries {
      assert_eq!(
        nodes.node(*child).expect("a child").label.first(),
        Some(first)
      );
    }
    count
  }

  /// A map of the oracle's and the ordered map it is held to.
  type Modeled = (Ptrie<u32>, BTreeMap<Vec<u8>, u32>);

  proptest! {
    #![proptest_config(slates_test_seeds::unseeded(ProptestConfig { cases: slates_test_seeds::cases(400), ..ProptestConfig::default() }))]

    /// A-534, A-586. Do: run generated histories of inserts, removes, forks, releases, grafts and cuts over several maps
    /// sharing one arena. Expect: every map reads as its own copied ordered map would after every step (each key, the byte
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
              let removed = trie.remove(&mut nodes, &key, &mut counted);
              prop_assert_eq!(removed, model.remove(&key));
              if let Some(removed) = removed {
                counted.freed(removed);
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
