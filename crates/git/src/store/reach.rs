//! A-614's D(k) and reached sets as a type of derived data (A-647 parts 2 to 4; A-645 "Derived data, one mechanism";
//! §4.17.2 "The repository in git's terms" item 3).
//!
//! **The type** ([`ReachSets`]). The value of a ref's version (its green and its index `k`) is two sets of positions:
//! the objects its head reaches, and D(k), what the version brought. Both are what A-614's admission computes, and the
//! type computes them with the same walks over the committed index, from the version's record and its parents' values
//! alone:
//! - a fast-forward: D(k) is the walk from the head that stops at every object version `k - 1` reached, and the reached
//!   set is that set grown by D(k);
//! - a rewrite or a create: the reached set is the set of the version it was remade from and the walk beyond it; D(k)
//!   is the walk that stops at version `k - 1`'s set, or, with no head before it, everything reached;
//! - a delete: both empty.
//!
//! Which version a set was remade from is found among the greens' heads when the move is admitted (the green whose head
//! the new head descends from, at its version then), so the store records it with the version (`Followed`): a
//! derivation reads only recorded history. A version's parents in this history (the `Graph` the repository is) are
//! version `k - 1` when it had a head, then the version its set was remade from.
//!
//! **Kept with no second walk, and the store's one copy** (A-647 part 3). The store's commit puts each version's sets,
//! as its admission walked them, as the version's value, held by the version's record; the store serves every
//! version's D(k) and reached set from it ([`Repository::brought`], [`Repository::reached`]) and keeps the sets nowhere
//! else. [`Repository::reach_value`] hands the owner a ref's newest value, which it keeps under (type, version) as it
//! commits (`Derivations::keep`), and a tier that lacks a value derives it with a fill, the same value by identity. A
//! derivation's walks are the admission's own and counted as any walk is ([`super::StoreCounters`]).
//!
//! **A version stores what it adds** (A-647 part 4, format 3). Each set is a tree of derived nodes over fixed blocks of
//! positions ([`Shape`], derived from the store's window: a block is the most positions whose runs fit one window when
//! every other position is a run of its own, and an inner node names as many children as one window holds). A leaf
//! holds a block's runs, each relative to the block, so two blocks of the same runs are one node by identity; an inner
//! node of level `l` names the children of its range that hold any of the set, its payload its level and a bit for
//! each child slot; a range the set holds whole is one node a level, whatever its place, so a run over many blocks
//! costs a node a level. The root's level is the least whose range covers the set's last block. The tree is a function
//! of the set and the window alone, never of the history that made it, so the same set is the same root on every tier;
//! and the store keeps a node once, whoever puts it, so a version's value adds only the nodes no earlier set had: the
//! leaves of the blocks its D(k) touches and the inner nodes above them, never its reached set again. Format 2 (part
//! 3) kept each version's sets as one sorted sequence of runs, which the store cut into windows: a version whose D(k)
//! fell below its newest run (a merge of an older root) moved every window after it, and so stored its reached set
//! again whole.
//!
//! **A value's bytes**: a derived node naming its reached set's tree's root, then D(k)'s, each left out for an empty
//! set; its payload a tag, a byte whose bits say which it names, then its trees' shape (a block's positions, then an
//! inner node's children, eight bytes each, little-endian), so a value reads alone whatever window made it. A leaf's
//! payload is a tag and its runs, each a start and an end relative to its block (eight bytes each, little-endian),
//! ascending with a gap between each two; an inner node's, a tag, its level and its bitmap. Nodes in any other form,
//! and a child of another level than one below its parent, are refused. The window is part of the type's name, since
//! the shape is.

use std::collections::BTreeMap;
use std::mem::size_of;

use slates_vcs::content::{IDENTITY_BYTES, encode_derived};
use slates_vcs::derived::{DerivedType, Graph, Mode};
use slates_vcs::{ContentId, ContentRefused, ContentStore};

use super::{Followed, Repository, StoreRefused, Version};
use crate::object_name::ObjectId;
use crate::store::{Positions, Push};

/// Format: the type's name and its format's version (format 4: word-bitmap persistent tree with
/// Roaring R/A/B leaves [A: Lemire, Kaser, Kurz 2016]); the window its trees are shaped by follows,
/// eight bytes, big-endian.
const TYPE_NAME: &[u8] = b"slates-git reach sets 4 ";

/// Format: the bytes of a count or shape word, little-endian.
const WORD_BYTES: usize = size_of::<u64>();

/// Format: the bytes of one Roaring run-container pair: `(start: u16, last_inclusive: u16)`.
const PAIR_BYTES: usize = size_of::<(u16, u16)>();

/// Format: the bytes of one Roaring array-container element: `pos: u16`.
const ELEM_BYTES: usize = size_of::<u16>();

/// Format: the width of one `u16` Roaring container domain (`u16::MAX + 1 = 65_536`)
/// [A: Lemire, Kaser, Kurz 2016, "Consistently faster and smaller compressed bitmaps with Roaring"].
const MAX_BLOCK: u64 = (u16::MAX as u64) + 1;

/// Derived: an inner node's word-bitmap fanout (`u64::BITS = 64`), so `rank_below` is a single
/// machine-word `popcnt` and a leaf block of `WORD_FANOUT²` = 4,096 positions has a 512-byte max
/// bitmap while providing high structural sharing across many refs.
const WORD_FANOUT: u64 = u64::BITS as u64;

/// Format: the first byte of a Roaring run-container leaf: `(start: u16, last_inclusive: u16)` pairs.
const LEAF_RUN: u8 = b'R';

/// Format: the first byte of a Roaring array-container leaf: sorted `u16` positions.
const LEAF_ARRAY: u8 = b'A';

/// Format: the first byte of a Roaring bitmap-container leaf: `block.div_ceil(8)` bit bytes.
const LEAF_BITMAP: u8 = b'B';

/// Format: the first byte of an inner node's payload: its level, then a bit for each child slot.
const INNER: u8 = b'I';

/// Format: the first byte of a value's payload: which sets it names, then its trees' shape.
const VALUE: u8 = b'V';

/// Format: the bit of a value's second payload byte that says it names a reached set's root (left out when empty).
const REACHED: u8 = 1;

/// Format: the bit that says it names D(k)'s root, after the reached set's (left out when empty).
const BROUGHT: u8 = 2;

/// Format: an inner node's head before its bitmap: its tag and its level, a byte each.
const INNER_HEAD: usize = size_of::<(u8, u8)>();

/// Format: an inner node's bitmap keeps a bit for each child slot, the first slot in the first byte's lowest bit, as
/// many slots a byte as a byte has bits.
const SLOT_BITS: u64 = u8::BITS as u64;

/// A set's tree's shape (module docs), derived from the store's window and machine word width:
/// the positions a leaf covers (at most `MAX_BLOCK`) and the children an inner node names (at most
/// `WORD_FANOUT`, one `u64` bitmap word).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Shape {
  /// Positions a leaf covers: `fanout²` capped to what fits in `window` as a bitmap and in `u16`.
  pub(crate) block: u64,
  /// Children an inner node names: `WORD_FANOUT` when a word-fanout inner node fits `window`.
  pub(crate) fanout: u64,
}

impl Shape {
  /// The shape for a store of `window`; `None` for a window too short for a leaf of two positions
  /// or an inner node of two children. Uses Roaring's canonical `MAX_BLOCK` (65,536 positions,
  /// 8 KiB max bitmap) whenever `window` holds it so large repositories store ~15× fewer leaf
  /// chunks per ref.
  pub(crate) fn of(window: usize) -> Option<Shape> {
    let fanout = fanout_for(window)?.min(WORD_FANOUT);
    let leaf_head = encode_derived(&[], &[LEAF_BITMAP])?.len();
    let max_bitmap_bits = u64::try_from(window.checked_sub(leaf_head)?)
      .ok()?
      .checked_mul(SLOT_BITS)?;
    let block = max_bitmap_bits.min(MAX_BLOCK) & !1;
    Shape::recorded(block, fanout)
  }

  /// The shape a value records, as [`Shape::of`] makes one: a block of an even count of positions,
  /// at least two and at most `MAX_BLOCK`, and at least two children a node; `None` for any other.
  fn recorded(block: u64, fanout: u64) -> Option<Shape> {
    ((2..=MAX_BLOCK).contains(&block) && block.is_multiple_of(2) && fanout >= 2)
      .then_some(Shape { block, fanout })
  }

  /// The least level whose node, from block 0, covers block `block`: the root's level of a set whose last block it is.
  pub(crate) fn level_of(self, block: u64) -> u32 {
    let (mut level, mut covered) = (0_u32, 1_u64);
    while covered <= block {
      covered = covered.saturating_mul(self.fanout);
      level = level.saturating_add(1);
    }
    level
  }

  /// The blocks a node of `level` covers: the fanout to the level's power.
  fn blocks(self, level: u32) -> Option<u64> {
    self.fanout.checked_pow(level)
  }

  /// The positions a node of `level` covers.
  fn span(self, level: u32) -> Option<u64> {
    self.block.checked_mul(self.blocks(level)?)
  }

  /// The positions `[start, end)` the node of `level` whose first block is `first` covers.
  fn range(self, level: u32, first: u64) -> Option<(u64, u64)> {
    let start = first.checked_mul(self.block)?;
    Some((start, start.checked_add(self.span(level)?)?))
  }

  /// The bytes of an inner node's bitmap.
  fn bitmap_len(self) -> Option<usize> {
    bitmap_bytes(self.fanout)
  }
}

/// The bytes of a bitmap of `fanout` child slots, a bit each.
fn bitmap_bytes(fanout: u64) -> Option<usize> {
  usize::try_from(fanout.div_ceil(SLOT_BITS)).ok()
}

/// An inner node's payload's length for `fanout` children: its tag, its level, and a bit for each child slot.
fn inner_payload_len(fanout: u64) -> Option<usize> {
  bitmap_bytes(fanout)?.checked_add(INNER_HEAD)
}

/// The most children an inner node of one `window` names, by the store's own layout of a derived node.
fn fanout_for(window: usize) -> Option<u64> {
  let count = encode_derived(&[], &[])?.len();
  let name = encode_derived(&[ContentId([0; IDENTITY_BYTES])], &[])?
    .len()
    .checked_sub(count)?;
  let bytes = |fanout: u64| {
    count
      .checked_add(name.checked_mul(usize::try_from(fanout).ok()?)?)?
      .checked_add(inner_payload_len(fanout)?)
  };
  let mut fanout = u64::try_from(window.checked_div(name)?).ok()?;
  while fanout > 0 && bytes(fanout).is_none_or(|len| len > window) {
    fanout = fanout.saturating_sub(1);
  }
  Some(fanout)
}

/// Why the type refused to derive a version. Each leaves the store as it was.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReachRefused {
  /// The repository holds no version `version` of `green`.
  NoVersion {
    /// The green.
    green: u64,
    /// The version's index.
    version: u64,
  },
  /// The parents' values given are not the ones the version's record names: too few, or too many.
  Parents {
    /// The green.
    green: u64,
    /// The version's index.
    version: u64,
  },
  /// The value `node` does not read as the type's two sets.
  Malformed {
    /// The node.
    node: ContentId,
  },
  /// A walk met `id`, which the index does not hold: the version's objects are not all committed.
  Unindexed {
    /// The object.
    id: ObjectId,
  },
  /// The store refused a walk.
  Store(StoreRefused),
  /// The content store refused the value.
  Content(ContentRefused),
}

/// A version's two sets: what its head reaches, and D(k), what it brought.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sets {
  /// The positions its head reaches.
  pub reached: Positions,
  /// D(k): the positions it brought.
  pub brought: Positions,
}

impl Sets {
  /// The sets the value `root` holds, read from `store` (module docs): each set's tree by the shape the value records;
  /// `None` when it is no value of the type.
  pub fn read(store: &ContentStore, root: &ContentId) -> Option<Sets> {
    let node = store.derived(root)?;
    let (&VALUE, rest) = node.payload().split_first()? else {
      return None;
    };
    let (&present, rest) = rest.split_first()?;
    let (block, rest) = rest.split_first_chunk::<WORD_BYTES>()?;
    let fanout = <[u8; WORD_BYTES]>::try_from(rest).ok()?;
    let shape = Shape::recorded(u64::from_le_bytes(*block), u64::from_le_bytes(fanout))?;
    if present & !(REACHED | BROUGHT) != 0 {
      return None;
    }
    let mut names = node.names();
    let mut set = |flag: u8| match present & flag {
      0 => Some(Positions::new()),
      _ => read_tree(store, names.next()?, shape),
    };
    let reached = set(REACHED)?;
    let brought = set(BROUGHT)?;
    names.next().is_none().then_some(Sets { reached, brought })
  }

  /// Whether the reached set stored under value `root` contains `position`, read by descending the
  /// set's bitmap-indexed tree with zero allocations; `None` when `root` is not a valid value.
  pub fn reached_contains(store: &ContentStore, root: &ContentId, position: u64) -> Option<bool> {
    let node = store.derived(root)?;
    let (&VALUE, rest) = node.payload().split_first()? else {
      return None;
    };
    let (&present, rest) = rest.split_first()?;
    let (block, rest) = rest.split_first_chunk::<WORD_BYTES>()?;
    let fanout = <[u8; WORD_BYTES]>::try_from(rest).ok()?;
    let shape = Shape::recorded(u64::from_le_bytes(*block), u64::from_le_bytes(fanout))?;
    if present & !(REACHED | BROUGHT) != 0 {
      return None;
    }
    if present & REACHED == 0 {
      return Some(false);
    }
    let reached_root = node.names().next()?;
    tree_contains(store, reached_root, shape, position)
  }

  /// Puts the sets as the type's value of `shape` (module docs): each set's tree, then the node naming their roots,
  /// held once by the caller. Refused, nothing is kept.
  pub(super) fn put(
    &self,
    store: &mut ContentStore,
    shape: Shape,
  ) -> Result<ContentId, ContentRefused> {
    let reached = put_tree(store, shape, &self.reached)?;
    let brought = if self.brought == self.reached {
      if let Some(root) = reached {
        store.hold(&root)?;
      }
      reached
    } else {
      match put_tree(store, shape, &self.brought) {
        Ok(brought) => brought,
        Err(refused) => {
          let_go(store, reached.as_slice())?;
          return Err(refused);
        }
      }
    };
    let mut present = 0;
    if reached.is_some() {
      present |= REACHED;
    }
    if brought.is_some() {
      present |= BROUGHT;
    }
    let roots: Vec<ContentId> = reached.into_iter().chain(brought).collect();
    let mut payload = vec![VALUE, present];
    payload.extend_from_slice(&shape.block.to_le_bytes());
    payload.extend_from_slice(&shape.fanout.to_le_bytes());
    let node = store.put_derived(&roots, &payload);
    let released = let_go(store, &roots);
    match (node, released) {
      (Ok(node), Ok(())) => Ok(node.identity),
      (Ok(node), Err(refused)) => {
        store.release(&node.identity)?;
        Err(refused)
      }
      (Err(refused), _) => Err(refused),
    }
  }
}

/// Gives back one hold of each of `nodes`; past a refusal the rest still, and the first refusal is the answer.
fn let_go(store: &mut ContentStore, nodes: &[ContentId]) -> Result<(), ContentRefused> {
  let mut first = Ok(());
  for node in nodes {
    if let Err(refused) = store.release(node) {
      first = first.and(Err(refused));
    }
  }
  first
}

/// The count that would pass its width: the refusal of a tree's arithmetic past `u64`.
fn exhausted() -> ContentRefused {
  ContentRefused::CountExhausted
}

/// The shape for a store of `window`, or the store's own refusal of the least node the tree needs, an inner node of
/// two children, past that window.
pub(super) fn shape_of(window: usize) -> Result<Shape, ContentRefused> {
  Shape::of(window).ok_or_else(|| {
    let least = inner_payload_len(2)
      .and_then(|payload| encode_derived(&[ContentId([0; IDENTITY_BYTES]); 2], &vec![0; payload]))
      .map_or(u64::MAX, |bytes| {
        u64::try_from(bytes.len()).unwrap_or(u64::MAX)
      });
    ContentRefused::PastWindow {
      len: least,
      window: u64::try_from(window).unwrap_or(u64::MAX),
    }
  })
}

/// Puts `set` as its tree of `shape` (module docs), made whole from its runs: the store keeps each node once whatever
/// puts it, so a version stores only the nodes no set before it had. Its root, held once by the caller; `None` for the
/// empty set.
fn put_tree(
  store: &mut ContentStore,
  shape: Shape,
  set: &Positions,
) -> Result<Option<ContentId>, ContentRefused> {
  let runs = set.run_pairs();
  let Some(&(_, end)) = runs.last() else {
    return Ok(None);
  };
  let last = end.checked_sub(1).ok_or_else(exhausted)?;
  let level = shape.level_of(last.checked_div(shape.block).ok_or_else(exhausted)?);
  let mut builder = Builder {
    store,
    shape,
    owned: Vec::new(),
    full: Vec::new(),
  };
  let made = builder.node(level, 0, &runs);
  builder.settle(made)
}

/// A tree being put: the store, the shape, the holds its puts took (each given back as the tree settles, but for its
/// root's), and each level's node of a range the set covers whole, put once.
struct Builder<'s> {
  store: &'s mut ContentStore,
  shape: Shape,
  owned: Vec<ContentId>,
  full: Vec<ContentId>,
}

impl Builder<'_> {
  /// Puts a node, held once by the builder.
  fn put(&mut self, names: &[ContentId], payload: &[u8]) -> Result<ContentId, ContentRefused> {
    let identity = self.store.put_derived(names, payload)?.identity;
    self.owned.push(identity);
    Ok(identity)
  }

  /// The node of `level` whose first block is `first`, holding `runs`, the set's runs within its range; `None` for
  /// none.
  fn node(
    &mut self,
    level: u32,
    first: u64,
    runs: &[(u64, u64)],
  ) -> Result<Option<ContentId>, ContentRefused> {
    if runs.is_empty() {
      return Ok(None);
    }
    let (start, end) = self.shape.range(level, first).ok_or_else(exhausted)?;
    if runs == [(start, end)] {
      return self.full(level).map(Some);
    }
    let Some(below) = level.checked_sub(1) else {
      return self.leaf(start, runs).map(Some);
    };
    let span = self.shape.span(below).ok_or_else(exhausted)?;
    let blocks = self.shape.blocks(below).ok_or_else(exhausted)?;
    let mut names = Vec::new();
    let mut bitmap = vec![0_u8; self.shape.bitmap_len().ok_or_else(exhausted)?];
    // `runs` is strictly ascending and within `[start, end)`: slice each child slot linearly in
    // one pass with one reused buffer instead of inserting into a `BTreeMap`.
    let mut slot_runs: Vec<(u64, u64)> = Vec::new();
    let mut active_slot: Option<u64> = None;
    for &(run_start, run_end) in runs {
      let mut from = run_start;
      while from < run_end {
        let slot = from
          .checked_sub(start)
          .and_then(|d| d.checked_div(span))
          .ok_or_else(exhausted)?;
        if let Some(prev) = active_slot
          && prev != slot
        {
          self.push_child(
            (below, first, blocks, prev),
            &slot_runs,
            (&mut names, &mut bitmap),
          )?;
          slot_runs.clear();
        }
        active_slot = Some(slot);
        let bound = slot
          .checked_add(1)
          .and_then(|next| next.checked_mul(span))
          .and_then(|off| off.checked_add(start))
          .ok_or_else(exhausted)?;
        let to = run_end.min(bound);
        slot_runs.push((from, to));
        from = to;
      }
    }
    if let Some(last_slot) = active_slot {
      self.push_child(
        (below, first, blocks, last_slot),
        &slot_runs,
        (&mut names, &mut bitmap),
      )?;
    }
    self.inner(level, &names, bitmap).map(Some)
  }

  /// Builds child `slot` at level `below` from `slot_runs` and records it in `names` and `bitmap`.
  fn push_child(
    &mut self,
    (below, first, blocks, slot): (u32, u64, u64, u64),
    slot_runs: &[(u64, u64)],
    (names, bitmap): (&mut Vec<ContentId>, &mut [u8]),
  ) -> Result<(), ContentRefused> {
    let child_first = slot
      .checked_mul(blocks)
      .and_then(|offset| first.checked_add(offset))
      .ok_or_else(exhausted)?;
    if let Some(child) = self.node(below, child_first, slot_runs)? {
      names.push(child);
      set_bit(bitmap, slot).ok_or_else(exhausted)?;
    }
    Ok(())
  }

  /// A leaf of the block from `start`: picks the strictly smallest canonical Roaring container
  /// encoding (`LEAF_RUN`, `LEAF_ARRAY`, or `LEAF_BITMAP`, tie-broken R -> A -> B).
  fn leaf(&mut self, start: u64, runs: &[(u64, u64)]) -> Result<ContentId, ContentRefused> {
    let count = runs
      .iter()
      .try_fold(0_u64, |acc, &(s, e)| acc.checked_add(e.checked_sub(s)?))
      .ok_or_else(exhausted)?;
    let run_len = runs.len().saturating_mul(PAIR_BYTES);
    let array_len = usize::try_from(count)
      .unwrap_or(usize::MAX)
      .saturating_mul(ELEM_BYTES);
    let bmp_len = bitmap_bytes(self.shape.block).ok_or_else(exhausted)?;
    let payload = if run_len <= array_len && run_len <= bmp_len {
      encode_run_leaf(start, runs, run_len)?
    } else if array_len <= bmp_len {
      encode_array_leaf(start, runs, array_len)?
    } else {
      encode_bitmap_leaf(start, runs, bmp_len)?
    };
    self.put(&[], &payload)
  }

  /// An inner node of `level` naming `names`, the children its `bitmap` marks.
  fn inner(
    &mut self,
    level: u32,
    names: &[ContentId],
    bitmap: Vec<u8>,
  ) -> Result<ContentId, ContentRefused> {
    let level = u8::try_from(level).map_err(|_| exhausted())?;
    let mut payload = vec![INNER, level];
    payload.extend(bitmap);
    self.put(names, &payload)
  }

  /// The node of `level` whose whole range the set holds: one a level, whatever its place (module docs), put once.
  fn full(&mut self, level: u32) -> Result<ContentId, ContentRefused> {
    let at = usize::try_from(level).map_err(|_| exhausted())?;
    if let Some(node) = self.full.get(at) {
      return Ok(*node);
    }
    let node = match level.checked_sub(1) {
      None => self.leaf(0, &[(0, self.shape.block)])?,
      Some(below) => {
        let child = self.full(below)?;
        let fanout = usize::try_from(self.shape.fanout).map_err(|_| exhausted())?;
        let mut bitmap = vec![0_u8; self.shape.bitmap_len().ok_or_else(exhausted)?];
        for slot in 0..self.shape.fanout {
          set_bit(&mut bitmap, slot).ok_or_else(exhausted)?;
        }
        self.inner(level, &vec![child; fanout], bitmap)?
      }
    };
    self.full.push(node);
    Ok(node)
  }

  /// Ends the build: one hold kept on the root for the caller, every other hold the puts took given back; refused, all
  /// of them. Past a refusal the rest is given back still, and the first refusal is the answer.
  fn settle(
    self,
    made: Result<Option<ContentId>, ContentRefused>,
  ) -> Result<Option<ContentId>, ContentRefused> {
    let Builder { store, owned, .. } = self;
    let root = made.as_ref().ok().copied().flatten();
    let mut kept = false;
    let mut released = Ok(());
    for node in owned {
      if !kept && Some(node) == root {
        kept = true;
        continue;
      }
      if let Err(refused) = store.release(&node) {
        released = released.and(Err(refused));
      }
    }
    let root = made?;
    released?;
    Ok(root)
  }
}

/// Where child slot `slot` sits in a bitmap: its byte, and its bit's mask there.
fn slot_place(slot: u64) -> Option<(usize, u8)> {
  let byte = usize::try_from(slot.checked_div(SLOT_BITS)?).ok()?;
  let shift = u32::try_from(slot.checked_rem(SLOT_BITS)?).ok()?;
  Some((byte, 1_u8.checked_shl(shift)?))
}

/// Marks child slot `slot` in `bitmap`.
fn set_bit(bitmap: &mut [u8], slot: u64) -> Option<()> {
  let (byte, mask) = slot_place(slot)?;
  *bitmap.get_mut(byte)? |= mask;
  Some(())
}

/// Whether `bitmap` marks child slot `slot`.
fn bit(bitmap: &[u8], slot: u64) -> Option<bool> {
  let (byte, mask) = slot_place(slot)?;
  Some(bitmap.get(byte)? & mask != 0)
}

/// Whether the tree rooted at `root` of `shape` contains `position`, descending iteratively with
/// zero heap allocations; `None` for a malformed node.
fn tree_contains(
  store: &ContentStore,
  mut id: ContentId,
  shape: Shape,
  position: u64,
) -> Option<bool> {
  let mut start = 0_u64;
  let mut expected: Option<u32> = None;
  loop {
    let node = store.derived(&id)?;
    match node.payload().split_first()? {
      (&tag @ (LEAF_RUN | LEAF_ARRAY | LEAF_BITMAP), payload) => {
        if expected.is_some_and(|level| level != 0) || node.names().next().is_some() {
          return None;
        }
        let rel = position.checked_sub(start)?;
        return if rel >= shape.block {
          Some(false)
        } else {
          leaf_contains(tag, payload, shape.block, rel)
        };
      }
      (&INNER, rest) => match inner_child(rest, node.names(), shape, expected, position, start)? {
        Some((next_id, next_start, below)) => {
          id = next_id;
          start = next_start;
          expected = Some(below);
        }
        None => return Some(false),
      },
      _ => return None,
    }
  }
}

/// Descends one inner node toward `position`, returning `Ok(Some((child, child_start, below)))` when
/// the child slot is marked, `Ok(None)` when `position` falls outside the marked slots, or `None`
/// when the node is malformed.
fn inner_child(
  rest: &[u8],
  mut names: impl Iterator<Item = ContentId>,
  shape: Shape,
  expected: Option<u32>,
  position: u64,
  start: u64,
) -> Option<Option<(ContentId, u64, u32)>> {
  let (&level_byte, bitmap) = rest.split_first()?;
  let level = u32::from(level_byte);
  if expected.is_some_and(|want| want != level) || bitmap.len() != shape.bitmap_len()? {
    return None;
  }
  let below = level.checked_sub(1)?;
  let span = shape.span(below)?;
  let slot = position.checked_sub(start)?.checked_div(span)?;
  if slot >= shape.fanout || !bit(bitmap, slot)? {
    return Some(None);
  }
  let child_index = rank_below(bitmap, slot)?;
  let child = names.nth(child_index)?;
  let next_start = start.checked_add(slot.checked_mul(span)?)?;
  Some(Some((child, next_start, below)))
}

/// Number of marked slots strictly below `slot` in `bitmap`. Uses a single-instruction `u64`
/// `count_ones` fast path when the bitmap fits in one machine word (the production `F = 64` shape).
fn rank_below(bitmap: &[u8], slot: u64) -> Option<usize> {
  if let Ok(word_bytes) = <[u8; size_of::<u64>()]>::try_from(bitmap) {
    let shift = u32::try_from(slot).ok()?;
    let mask = 1_u64.checked_shl(shift)?.wrapping_sub(1);
    return Some((u64::from_le_bytes(word_bytes) & mask).count_ones() as usize);
  }
  let (byte, mask) = slot_place(slot)?;
  let before = bitmap.get(..byte)?.iter().fold(0_usize, |acc, b| {
    acc.saturating_add(b.count_ones() as usize)
  });
  let lower_mask = mask.saturating_sub(1);
  let in_byte = (*bitmap.get(byte)? & lower_mask).count_ones() as usize;
  Some(before.saturating_add(in_byte))
}

/// Encodes `runs` relative to `start` as a `LEAF_RUN` payload (`(start: u16, last: u16)` pairs).
fn encode_run_leaf(
  start: u64,
  runs: &[(u64, u64)],
  body_len: usize,
) -> Result<Vec<u8>, ContentRefused> {
  let mut payload = Vec::with_capacity(body_len.saturating_add(1));
  payload.push(LEAF_RUN);
  for &(run_start, run_end) in runs {
    let rel_start = u16::try_from(run_start.checked_sub(start).ok_or_else(exhausted)?)
      .map_err(|_| exhausted())?;
    let rel_last = u16::try_from(
      run_end
        .checked_sub(1)
        .and_then(|last| last.checked_sub(start))
        .ok_or_else(exhausted)?,
    )
    .map_err(|_| exhausted())?;
    payload.extend_from_slice(&rel_start.to_le_bytes());
    payload.extend_from_slice(&rel_last.to_le_bytes());
  }
  Ok(payload)
}

/// Encodes `runs` relative to `start` as a `LEAF_ARRAY` payload (sorted `u16` elements).
fn encode_array_leaf(
  start: u64,
  runs: &[(u64, u64)],
  body_len: usize,
) -> Result<Vec<u8>, ContentRefused> {
  let mut payload = Vec::with_capacity(body_len.saturating_add(1));
  payload.push(LEAF_ARRAY);
  for &(run_start, run_end) in runs {
    let rel_start = run_start.checked_sub(start).ok_or_else(exhausted)?;
    let rel_end = run_end.checked_sub(start).ok_or_else(exhausted)?;
    for rel in rel_start..rel_end {
      let pos = u16::try_from(rel).map_err(|_| exhausted())?;
      payload.extend_from_slice(&pos.to_le_bytes());
    }
  }
  Ok(payload)
}

/// Encodes `runs` relative to `start` as a `LEAF_BITMAP` payload (`bmp_len` bit bytes), filling
/// full bytes directly instead of setting individual bits.
fn encode_bitmap_leaf(
  start: u64,
  runs: &[(u64, u64)],
  bmp_len: usize,
) -> Result<Vec<u8>, ContentRefused> {
  let mut payload = vec![0_u8; bmp_len.saturating_add(1)];
  if let Some(first) = payload.first_mut() {
    *first = LEAF_BITMAP;
  }
  let bits = payload.get_mut(1..).ok_or_else(exhausted)?;
  let max_shift = u8::BITS.saturating_sub(1);
  for &(run_start, run_end) in runs {
    let rel_start = run_start.checked_sub(start).ok_or_else(exhausted)?;
    let rel_last = run_end
      .checked_sub(1)
      .and_then(|last| last.checked_sub(start))
      .ok_or_else(exhausted)?;
    let byte_lo = usize::try_from(rel_start.checked_div(SLOT_BITS).ok_or_else(exhausted)?)
      .map_err(|_| exhausted())?;
    let byte_hi = usize::try_from(rel_last.checked_div(SLOT_BITS).ok_or_else(exhausted)?)
      .map_err(|_| exhausted())?;
    let bit_lo = u32::try_from(rel_start.checked_rem(SLOT_BITS).ok_or_else(exhausted)?)
      .map_err(|_| exhausted())?;
    let bit_hi = u32::try_from(rel_last.checked_rem(SLOT_BITS).ok_or_else(exhausted)?)
      .map_err(|_| exhausted())?;
    let lo_mask = u8::MAX << bit_lo;
    let hi_mask = u8::MAX >> max_shift.saturating_sub(bit_hi);
    if byte_lo == byte_hi {
      *bits.get_mut(byte_lo).ok_or_else(exhausted)? |= lo_mask & hi_mask;
      continue;
    }
    *bits.get_mut(byte_lo).ok_or_else(exhausted)? |= lo_mask;
    if let Some(mid) = bits.get_mut(byte_lo.saturating_add(1)..byte_hi) {
      mid.fill(u8::MAX);
    }
    *bits.get_mut(byte_hi).ok_or_else(exhausted)? |= hi_mask;
  }
  Ok(payload)
}

/// Whether a Roaring leaf (`tag`, `bytes`) of `block` positions contains `rel` (zero allocations).
fn leaf_contains(tag: u8, bytes: &[u8], block: u64, rel: u64) -> Option<bool> {
  match tag {
    LEAF_RUN => run_leaf_contains(bytes, u16::try_from(rel).ok()?),
    LEAF_ARRAY => array_leaf_contains(bytes, u16::try_from(rel).ok()?),
    LEAF_BITMAP => {
      if bytes.len() != bitmap_bytes(block)? {
        return None;
      }
      bit(bytes, rel)
    }
    _ => None,
  }
}

/// Binary search for `rel` in a `LEAF_RUN` payload of `(start: u16, last_inclusive: u16)` pairs.
fn run_leaf_contains(bytes: &[u8], rel: u16) -> Option<bool> {
  let (pairs, left) = bytes.as_chunks::<PAIR_BYTES>();
  if pairs.is_empty() || !left.is_empty() {
    return None;
  }
  let mut lo = 0_usize;
  let mut hi = pairs.len();
  while lo < hi {
    let mid = lo.saturating_add(hi.saturating_sub(lo) / 2);
    let pair = pairs.get(mid)?;
    let (s, e) = pair.split_first_chunk::<ELEM_BYTES>()?;
    let run_start = u16::from_le_bytes(*s);
    let run_last = u16::from_le_bytes(<[u8; ELEM_BYTES]>::try_from(e).ok()?);
    if rel < run_start {
      hi = mid;
    } else if rel > run_last {
      lo = mid.saturating_add(1);
    } else {
      return Some(true);
    }
  }
  Some(false)
}

/// Binary search for `rel` in a `LEAF_ARRAY` payload of sorted `u16` positions.
fn array_leaf_contains(bytes: &[u8], rel: u16) -> Option<bool> {
  let (elems, left) = bytes.as_chunks::<ELEM_BYTES>();
  if elems.is_empty() || !left.is_empty() {
    return None;
  }
  let mut lo = 0_usize;
  let mut hi = elems.len();
  while lo < hi {
    let mid = lo.saturating_add(hi.saturating_sub(lo) / 2);
    let val = u16::from_le_bytes(*elems.get(mid)?);
    if rel < val {
      hi = mid;
    } else if rel > val {
      lo = mid.saturating_add(1);
    } else {
      return Some(true);
    }
  }
  Some(false)
}

/// The set the tree `root` of `shape` holds (module docs); `None` for nodes in any other form, and for a root of
/// another level than the least that covers the set's last block, so a set has one tree. A node met again is read once.
fn read_tree(store: &ContentStore, root: ContentId, shape: Shape) -> Option<Positions> {
  let mut seen = BTreeMap::new();
  let (level, runs) = relative(store, root, shape, &mut seen)?;
  let last = runs.last()?.1.checked_sub(1)?.checked_div(shape.block)?;
  if level != shape.level_of(last) {
    return None;
  }
  Positions::from_runs(runs)
}

/// One of a value's two sets read from its tree a node a unit (the encoding's start, CLAUDE.md §3: `Encoding::fragments`
/// read a version's D(k) whole, and a base pack's start its reached set, each in one call): the nodes still to read,
/// each with the position its slot begins at and the level it must be, the nearest last; and the runs read so far,
/// ascending. A unit reads one node, at most a window of the store's: a leaf's runs, or an inner node's children named.
#[derive(Clone, Debug)]
pub(crate) struct SetReading {
  shape: Shape,
  pending: Vec<(ContentId, u64, Option<u32>)>,
  runs: Vec<(u64, u64)>,
  /// The root's level, once its node is read: what the set's last block must sit under.
  root_level: Option<u32>,
}

impl SetReading {
  /// The reading of value `root`'s set `reached` (else its D(k)): none where the value is not one, or names no such
  /// set (an empty set, read at once).
  pub(crate) fn of(store: &ContentStore, root: &ContentId, reached: bool) -> Option<SetReading> {
    let node = store.derived(root)?;
    let (&VALUE, rest) = node.payload().split_first()? else {
      return None;
    };
    let (&present, rest) = rest.split_first()?;
    let (block, rest) = rest.split_first_chunk::<WORD_BYTES>()?;
    let fanout = <[u8; WORD_BYTES]>::try_from(rest).ok()?;
    let shape = Shape::recorded(u64::from_le_bytes(*block), u64::from_le_bytes(fanout))?;
    if present & !(REACHED | BROUGHT) != 0 {
      return None;
    }
    let mut names = node.names();
    let reached_root = (present & REACHED != 0).then(|| names.next()).flatten();
    let brought_root = (present & BROUGHT != 0).then(|| names.next()).flatten();
    let wanted = if reached { reached_root } else { brought_root };
    Some(SetReading {
      shape,
      pending: wanted.map(|id| (id, 0, None)).into_iter().collect(),
      runs: Vec::new(),
      root_level: None,
    })
  }

  /// One node read: whether the set is read whole, and the runs the node gave. None for a node not of the set's shape.
  pub(crate) fn step(&mut self, store: &ContentStore) -> Option<(bool, usize)> {
    let Some((id, offset, level)) = self.pending.pop() else {
      return Some((true, 0));
    };
    let node = store.derived(&id)?;
    let (read_level, runs) = match node.payload().split_first()? {
      (&tag @ (LEAF_RUN | LEAF_ARRAY | LEAF_BITMAP), payload) => {
        let runs = leaf_runs(
          tag,
          payload,
          self.shape.block,
          node.names().next().is_none(),
        )?;
        (0, runs)
      }
      (&INNER, rest) => {
        let (&inner, bitmap) = rest.split_first()?;
        let inner = u32::from(inner);
        let below = inner.checked_sub(1)?;
        let span = self.shape.span(below)?;
        let slots = marked_slots(bitmap, self.shape)?;
        let names: Vec<ContentId> = node.names().collect();
        if slots.is_empty() || slots.len() != names.len() {
          return None;
        }
        // The nearest child read next: pushed last.
        for (slot, name) in slots.into_iter().zip(names).rev() {
          self.pending.push((
            name,
            offset.checked_add(slot.checked_mul(span)?)?,
            Some(below),
          ));
        }
        (inner, Vec::new())
      }
      _ => return None,
    };
    if level.is_some_and(|level| level != read_level) {
      return None;
    }
    if level.is_none() {
      self.root_level = Some(read_level);
    }
    let given = runs.len();
    append_shifted(&mut self.runs, runs, offset)?;
    Some((self.pending.is_empty(), given))
  }

  /// The set read ([`SetReading::step`] answered whole), its runs as read; none where its root's level is not the one
  /// its last block sits under, as [`read_tree`] refuses one.
  pub(crate) fn finish(self) -> Option<Positions> {
    let Some(root_level) = self.root_level else {
      return Some(Positions::new());
    };
    let last = self
      .runs
      .last()?
      .1
      .checked_sub(1)?
      .checked_div(self.shape.block)?;
    (root_level == self.shape.level_of(last)).then(|| Positions::of_ascending_runs(self.runs))
  }
}

/// A node's level and runs (each relative to the node's first position), read once a node.
type Read = (u32, Vec<(u64, u64)>);

/// A node's [`Read`], from the store, or from `seen` for a leaf or a node of one run read before (a range the set holds
/// whole is the node met most often). A node of more runs is read again where it is met again: what it adds to the
/// answer is as long as reading it, so a reading holds no more than the answer and its leaves.
fn relative(
  store: &ContentStore,
  id: ContentId,
  shape: Shape,
  seen: &mut BTreeMap<ContentId, Read>,
) -> Option<Read> {
  if let Some(read) = seen.get(&id) {
    return Some(read.clone());
  }
  let node = store.derived(&id)?;
  let read = match node.payload().split_first()? {
    (&tag @ (LEAF_RUN | LEAF_ARRAY | LEAF_BITMAP), payload) => (
      0,
      leaf_runs(tag, payload, shape.block, node.names().next().is_none())?,
    ),
    (&INNER, rest) => {
      let (&level, bitmap) = rest.split_first()?;
      let names: Vec<ContentId> = node.names().collect();
      inner_runs(store, (u32::from(level), bitmap, &names), shape, seen)?
    }
    _ => return None,
  };
  if read.0 == 0 || read.1.len() == 1 {
    seen.insert(id, read.clone());
  }
  Some(read)
}

/// A Roaring leaf's runs, validated against `block` and non-emptiness; a leaf names no children.
fn leaf_runs(tag: u8, bytes: &[u8], block: u64, names_nothing: bool) -> Option<Vec<(u64, u64)>> {
  if !names_nothing {
    return None;
  }
  match tag {
    LEAF_RUN => run_leaf_runs(bytes, block),
    LEAF_ARRAY => array_leaf_runs(bytes, block),
    LEAF_BITMAP => bitmap_leaf_runs(bytes, block),
    _ => None,
  }
}

/// Decodes and validates a `LEAF_RUN` payload (`(start: u16, last_inclusive: u16)` pairs).
fn run_leaf_runs(bytes: &[u8], block: u64) -> Option<Vec<(u64, u64)>> {
  let (pairs, left) = bytes.as_chunks::<PAIR_BYTES>();
  if pairs.is_empty() || !left.is_empty() {
    return None;
  }
  let mut runs: Vec<(u64, u64)> = Vec::with_capacity(pairs.len());
  for pair in pairs {
    let (s, e) = pair.split_first_chunk::<ELEM_BYTES>()?;
    let start = u64::from(u16::from_le_bytes(*s));
    let end =
      u64::from(u16::from_le_bytes(<[u8; ELEM_BYTES]>::try_from(e).ok()?)).checked_add(1)?;
    let after = runs.last().is_none_or(|(_, previous)| start > *previous);
    if start >= end || end > block || !after {
      return None;
    }
    runs.push((start, end));
  }
  Some(runs)
}

/// Decodes and validates a `LEAF_ARRAY` payload (strictly ascending `u16` elements), coalescing
/// contiguous positions into runs.
fn array_leaf_runs(bytes: &[u8], block: u64) -> Option<Vec<(u64, u64)>> {
  let (elems, left) = bytes.as_chunks::<ELEM_BYTES>();
  if elems.is_empty() || !left.is_empty() {
    return None;
  }
  let mut runs: Vec<(u64, u64)> = Vec::new();
  let mut previous: Option<u64> = None;
  for raw in elems {
    let pos = u64::from(u16::from_le_bytes(*raw));
    if pos >= block || previous.is_some_and(|prev| pos <= prev) {
      return None;
    }
    previous = Some(pos);
    let end = pos.checked_add(1)?;
    match runs.last_mut() {
      Some(last) if last.1 == pos => last.1 = end,
      _ => runs.push((pos, end)),
    }
  }
  Some(runs)
}

/// Checks that `bytes` has exact length for `block` bits with zero padding bits past `block`.
fn check_bitmap_padding(bytes: &[u8], block: u64) -> Option<()> {
  if bytes.len() != bitmap_bytes(block)? {
    return None;
  }
  let rem = block.checked_rem(SLOT_BITS)?;
  if rem != 0
    && let Some(&last) = bytes.last()
    && (last & !((1_u8.checked_shl(u32::try_from(rem).ok()?)?).wrapping_sub(1))) != 0
  {
    return None;
  }
  Some(())
}

/// Appends set-bit runs of one 8-byte little-endian word at bit offset `base`.
fn append_bitmap_chunk(
  runs: &mut Vec<(u64, u64)>,
  base: u64,
  chunk: [u8; WORD_BYTES],
) -> Option<()> {
  let word = u64::from_le_bytes(chunk);
  if word == 0 {
    return Some(());
  }
  if word == u64::MAX {
    append_run(runs, base, base.checked_add(u64::from(u64::BITS))?);
    return Some(());
  }
  append_word_runs(runs, base, word)
}

/// Decodes and validates a `LEAF_BITMAP` payload (`block.div_ceil(8)` bytes, non-empty, zero
/// padding bits at or past `block`), scanning whole `u64` words at a time.
fn bitmap_leaf_runs(bytes: &[u8], block: u64) -> Option<Vec<(u64, u64)>> {
  check_bitmap_padding(bytes, block)?;
  let mut runs: Vec<(u64, u64)> = Vec::new();
  let (chunks, tail) = bytes.as_chunks::<WORD_BYTES>();
  let word_bits = u64::from(u64::BITS);
  for (chunk_idx, &chunk) in chunks.iter().enumerate() {
    let base = u64::try_from(chunk_idx).ok()?.checked_mul(word_bits)?;
    append_bitmap_chunk(&mut runs, base, chunk)?;
  }
  let tail_base = u64::try_from(chunks.len()).ok()?.checked_mul(word_bits)?;
  for (offset, &byte) in tail.iter().enumerate() {
    if byte != 0 {
      let base = tail_base.checked_add(u64::try_from(offset).ok()?.checked_mul(SLOT_BITS)?)?;
      append_word_runs(&mut runs, base, u64::from(byte))?;
    }
  }
  (!runs.is_empty()).then_some(runs)
}

/// Appends `[start, end)` to `runs`, coalescing with the previous run when adjacent.
fn append_run(runs: &mut Vec<(u64, u64)>, start: u64, end: u64) {
  match runs.last_mut() {
    Some(last) if last.1 == start => last.1 = end,
    _ => runs.push((start, end)),
  }
}

/// Appends the set-bit runs of `word` at bit offset `base` to `runs`, joining adjacent runs.
fn append_word_runs(runs: &mut Vec<(u64, u64)>, base: u64, mut word: u64) -> Option<()> {
  while word != 0 {
    let tz = u64::from(word.trailing_zeros());
    let shifted = word >> tz;
    let ones = u64::from((!shifted).trailing_zeros());
    let start = base.checked_add(tz)?;
    let end = start.checked_add(ones)?;
    append_run(runs, start, end);
    let advance = u32::try_from(tz.saturating_add(ones)).ok()?;
    word = shifted
      .checked_shr(u32::try_from(ones).ok()?)
      .unwrap_or(0)
      .checked_shl(advance)
      .unwrap_or(0);
  }
  Some(())
}

/// An inner node's runs: each child's, of the level below, shifted to its slot, a run met at a slot's bound joined; the
/// node names one child for each slot its bitmap marks, and at least one.
fn inner_runs(
  store: &ContentStore,
  (level, bitmap, names): (u32, &[u8], &[ContentId]),
  shape: Shape,
  seen: &mut BTreeMap<ContentId, Read>,
) -> Option<Read> {
  let below = level.checked_sub(1)?;
  let span = shape.span(below)?;
  let slots = marked_slots(bitmap, shape)?;
  if slots.is_empty() || slots.len() != names.len() {
    return None;
  }
  let mut runs: Vec<(u64, u64)> = Vec::new();
  for (slot, name) in slots.into_iter().zip(names) {
    let (child_level, child) = relative(store, *name, shape, seen)?;
    if child_level != below {
      return None;
    }
    append_shifted(&mut runs, child, slot.checked_mul(span)?)?;
  }
  Some((level, runs))
}

/// The child slots `bitmap` marks, ascending; `None` for a bitmap of another length than `shape`'s, or one marking a
/// slot past its fanout.
fn marked_slots(bitmap: &[u8], shape: Shape) -> Option<Vec<u64>> {
  if bitmap.len() != shape.bitmap_len()? {
    return None;
  }
  let slots = u64::try_from(bitmap.len()).ok()?.checked_mul(SLOT_BITS)?;
  let mut marked = Vec::new();
  for slot in 0..slots {
    if bit(bitmap, slot)? {
      if slot >= shape.fanout {
        return None;
      }
      marked.push(slot);
    }
  }
  Some(marked)
}

/// Appends a child's runs to `runs`, each moved `offset` positions on, a run that starts where the last ends joined to
/// it (a run the writer cut at a child's bound).
fn append_shifted(runs: &mut Vec<(u64, u64)>, child: Vec<(u64, u64)>, offset: u64) -> Option<()> {
  for (start, end) in child {
    let (start, end) = (start.checked_add(offset)?, end.checked_add(offset)?);
    match runs.last_mut() {
      Some(last) if last.1 == start => last.1 = end,
      _ => runs.push((start, end)),
    }
  }
  Some(())
}

/// The type (module docs), declared over the store's window, eager or lazy by its owner.
#[derive(Clone, Debug)]
pub struct ReachSets {
  name: Vec<u8>,
  window: usize,
  mode: Mode,
}

impl ReachSets {
  /// The type whose trees are shaped by `window`, the store's (the window is part of its name, since the shape is),
  /// computed by `mode`.
  pub fn declare(window: usize, mode: Mode) -> ReachSets {
    let mut name = TYPE_NAME.to_vec();
    name.extend_from_slice(&u64::try_from(window).unwrap_or(u64::MAX).to_be_bytes());
    ReachSets { name, window, mode }
  }
}

impl Graph for Repository {
  type Version = (u64, u64);

  fn parents(&self, (green, version): (u64, u64)) -> Option<Vec<(u64, u64)>> {
    let (record, before) = self.reach_record(green, version)?;
    Some(parents_of((green, version), record, before))
  }

  fn name(&self, (green, version): (u64, u64), out: &mut Vec<u8>) {
    out.extend_from_slice(&green.to_be_bytes());
    out.extend_from_slice(&version.to_be_bytes());
  }
}

/// A version's parents in the type's history (module docs): version `k - 1` when `before` (it had a head) and the
/// version's set follows from it, then the version its set was remade from. A delete has none.
fn parents_of((green, version): (u64, u64), record: &Version, before: bool) -> Vec<(u64, u64)> {
  let previous = version
    .checked_sub(1)
    .filter(|_| before)
    .map(|previous| (green, previous));
  match (record.followed, record.head) {
    (Followed::Emptied, _) | (_, None) => Vec::new(),
    (Followed::Grown, Some(_)) => previous.into_iter().collect(),
    (Followed::Remade { base }, Some(_)) => {
      let base = base.and_then(|(green, at)| Some((green, u64::try_from(at).ok()?)));
      previous.into_iter().chain(base).collect()
    }
  }
}

impl DerivedType for ReachSets {
  type Source = Repository;
  type Refused = ReachRefused;

  fn name(&self) -> &[u8] {
    &self.name
  }

  fn mode(&self) -> Mode {
    self.mode
  }

  fn derive(
    &mut self,
    repository: &Repository,
    store: &mut ContentStore,
    (green, version): (u64, u64),
    parents: &[ContentId],
  ) -> Result<ContentId, ReachRefused> {
    let (record, before) = repository
      .reach_record(green, version)
      .ok_or(ReachRefused::NoVersion { green, version })?;
    let mut values = Vec::with_capacity(parents.len());
    for root in parents {
      values.push(Sets::read(store, root).ok_or(ReachRefused::Malformed { node: *root })?);
    }
    let sets = repository.follow(store, (green, version), (record, before), &values)?;
    let shape = shape_of(self.window).map_err(ReachRefused::Content)?;
    sets.put(store, shape).map_err(ReachRefused::Content)
  }
}

impl Repository {
  /// Version `version` of `green`, and whether the version before it had a head.
  pub(super) fn reach_record(&self, green: u64, version: u64) -> Option<(&Version, bool)> {
    let chain = self.chains.get(&green)?;
    let at = usize::try_from(version).ok()?;
    let record = chain.versions.get(at)?;
    let before = at
      .checked_sub(1)
      .and_then(|previous| chain.versions.get(previous))
      .is_some_and(|previous| previous.head.is_some());
    Some((record, before))
  }

  /// A version's sets from its record and its parents' values, in its parents' order (module docs).
  fn follow(
    &self,
    store: &ContentStore,
    (green, version): (u64, u64),
    (record, before): (&Version, bool),
    values: &[Sets],
  ) -> Result<Sets, ReachRefused> {
    let wrong = ReachRefused::Parents { green, version };
    let head = match (record.followed, record.head) {
      (Followed::Emptied, _) | (_, None) => {
        return if values.is_empty() {
          Ok(Sets::default())
        } else {
          Err(wrong)
        };
      }
      (_, Some(position)) => self
        .id_at(store, position)
        .ok_or(ReachRefused::NoVersion { green, version })?,
    };
    let mut values = values.iter();
    let previous = if before {
      Some(values.next().ok_or(wrong)?)
    } else {
      None
    };
    let sets = match record.followed {
      Followed::Grown => {
        let previous = previous.ok_or(wrong)?;
        let brought = self.reach_walk(store, head, &previous.reached)?;
        Sets {
          reached: previous.reached.union(&brought),
          brought,
        }
      }
      Followed::Remade { base } => {
        let made_at = base.is_some();
        let base = match base {
          Some((green, at)) => {
            let reached = values.next().ok_or(wrong)?.reached.clone();
            self.base_set(store, ((green, at), record.head), reached)
          }
          None => Positions::new(),
        };
        let walk = self.reach_walk(store, head, &base)?;
        let reached = base.union(&walk);
        // A-850: a first version made at a base brings what it reaches beyond that base, its own walk.
        let brought = match previous {
          Some(previous) => self.reach_walk(store, head, &previous.reached)?,
          None if made_at => walk,
          None => reached.clone(),
        };
        Sets { reached, brought }
      }
      Followed::Emptied => Sets::default(),
    };
    if values.next().is_some() {
      return Err(wrong);
    }
    Ok(sets)
  }

  /// What the committed index reaches from `head`, stopping at every position `stop` holds: the admission's own walk,
  /// over a push that holds nothing.
  fn reach_walk(
    &self,
    store: &ContentStore,
    head: ObjectId,
    stop: &Positions,
  ) -> Result<Positions, ReachRefused> {
    let members = self
      .walk(store, &Push::new(self.format), head, stop)
      .map_err(ReachRefused::Store)?;
    if let Some(id) = members.new.first() {
      return Err(ReachRefused::Unindexed { id: *id });
    }
    Ok(members.indexed)
  }

  /// `green`'s newest version and its value of [`ReachSets`]: the very value the store serves the version's sets from,
  /// put as it committed with the sets its admission computed, held once more by the caller: what the owner keeps under
  /// (type, version) as it commits, with no second walk (module docs). None for a version admitted with no walk, whose
  /// sets its first reader derives (A-614 amended, `super::deriving`).
  pub fn reach_value(
    &self,
    store: &mut ContentStore,
    green: u64,
  ) -> Result<Option<(u64, ContentId)>, StoreRefused> {
    let chain = self
      .chains
      .get(&green)
      .ok_or(StoreRefused::NoVersion { green, version: 0 })?;
    let newest = chain
      .versions
      .last()
      .ok_or(StoreRefused::NoVersion { green, version: 0 })?;
    let Some(value) = newest.value else {
      return Ok(None);
    };
    store.hold(&value)?;
    let version = u64::try_from(chain.versions.len().saturating_sub(1)).unwrap_or(u64::MAX);
    Ok(Some((version, value)))
  }
}
