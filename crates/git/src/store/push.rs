//! A push's objects before its verdict (A-614; §4.17.2 "A push", items 2 and 3; §4.17.1 "Objects" items 4 and 5): each
//! named once by git's rule, checked against an id its source claims, and held as content by the push alone, so a
//! refused or abandoned push leaves nothing behind. A commit is read as it arrives for its tree, its parents and its
//! committer's date; its generation number waits for the push to be sealed ([`crate::store::Repository::seal`]), since
//! a pack sends a commit before its parents as often as after.
//!
//! **Read in place while judged** (main's ruling B, part 2; Ada's storage ruling of 2026-11-20: changes live in RAM;
//! main's order of 2026-11-26, C3: content once on arrival). A push whose objects arrive as a pack puts the pack in the
//! content store as the client sends it, a piece at a time as one content ([`Push::extend_pack`], the store's
//! `Writing`), never a buffer of its own that grows with the push, and keeps each object as where its entry begins
//! ([`Push::admit_placed`]), never inflated beside it: git/git's v1.5.0 pack is 9.4 MiB, its objects 304.6 MiB
//! inflated. An object is read from the pack where it lies ([`Push::bytes`], `store::packed::read`, the put's windows
//! until it is finished, then the stored pack's), a chain resolved from the objects read lately
//! ([`super::packed::Recent`], its budget widened within what the push's admission grants, [`Push::widen_reading`]). A
//! push's staging finishes the put ([`Push::finish_pack`]), and each object's row names where it lies there (A-722's
//! record v4, rows by pack place): what lands is the pack, never its objects inflated. A push refused or abandoned
//! before then gives the put back, and nothing is named.

use std::borrow::Cow;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::convert::Infallible;

use slates_vcs::content::{WindowDigest, WindowWork};
use slates_vcs::{
  AdmitRefused, Admitted, ContentId, ContentRefused, ContentStore, Index, Naming, Quarantine,
};

use crate::Admission;
use crate::object_name::{Kind, ObjectFormat, ObjectId};
use crate::objects::Ident;
use crate::objects::commit::Commit;
use crate::receive::works::Names;

use super::hook_view::Quantum;
use super::naming::{NameRefused, kind_of};
use super::packed::{self, Base, Bases, InPack, PackSource, PackedRefused, Scratch};
use super::repository::{ObjectIdBuildHasher, PositionMap};

/// Derived: Knuth's 64-bit golden-ratio multiplier (odd, invertible mod 2^64) for fast keyed
/// hashing of pack byte offsets without SipHash overhead.
const OFFSET_HASH_MIX: u64 = 0x9e37_79b9_7f4a_7c15;

/// Per-map seeded zero-SipHash hasher for pack byte offsets (`u64`), resisting HashDoS collision
/// attacks while avoiding full SipHash overhead.
struct OffsetHasher {
  state: u64,
  seed: u64,
}

impl std::hash::Hasher for OffsetHasher {
  #[inline]
  fn write(&mut self, bytes: &[u8]) {
    let word = bytes
      .first_chunk::<{ core::mem::size_of::<u64>() }>()
      .map_or(0_u64, |head| u64::from_le_bytes(*head));
    self.state = (self.state ^ word).wrapping_mul(OFFSET_HASH_MIX);
  }

  #[inline]
  fn write_u64(&mut self, value: u64) {
    self.state = (self.state ^ value).wrapping_mul(OFFSET_HASH_MIX);
  }

  #[inline]
  fn finish(&self) -> u64 {
    let wide = u128::from(self.state ^ self.seed).wrapping_mul(u128::from(OFFSET_HASH_MIX));
    let lo = u64::try_from(wide & u128::from(u64::MAX)).unwrap_or(0);
    let hi = u64::try_from(wide >> u64::BITS).unwrap_or(0);
    lo ^ hi
  }
}

/// Per-map randomly seeded [`std::hash::BuildHasher`] for [`OffsetHasher`].
#[derive(Clone, Copy, Debug)]
struct OffsetBuildHasher {
  seed: u64,
}

impl OffsetBuildHasher {
  /// Creates a build hasher with a fresh per-map random seed derived from
  /// [`std::collections::hash_map::RandomState`].
  fn new() -> Self {
    let seed =
      std::hash::BuildHasher::hash_one(&std::collections::hash_map::RandomState::new(), 0_u64);
    Self { seed }
  }
}

impl Default for OffsetBuildHasher {
  fn default() -> Self {
    Self::new()
  }
}

impl std::hash::BuildHasher for OffsetBuildHasher {
  type Hasher = OffsetHasher;

  #[inline]
  fn build_hasher(&self) -> OffsetHasher {
    OffsetHasher {
      state: self.seed,
      seed: self.seed,
    }
  }
}

/// Append-only pack entry offset directory: stores `(offset, ObjectId)` in arrival order so
/// `Placed::delta_back` can address delta bases by stable `u32` array index in O(1) without
/// `BTreeMap` descents during [`Push::decode_entry`], backed by an O(1) offset hash table.
#[derive(Debug)]
struct PackEntries {
  ordered: Vec<(u64, ObjectId)>,
  by_offset: HashMap<u64, u32, OffsetBuildHasher>,
  sorted_offsets: bool,
  /// Lazily sorted copy of recorded offsets built only if [`Self::next_offset_after`] is queried
  /// on an out-of-order fallback pack (`EntryTag::Fallback`); stays unallocated on live pushes.
  sorted_fallback: RefCell<Vec<u64>>,
}

impl Default for PackEntries {
  fn default() -> Self {
    Self {
      ordered: Vec::new(),
      by_offset: HashMap::with_hasher(OffsetBuildHasher::new()),
      sorted_offsets: true,
      sorted_fallback: RefCell::new(Vec::new()),
    }
  }
}

impl PackEntries {
  /// Inserts or updates `(offset, id)` in O(1) amortized while preserving stable `u32` indices.
  fn insert(&mut self, offset: u64, id: ObjectId) {
    if let Some(&idx) = self.by_offset.get(&offset) {
      if let Some(slot) = usize::try_from(idx)
        .ok()
        .and_then(|index| self.ordered.get_mut(index))
      {
        slot.1 = id;
      }
      return;
    }
    if let Some(&(last_offset, _)) = self.ordered.last()
      && offset <= last_offset
    {
      self.sorted_offsets = false;
    }
    self.sorted_fallback.get_mut().clear();
    let idx = self.ordered.len();
    self.ordered.push((offset, id));
    if let Ok(short) = u32::try_from(idx) {
      self.by_offset.insert(offset, short);
    }
  }

  /// Returns the stable `u32` index for `offset` in O(1).
  fn index_of(&self, offset: u64) -> Option<u32> {
    self.by_offset.get(&offset).copied()
  }

  /// Returns the object id at stable array index `index` in O(1) without hashing or tree search.
  fn id_at(&self, index: u32) -> Option<ObjectId> {
    let idx = usize::try_from(index).ok()?;
    self.ordered.get(idx).map(|(_, id)| *id)
  }

  /// Looks up the object id at `offset` in O(1).
  fn get(&self, offset: u64) -> Option<&ObjectId> {
    let idx = usize::try_from(*self.by_offset.get(&offset)?).ok()?;
    self.ordered.get(idx).map(|(_, id)| id)
  }

  /// Returns the smallest recorded entry offset strictly greater than `offset` (used only on the
  /// `EntryTag::Fallback` span path when precomputed unpack metadata is absent; O(log N) via
  /// `ordered` when sorted, or via lazily sorted `sorted_fallback` when out-of-order).
  fn next_offset_after(&self, offset: u64) -> Option<u64> {
    if self.sorted_offsets {
      let at = self.ordered.partition_point(|&(off, _)| off <= offset);
      return self.ordered.get(at).map(|&(off, _)| off);
    }
    if let Ok(mut sorted) = self.sorted_fallback.try_borrow_mut() {
      if sorted.len() != self.ordered.len() {
        sorted.clear();
        sorted.extend(self.ordered.iter().map(|&(off, _)| off));
        sorted.sort_unstable();
      }
      let at = sorted.partition_point(|&off| off <= offset);
      return sorted.get(at).copied();
    }
    self
      .ordered
      .iter()
      .filter(|&&(off, _)| off > offset)
      .map(|&(off, _)| off)
      .min()
  }

  /// Number of recorded pack entries.
  fn len(&self) -> usize {
    self.ordered.len()
  }

  /// Moves the flat entry vector out for incremental [`Shedding`] and drops the offset index.
  fn into_vec(self) -> Vec<(u64, ObjectId)> {
    self.ordered
  }
}

/// Derived: one bucket a value of an id's first byte, which its hash spreads evenly over them.
pub(super) const RADIX_BUCKETS: usize = 1 << u8::BITS;

/// An object of a push's pack as it is sorted: its id, where its entry begins, and its place among the objects as they
/// came. Compared whole, two entries of one id would fall in the order of their offsets.
type Keyed = (ObjectId, u64, u32);

/// A push's pack's objects being put in the order of their ids: scattered by their ids' first byte, then each bucket
/// sorted by itself, so the work is cut at any object and any bucket, and buckets are sorted anywhere
/// ([`crate::store::Staging`]). The order is the ids' own, whatever the order the objects came in.
#[derive(Debug)]
pub(super) struct RadixOrder {
  /// The objects scattered so far, by first byte.
  buckets: Vec<Vec<Keyed>>,
  /// The next object to scatter.
  scattered: usize,
}

impl RadixOrder {
  /// An order of no object yet.
  fn new() -> RadixOrder {
    RadixOrder {
      buckets: vec![Vec::new(); RADIX_BUCKETS],
      scattered: 0,
    }
  }

  /// Scatters up to `most` more of `items`, and how many it scattered.
  fn scatter(&mut self, items: &[(ObjectId, Placed)], most: usize) -> usize {
    let rest = items.get(self.scattered..).unwrap_or_default();
    let mut taken = 0_usize;
    for (at, (id, placed)) in (self.scattered..).zip(rest).take(most) {
      let first = id.as_bytes().first().copied().map_or(0, usize::from);
      if let (Some(bucket), Ok(place)) = (self.buckets.get_mut(first), u32::try_from(at)) {
        bucket.push((*id, placed.offset, place));
      }
      taken = taken.saturating_add(1);
    }
    self.scattered = self.scattered.saturating_add(taken);
    taken
  }

  /// Takes the next buckets, in order, until they hold `least` objects or none is left; none once every one is taken.
  pub(super) fn next_buckets(&mut self, least: usize) -> Option<Vec<Vec<Keyed>>> {
    let mut held = 0_usize;
    let cut = self
      .buckets
      .iter()
      .position(|bucket| {
        held = held.saturating_add(bucket.len());
        held >= least
      })
      .map_or(self.buckets.len(), |at| at.saturating_add(1));
    if held == 0 {
      return None;
    }
    let rest = self.buckets.split_off(cut);
    Some(core::mem::replace(&mut self.buckets, rest))
  }
}

/// The places of `buckets`' objects in the order of their ids, the buckets in order themselves.
pub(super) fn sorted_places(buckets: Vec<Vec<Keyed>>) -> Vec<u32> {
  let mut places = Vec::with_capacity(buckets.iter().map(Vec::len).sum());
  for mut bucket in buckets {
    bucket.sort_unstable();
    places.extend(bucket.into_iter().map(|(_, _, place)| place));
  }
  places
}

/// The objects of a push's pack by name: kept as they come, one after another, found by id through a seeded hash, and
/// read in the ids' order through places sorted once for all of them. A pack's objects come in no order of their ids, so
/// a tree kept in that order paid a descent and a split an object while the push was read, and its readers a descent
/// an object after.
#[derive(Debug, Default)]
struct PlacedObjects {
  /// The objects as they came.
  items: Vec<(ObjectId, Placed)>,
  /// Each id's place in `items`.
  places: HashMap<ObjectId, u32, ObjectIdBuildHasher>,
  /// The places in the order of the ids: made at the first read in that order since an object came, or by the push's
  /// staging ([`Push::set_placed_order`]).
  order: OnceCell<Vec<u32>>,
}

impl PlacedObjects {
  /// The object `id` names.
  fn get(&self, id: &ObjectId) -> Option<&Placed> {
    self.at(*self.places.get(id)?).map(|(_, placed)| placed)
  }

  /// The object at `place`.
  fn at(&self, place: u32) -> Option<&(ObjectId, Placed)> {
    self.items.get(usize::try_from(place).ok()?)
  }

  /// Whether it holds `id`.
  fn contains_key(&self, id: &ObjectId) -> bool {
    self.places.contains_key(id)
  }

  /// Keeps `placed` under `id`, which it does not hold: none past the places a pack's own count of its entries has.
  fn insert(&mut self, id: ObjectId, placed: Placed) -> Option<()> {
    let place = u32::try_from(self.items.len()).ok()?;
    self.order.take();
    self.places.insert(id, place);
    self.items.push((id, placed));
    Some(())
  }

  /// The objects held.
  fn len(&self) -> usize {
    self.items.len()
  }

  /// Whether it holds none.
  fn is_empty(&self) -> bool {
    self.items.is_empty()
  }

  /// The places in the order of the ids.
  fn order(&self) -> &[u32] {
    self.order.get_or_init(|| {
      if self.items.len() > RADIX_BUCKETS {
        let mut order = RadixOrder::new();
        order.scatter(&self.items, usize::MAX);
        return sorted_places(order.buckets);
      }
      // Fewer objects than buckets are sorted whole: a push is read in order at every landing of its refs, emptied by
      // the first, and making the buckets cost each one more than the rest of its commit.
      let keyed = (0_u32..).zip(&self.items);
      sorted_places(vec![
        keyed
          .map(|(place, (id, placed))| (*id, placed.offset, place))
          .collect(),
      ])
    })
  }

  /// The objects whose ids come after `after` (every one for none), in the order of the ids.
  fn after(&self, after: Option<&ObjectId>) -> impl Iterator<Item = &(ObjectId, Placed)> + '_ {
    let order = self.order();
    let from = after.map_or(0, |after| {
      order.partition_point(|&place| self.at(place).is_some_and(|(id, _)| id <= after))
    });
    order
      .get(from..)
      .unwrap_or_default()
      .iter()
      .filter_map(|&place| self.at(place))
  }

  /// The ids held, in their order.
  fn keys(&self) -> impl Iterator<Item = &ObjectId> + '_ {
    self.after(None).map(|(id, _)| id)
  }
}

#[cfg(test)]
std::thread_local! {
  /// Tests only (A-864's hostile red): the next entry's kept CRC32 made to disagree with its raw bytes by one bit, as a
  /// bit flipped in its stored bytes would, taken once.
  pub(crate) static MISKEEP_NEXT_CRC: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The identity the push's own pack is read under ([`PackSource`] for [`Push`]): it is held by the push, not the content
/// store, so no store identity names it.
const OWN_PACK: ContentId = ContentId([0; 32]);

/// Format: 12-byte Git packfile header (`"PACK"`, 4-byte version, 4-byte object count).
const PACK_HEADER_LEN: usize = 12;

/// Format: byte offset of the big-endian `u32` entry count within a Git packfile header.
const PACK_COUNT_OFFSET: usize = 8;

/// Format: byte width of the big-endian `u32` entry count within a Git packfile header.
const PACK_COUNT_LEN: usize = core::mem::size_of::<u32>();

/// Derived: bit width of each word in a compact 1-bit-per-object reachability bitset.
const BITSET_WORD_BITS: usize = u64::BITS as usize;

/// Format: static fail-closed [`PushReachability::HasUnreachable`] returned by
/// [`Push::reachability`] before reachability has been explicitly proven or finalized on seal.
const HAS_UNREACHABLE: PushReachability = PushReachability::HasUnreachable;

/// Immutable facts of a landed Git packfile needed to decide whether its raw bytes can be streamed
/// verbatim without re-packing (R1/R4).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PackMeta {
  /// Total byte length of the stored packfile (header + entries + trailer).
  pub len: u64,
  /// Entry count declared in the packfile's 12-byte header.
  pub entry_count: u64,
  /// Whether any entry in the packfile resolved a `REF_DELTA` against an external base outside the
  /// packfile (thin pack).
  pub has_external_ref_deltas: bool,
}

/// Metadata kept per placed object entry in a [`Push`]'s packfile (A-864, `rows::PackedRow`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PackEntry {
  /// Raw byte length of the entry, up to the next entry or the packfile's trailer.
  pub(crate) raw_len: u64,
  /// CRC32 of those raw packfile bytes.
  pub(crate) crc: u32,
  /// For a delta entry, the base object id (resolved by offset for `OFS_DELTA`, or by name for
  /// `REF_DELTA`).
  pub(crate) base: Option<ObjectId>,
  /// Whether the entry is a `REF_DELTA` whose base object lies outside the push's packfile.
  pub(crate) external_ref: bool,
}

/// Exact DAG zero-indegree reachability summary of the new objects carried by a [`Push`].
///
/// Because Git objects form a finite cryptographic DAG (SHA-1DC / SHA-256), every new object in a
/// push is reachable from a set of committed ref tips `T` if and only if every zero-indegree new
/// object belongs to `T`. Defaults to [`PushReachability::HasUnreachable`] so any unverified push
/// fails closed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PushReachability {
  /// Every new object in the push is reachable from `roots` (the zero-indegree new objects).
  Roots(Vec<ObjectId>),
  /// At least one new object is unreachable from the push's target tips, or reachability was not
  /// proven.
  #[default]
  HasUnreachable,
}

/// Marks bit `index` in a compact `u64` bitset.
fn mark_bit(bits: &mut [u64], index: usize) {
  let word = index / BITSET_WORD_BITS;
  let bit = index % BITSET_WORD_BITS;
  if let Some(slot) = bits.get_mut(word) {
    *slot |= 1_u64 << bit;
  }
}

/// Returns whether bit `index` is set in a compact `u64` bitset.
fn is_bit_set(bits: &[u64], index: usize) -> bool {
  let word = index / BITSET_WORD_BITS;
  let bit = index % BITSET_WORD_BITS;
  bits
    .get(word)
    .is_some_and(|slot| (*slot & (1_u64 << bit)) != 0)
}

/// Stepped 1-bit-per-object zero-indegree reachability scan over a [`Push`]'s newly placed objects
/// for deterministic replay recovery (`GitReplay::Stage::Reachability`), reading one tree per unit.
#[derive(Debug)]
pub struct PushReachabilityScan {
  /// Sorted ids of all new objects placed in the push.
  ids: Vec<ObjectId>,
  /// Compact 1-bit-per-object bitset marking every object in `ids` referenced by another object in
  /// the push.
  referenced: Vec<u64>,
  /// Tree object ids remaining to scan from the push's pack, one per unit.
  trees: Vec<ObjectId>,
  /// Next index in `trees`.
  next_tree: usize,
  /// Maximum bytes that may be allocated for the resulting `roots` list.
  room: u64,
  /// Set when reading or parsing any tree fails, forcing a fail-closed `HasUnreachable` result.
  failed: bool,
}

impl PushReachabilityScan {
  /// Marks `target` as referenced if it belongs to `self.ids`.
  fn mark_target(&mut self, target: &ObjectId) {
    if let Ok(index) = self.ids.binary_search(target) {
      mark_bit(&mut self.referenced, index);
    }
  }

  /// Advances the scan by one tree object, returning `Some(reachability)` once every tree has been
  /// scanned (or immediately on failure).
  pub fn step(
    &mut self,
    push: &Push,
    store: &ContentStore,
    outside: &dyn Bases,
  ) -> Option<PushReachability> {
    if self.failed {
      return Some(PushReachability::HasUnreachable);
    }
    let Some(tree_id) = self.trees.get(self.next_tree).copied() else {
      return Some(self.finish());
    };
    self.next_tree = self.next_tree.saturating_add(1);
    let Some(Ok(bytes)) = push.bytes(store, outside, &tree_id) else {
      self.failed = true;
      return Some(PushReachability::HasUnreachable);
    };
    if !mark_tree_object_edges(self, &bytes, push.format()) {
      self.failed = true;
      return Some(PushReachability::HasUnreachable);
    }
    None
  }

  /// Collects all unreferenced zero-indegree ids from `self.ids`, bounded by `self.room`.
  /// Unlike live [`crate::receive::connect::Walk::reachability`], replay intentionally retains
  /// zero-indegree roots outside a single record's moves in `Repository::whole_repo_reachable`'s
  /// `uncovered` set because `Record` v6 splits non-atomic multi-ref pushes across one pack-bearing
  /// record plus subsequent pack-less move records.
  fn finish(&self) -> PushReachability {
    collect_unreferenced_roots(&self.ids, &self.referenced, self.room)
  }
}

/// Collects every id in `ids` whose bit in `referenced` is clear, bounded by `room`.
fn collect_unreferenced_roots(ids: &[ObjectId], referenced: &[u64], room: u64) -> PushReachability {
  let mut admission = Admission::new(room);
  let mut roots = Vec::new();
  for (index, id) in ids.iter().enumerate() {
    if is_bit_set(referenced, index) {
      continue;
    }
    if admission.charge_items::<ObjectId>(1).is_err() {
      return PushReachability::HasUnreachable;
    }
    roots.push(*id);
  }
  PushReachability::Roots(roots)
}

/// Tree-child targets gathered during [`Push::admit`] and [`Push::admit_placed`] while every
/// admitted object passed its full bytes through the push, bounded by the content store's room.
#[derive(Debug, Default)]
struct DirectReachability {
  /// Non-submodule child object ids referenced by admitted trees.
  tree_targets: BTreeSet<ObjectId>,
  /// Estimated byte charge of `tree_targets`, checked against `room`.
  charged: u64,
  /// High-water content store room budget observed during admission.
  room: u64,
}

impl DirectReachability {
  /// Records non-submodule targets of one admitted tree; returns `false` on any malformed entry or
  /// when `tree_targets` would exceed `room`, forcing fail-closed [`ReachabilityState::Unproven`].
  fn record_tree(&mut self, bytes: &[u8], format: ObjectFormat, room: u64) -> bool {
    self.room = self.room.max(room);
    let item_bytes = crate::to_u64(core::mem::size_of::<ObjectId>());
    for entry in crate::objects::tree::entries(bytes, format) {
      let Ok(entry) = entry else {
        return false;
      };
      if entry.kind() == Kind::Commit {
        continue;
      }
      let Some(target) = entry.object_id(format) else {
        return false;
      };
      if self.tree_targets.contains(&target) {
        continue;
      }
      let next = self.charged.saturating_add(item_bytes);
      if next > self.room {
        return false;
      }
      self.charged = next;
      self.tree_targets.insert(target);
    }
    true
  }
}

/// Explicit lifecycle of a [`Push`]'s zero-indegree DAG reachability summary.
#[derive(Debug)]
enum ReachabilityState {
  /// Every new object admitted so far entered via [`Push::admit`] or [`Push::admit_placed`] with
  /// full bytes available; finalized into [`Self::Decided`] at [`Push::seal_with_lookup`].
  Tracking(DirectReachability),
  /// At least one object entered without full-byte edge tracking (`admit_placed_named`,
  /// `admit_precomputed`), or tracking hit a malformed object or room bound; remains fail-closed
  /// [`PushReachability::HasUnreachable`] unless proven via [`Push::set_reachability`].
  Unproven,
  /// Finalized reachability summary (set explicitly via [`Push::set_reachability`] or derived
  /// from [`Self::Tracking`] at [`Push::seal_with_lookup`]).
  Decided(PushReachability),
}

/// Scans every non-submodule entry of `bytes` and marks targets present in `scan`; returns `false`
/// on any malformed tree entry.
fn mark_tree_object_edges(
  scan: &mut PushReachabilityScan,
  bytes: &[u8],
  format: ObjectFormat,
) -> bool {
  for entry in crate::objects::tree::entries(bytes, format) {
    let Ok(entry) = entry else {
      return false;
    };
    if entry.kind() == Kind::Commit {
      continue;
    }
    let Some(target) = entry.object_id(format) else {
      return false;
    };
    scan.mark_target(&target);
  }
  true
}

/// Objects coming into a repository from outside (module docs): a pack as a reader resolves it (A-608's `unpack`), an
/// import's loose objects (piece 15). The store depends on this trait and on no reader's module.
pub trait Entries {
  /// Why the source stopped.
  type Refused;

  /// The next object, `None` once the source is whole.
  fn next_entry(&mut self) -> Option<Result<Incoming<'_>, Self::Refused>>;
}

/// One object as its source hands it in.
#[derive(Clone, Copy, Debug)]
pub struct Incoming<'a> {
  /// Its type.
  pub kind: Kind,
  /// The id its source names it by (a reader names each object it resolves; an import's loose object is filed under
  /// one), checked against git's naming; `None` when the source names none.
  pub claimed: Option<ObjectId>,
  /// Its content: the bytes git hashes after the header.
  pub content: &'a [u8],
  /// The depth of the delta chain its source's pack stored it at, zero whole: what the
  /// deployment's own clients chose, which the fragments' depth learns from (A-614 part 2).
  pub depth: u64,
}

/// Why a push's admission was refused. The push keeps what it held before, for its caller to abandon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PushRefused<R> {
  /// The source refused (a pack cut short, a delta whose base is missing): its own reason.
  Source(R),
  /// git's naming refused the object: a collision attack, in git's words through [`NameRefused::words`].
  NotNamed {
    /// git's reason.
    reason: NameRefused,
  },
  /// The object does not hash to the id its source claimed.
  IdMismatch {
    /// The id claimed.
    id: ObjectId,
  },
  /// The push brought the id once more with other bytes.
  Collision {
    /// The id.
    id: ObjectId,
  },
  /// A commit git's parser refuses, or whose committer names no date it can read (`fsck`'s whole judgement is piece
  /// 6's).
  BadCommit {
    /// The commit.
    id: ObjectId,
  },
  /// The store refused the bytes (the budget).
  Content(ContentRefused),
}

/// Shape: minimum parent count carried by [`CommitParents::Many`] (a merge commit has at least two
/// parents; 0 and 1 live inline in [`CommitParents::Zero`] and [`CommitParents::One`]).
const MERGE_MIN_PARENTS: usize = 2;

/// Compact parent list carried by [`ParsedMeta::Commit`] from worker shards to the owner shard:
/// stores 0 or 1 parent inline (zero heap allocations for single-parent and root commits) and an
/// exact-fit boxed slice for merges (2+ parents), avoiding Rust `Vec`'s minimum-4-element (132 B)
/// allocation per commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommitParents {
  /// Root commit with no parents.
  Zero,
  /// Single-parent commit stored inline with zero heap allocation.
  One(ObjectId),
  /// Merge commit (2+ parents) stored as an exact-fit boxed slice.
  Many(Box<[ObjectId]>),
}

impl core::iter::FromIterator<ObjectId> for CommitParents {
  /// Collects `parents` into the most compact [`CommitParents`] variant.
  fn from_iter<T: IntoIterator<Item = ObjectId>>(parents: T) -> Self {
    let mut parents = parents.into_iter();
    let Some(first) = parents.next() else {
      return Self::Zero;
    };
    let Some(second) = parents.next() else {
      return Self::One(first);
    };
    let mut all = Vec::with_capacity(MERGE_MIN_PARENTS);
    all.push(first);
    all.push(second);
    all.extend(parents);
    Self::Many(all.into_boxed_slice())
  }
}

impl CommitParents {
  /// Borrows the parents in header order.
  pub fn as_slice(&self) -> &[ObjectId] {
    match self {
      Self::Zero => &[],
      Self::One(parent) => core::slice::from_ref(parent),
      Self::Many(parents) => parents,
    }
  }

  /// Number of parents.
  pub fn len(&self) -> usize {
    self.as_slice().len()
  }

  /// Whether this commit has no parents.
  pub fn is_empty(&self) -> bool {
    matches!(self, Self::Zero)
  }
}

/// Pre-parsed commit or tag metadata computed on a worker shard alongside SHA-1DC, BLAKE3, and
/// `fsck`, avoiding re-parsing on the repository's owner shard during quarantine admission.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ParsedMeta {
  /// Parsed commit metadata (`tree`, `parents`, committer `date`).
  Commit {
    /// Root tree id.
    tree: ObjectId,
    /// Parent commit ids in header order.
    parents: CommitParents,
    /// Committer timestamp seconds.
    date: u64,
  },
  /// Commit failed `Commit::parse` or lacked a valid tree/committer date.
  BadCommit,
  /// Annotated tag target object id and declared target kind.
  Tag {
    /// Target object id.
    target: ObjectId,
    /// Declared target kind from the tag's `type` header, when valid.
    kind: Option<Kind>,
  },
}

/// Parses commit or tag metadata from `content` identically to [`Push::read_commit`] /
/// [`Push::read_tag`] on a worker shard.
pub fn parse_meta(
  format: ObjectFormat,
  kind: Kind,
  content: &[u8],
  room: u64,
) -> Option<ParsedMeta> {
  match kind {
    Kind::Commit => {
      let Ok(commit) = Commit::parse(content, &mut Admission::new(room)) else {
        return Some(ParsedMeta::BadCommit);
      };
      let Some(tree) = commit.tree(format) else {
        return Some(ParsedMeta::BadCommit);
      };
      let parents = CommitParents::from_iter(commit.parents(format));
      let Some(date) = commit
        .committer()
        .and_then(|line| Ident::parse(line).ok())
        .map(|ident| ident.seconds)
      else {
        return Some(ParsedMeta::BadCommit);
      };
      Some(ParsedMeta::Commit {
        tree,
        parents,
        date,
      })
    }
    Kind::Tag => crate::objects::tag::Tag::parse(content, &mut Admission::new(room))
      .ok()
      .and_then(|tag| tag.object(format).map(|target| (target, tag.kind())))
      .map(|(target, kind)| ParsedMeta::Tag { target, kind }),
    Kind::Tree | Kind::Blob => None,
  }
}

/// Pre-verified, pre-hashed, and pre-parsed pack object admitted via [`Push::admit_precomputed`]
/// without running SHA-1DC, BLAKE3, or commit/tag parsing on the owner shard.
#[derive(Clone, Debug)]
pub struct PrecomputedPlaced {
  /// Pack entry offset.
  pub offset: u64,
  /// Object kind.
  pub kind: Kind,
  /// Verified Git object id (SHA-1DC or SHA-256).
  pub id: ObjectId,
  /// Pre-computed plain BLAKE3 content identity (`ContentId::of(&content)`).
  pub identity: ContentId,
  /// Uncompressed object length.
  pub len: u64,
  /// Delta chain depth (`0` for whole).
  pub depth: u64,
  /// Raw byte length of the pack entry (header + compressed stream).
  pub raw_len: u64,
  /// IEEE CRC32 of the raw pack entry bytes (`[offset, offset + raw_len)`).
  pub crc: u32,
  /// Delta base object id (`None` for whole entries).
  pub base: Option<ObjectId>,
  /// In-pack base entry byte offset when the delta base lives earlier in this pack (`None` for
  /// whole objects and outside thin-pack bases), enabling 4-byte `offset - base_offset` storage.
  pub base_offset: Option<u64>,
  /// Pre-parsed commit/tag metadata from [`parse_meta`].
  pub meta: Option<ParsedMeta>,
}

/// What a push holds of a commit beyond its bytes: its tree, flat parent-pool range
/// (`Push::commit_parents`), committer date, and generation number once sealed (zero before).
/// Compact 64-byte layout eliminating per-commit `Vec<ObjectId>` heap allocations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Arrived {
  pub(crate) tree: ObjectId,
  pub(crate) parents_start: u32,
  pub(crate) parents_len: u32,
  pub(crate) date: u64,
  pub(crate) generation: u64,
}

/// A push's commits, what was read of each as it was admitted: apart from its other objects, so a thread beside the
/// shard numbers them while the push is staged without them ([`Push::take_commits`]).
#[derive(Debug, Default)]
pub(crate) struct Commits {
  /// Each commit, by its id.
  by_id: BTreeMap<ObjectId, Arrived>,
  /// Flat contiguous parent pool indexed by [`Arrived::parents_start`]..`+parents_len`, replacing
  /// per-commit `Vec<ObjectId>` heap allocations (~86k allocations on `git/git`) with one
  /// `LargeMapped`-eligible buffer unmapped immediately on `release_holds`.
  parents: Vec<ObjectId>,
}

impl Commits {
  /// The commits, by id.
  pub(crate) fn by_id(&self) -> &BTreeMap<ObjectId, Arrived> {
    &self.by_id
  }

  /// Every parent the commits name, one commit's after another's, as they arrived.
  pub(crate) fn named(&self) -> &[ObjectId] {
    &self.parents
  }

  /// The parents of `arrived`, one of these commits, in its header's order.
  pub(crate) fn parents_of(&self, arrived: &Arrived) -> &[ObjectId] {
    let Ok(start) = usize::try_from(arrived.parents_start) else {
      return &[];
    };
    let Ok(len) = usize::try_from(arrived.parents_len) else {
      return &[];
    };
    let end = start.saturating_add(len);
    self.parents.get(start..end).unwrap_or_default()
  }

  /// Gives each commit the generation number `of` says it has.
  pub(crate) fn number(&mut self, of: impl Fn(&ObjectId) -> u64) {
    for (id, arrived) in &mut self.by_id {
      arrived.generation = of(id);
    }
  }
}

/// A sealed push's rows, written before it lands in its own fork of its repository's index (A-722 part 3;
/// [`crate::store::Repository::stage`]): each object new to the repository given a position after the repository's
/// next when the fork was made, tentatively, and its rows written into the fork, sealed into tables. The commit that
/// lands the push adopts the fork whole ([`slates_vcs::Index::adopt`]).
#[derive(Debug)]
pub(crate) struct Staged {
  /// The fork the rows are written into.
  pub(crate) fork: Index,
  /// The position each staged object was given, by id.
  pub(crate) positions: PositionMap,
  /// The repository's next position when the fork was made, which the positions follow.
  pub(crate) base: u64,
  /// The runs of positions given each type, `[start, end)` (A-639: by type, then id): what a position's type is read
  /// from once the push lands, with no row read (`Repository::kind_at`). One run a type the push brought.
  pub(crate) kinds: Vec<(u64, u64, Kind)>,
}

/// Where a held object's bytes are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeldAt {
  /// In the content store, held by the push: its root.
  Stored(ContentId),
  /// In the push's own pack (module docs, "Read in place while judged"): where its entry begins.
  Pack(u64),
}

/// An object the push holds: its type's number, its length, its content identity (the BLAKE3 of its bytes, what a
/// record names it by) and where its bytes are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HeldObject {
  /// Its type's number, as a pack names it.
  pub number: u8,
  /// Its length.
  pub len: u64,
  /// Its content identity.
  pub identity: ContentId,
  /// Where its bytes are.
  pub at: HeldAt,
}

/// One placed pack object yielded by [`Push::placed_after`].
pub(crate) type PlacedRecord = (ObjectId, u8, u64, u64, Option<PackEntry>);

/// Encoding tag for a [`Placed`] object's unpack-captured entry metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EntryTag {
  /// No unpack-time precomputed metadata; staging computes `(raw_len, crc, base)` from the pack.
  Fallback,
  /// Precomputed `(raw_len, crc)` for a whole (non-delta) pack entry.
  Whole,
  /// Precomputed `(raw_len, crc)` for an in-pack delta whose base lives at `Placed::delta_back`
  /// as a stable `u32` array index into `Push::entries` (O(1) decode, zero side-map storage for
  /// >99% of pack deltas).
  DeltaBack,
  /// Precomputed `(raw_len, crc)` whose delta base `ObjectId` lives in `Push::delta_bases`
  /// (thin-pack `REF_DELTA`, forward `REF_DELTA`, or entry index >= `u32::MAX`).
  DeltaSpilled,
}

/// An object of the push's own pack (module docs, "Read in place while judged").
/// Compact 64-byte layout (down from 104 bytes when embedding `Option<ObjectId>` per entry, saving
/// ~24 MiB on 424k-object pushes while keeping zero-reCRC staging intact).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Placed {
  /// Where its entry begins in the pack.
  offset: u64,
  /// Uncompressed object length.
  len: u64,
  /// Its content identity.
  identity: ContentId,
  /// Precomputed raw pack entry length (`u32::MAX` spills to `Push::large_raw_lens`).
  raw_len: u32,
  /// Precomputed IEEE CRC32 of the raw pack entry bytes.
  crc: u32,
  /// Stable `u32` index into `Push::entries` naming the delta base when `entry_tag == DeltaBack`.
  delta_back: u32,
  /// Its type's number.
  number: u8,
  /// Precomputed entry metadata & base representation tag.
  entry_tag: EntryTag,
}

/// A landed push's maps by object, given up by its landing ([`Push::release_holds`]) and freed after the landing's
/// step, a slice a turn (P2 piece 3, CLAUDE.md §3: a step's work is bounded): its commits, its objects' places in its
/// pack, its pack's entries by offset, and the positions its stage gave. They hold nothing of the content store, so
/// when they are freed changes nothing a reader sees; dropped whole, they freed one entry an object in the landing's
/// step.
#[derive(Debug, Default)]
pub struct Shedding {
  commits: BTreeMap<ObjectId, Arrived>,
  tags: BTreeMap<ObjectId, (ObjectId, Option<Kind>)>,
  placed: Vec<(ObjectId, Placed)>,
  entries: Vec<(u64, ObjectId)>,
  passed_over: BTreeMap<ObjectId, u64>,
  delta_bases: BTreeMap<u64, ObjectId>,
  large_raw_lens: BTreeMap<u64, u64>,
  positions: Option<std::collections::hash_map::IntoIter<ObjectId, u64>>,
}

impl Shedding {
  /// The entries left to free.
  pub fn len(&self) -> u64 {
    [
      self.commits.len(),
      self.tags.len(),
      self.placed.len(),
      self.entries.len(),
      self.passed_over.len(),
      self.delta_bases.len(),
      self.large_raw_lens.len(),
      self.positions.as_ref().map_or(0, ExactSizeIterator::len),
    ]
    .into_iter()
    .fold(0_u64, |total, len| total.saturating_add(crate::to_u64(len)))
  }

  /// Whether none is left to free.
  pub fn is_empty(&self) -> bool {
    self.len() == 0
  }

  /// Frees its entries an entry a unit until the quantum is spent, a unit at least: whether none is left, and the
  /// entries freed.
  pub fn turn(&mut self, quantum: Quantum<'_>) -> (bool, u64) {
    let deadline = quantum.clock.now_ns().saturating_add(quantum.ns);
    let mut freed = 0_u64;
    loop {
      let one = self
        .commits
        .pop_first()
        .map(drop)
        .or_else(|| self.tags.pop_first().map(drop))
        .or_else(|| self.placed.pop().map(drop))
        .or_else(|| self.entries.pop().map(drop))
        .or_else(|| self.passed_over.pop_first().map(drop))
        .or_else(|| self.delta_bases.pop_first().map(drop))
        .or_else(|| self.large_raw_lens.pop_first().map(drop))
        .or_else(|| self.positions.as_mut().and_then(Iterator::next).map(drop));
      if one.is_none() {
        self.positions = None;
        return (true, freed);
      }
      freed = freed.saturating_add(1);
      if quantum.clock.now_ns() >= deadline {
        return (self.is_empty(), freed);
      }
    }
  }
}

/// A push's objects (module docs).
#[derive(Debug)]
pub struct Push {
  format: ObjectFormat,
  quarantine: Quarantine,
  commits: Commits,
  /// Each admitted annotated tag's target object id and declared target kind, by tag id: stored in
  /// the tag's `ObjectRow` at staging time so peeling never inflates pack data after let-go, and
  /// served to connectivity checks without re-inflating tags.
  tags: BTreeMap<ObjectId, (ObjectId, Option<Kind>)>,
  /// The parents the held commits name, all together: what their rows' parts take beside their count
  /// ([`Push::commit_parts`], `Repository::stage_room`), kept as each commit arrives so no step of a push's decision
  /// counts them again (it did, every step: git/git's whole history, about 75,000 commits, decided at about 0.5 ms a
  /// step, its 1,027 refs unanswered after 1,200 s; w-git, 2026-11-21).
  parents_held: usize,
  sealed: bool,
  /// The deepest delta chain the push's source carried.
  deepest: u64,
  /// The rows staged once the push was sealed (A-722 part 3).
  staged: Option<Staged>,
  /// The pack as the client sends it, put in the content store a piece at a time as one content (module docs, "Read in
  /// place while judged"): the push's objects' one copy, compressed and with their deltas. None before the first piece,
  /// and once finished ([`Push::stored_pack`]).
  pack: Option<slates_vcs::Writing>,
  /// The bytes of the pack put so far.
  pack_len: u64,
  /// Leading 12 bytes of the incoming packfile captured in [`Push::extend_pack`] so the pack
  /// header's entry count is known without re-reading the first window.
  pack_header: [u8; PACK_HEADER_LEN],
  /// Valid prefix length captured in [`Push::pack_header`], up to [`PACK_HEADER_LEN`].
  pack_header_len: usize,
  /// Whether any entry in this push's pack resolved a `REF_DELTA` against an external base outside
  /// the packfile.
  has_external_ref_deltas: bool,
  /// Lifecycle state of this push's zero-indegree DAG reachability summary; fails closed to
  /// [`PushReachability::HasUnreachable`] until proven by connectivity checking, replay scan, or
  /// full-byte tracking finalized at [`Push::seal_with_lookup`].
  reachability: ReachabilityState,
  /// Whether its pack's put brings back each window the store holds let go ([`Push::bringing_back`]).
  pack_whole: bool,
  /// The objects of `pack`, by name. One entry an object: what names it to where it lies.
  placed: PlacedObjects,
  /// Where each entry of `pack` begins, every one its source sent, those the repository held already among them, and
  /// the object it holds (A-864): what tells an entry's raw length (to the next entry, or the pack's trailer) and an
  /// offset delta's base, as git's pack index does.
  entries: PackEntries,
  /// Offsets in `pack` for objects the repository already indexed and the push passed over: allows
  /// in-pack delta resolution and connectivity checks to read them directly from RAM (`pack`/`recent`)
  /// rather than hitting a let-go window of an older landed pack on disk.
  passed_over: BTreeMap<ObjectId, u64>,
  /// Sparse side map of delta base ids keyed by entry offset for thin-pack `REF_DELTA`, forward
  /// `REF_DELTA`, or >= 4 GiB offset deltas that cannot be represented as `EntryTag::DeltaBack`.
  delta_bases: BTreeMap<u64, ObjectId>,
  /// Sparse side map of entry raw byte lengths >= `u32::MAX`, keyed by entry offset.
  large_raw_lens: BTreeMap<u64, u64>,
  /// The pack put in the content store as one content by the push's staging, a window a unit (A-722's record v4: rows
  /// name their objects by where they lie in it, never a second copy inflated): its identity and length, held by the
  /// push until its rows hold it.
  stored_pack: Option<(ContentId, u64)>,
  /// The windows of its pack it pinned against a let-go while no store holds its changeset
  /// (`ContentStore::pin_unlanded`, B10 of the landed let-go's lift): each window pinned as its put keeps it, every one
  /// unpinned once its changeset lands ([`Push::landed`]) or however the push ends ([`Push::release_holds`],
  /// [`Push::abandon`]). Bounded by its pack's windows.
  unlanded: Vec<ContentId>,
  /// The longest object of its own pack: what a read of its objects, and once it lands its repository's, is held to.
  largest: u64,
  /// The buffers an object is read from the pack with, and the objects read lately (`packed::Scratch`): reused read
  /// after read; what it keeps lately is held to the budget its admission granted ([`Push::widen_reading`]). In a cell
  /// because a read is a look, not a change.
  reading: RefCell<Scratch>,
  /// What its landing gave up, to be freed after the landing's step ([`Shedding`]); empty until it lands.
  shedding: Shedding,
  /// The positions its landing gave its objects ([`Push::gave`]); none until it lands.
  given: core::ops::Range<u64>,
  /// Non-vacuity counter: entries served directly from precomputed `(raw_len, crc, base)` without
  /// re-reading pack headers or re-hashing raw pack bytes in [`Push::entry_of`].
  precomputed_entry_crcs: Cell<u64>,
}

impl Push {
  /// An empty push into a repository of `format`.
  pub fn new(format: ObjectFormat) -> Push {
    Push {
      format,
      quarantine: Quarantine::new(),
      commits: Commits::default(),
      tags: BTreeMap::new(),
      parents_held: 0,
      sealed: false,
      deepest: 0,
      staged: None,
      pack: None,
      pack_len: 0,
      pack_header: [0; PACK_HEADER_LEN],
      pack_header_len: 0,
      has_external_ref_deltas: false,
      reachability: ReachabilityState::Tracking(DirectReachability::default()),
      pack_whole: false,
      placed: PlacedObjects::default(),
      entries: PackEntries::default(),
      passed_over: BTreeMap::new(),
      delta_bases: BTreeMap::new(),
      large_raw_lens: BTreeMap::new(),
      stored_pack: None,
      unlanded: Vec::new(),
      largest: 0,
      reading: RefCell::new(Scratch::default()),
      shedding: Shedding::default(),
      given: 0..0,
      precomputed_entry_crcs: Cell::new(0),
    }
  }

  /// Non-vacuity count of pack entries served from precomputed unpack-time `(raw_len, crc, base)`
  /// during staging instead of re-reading headers and re-hashing raw pack bytes.
  pub fn precomputed_entry_crcs(&self) -> u64 {
    self.precomputed_entry_crcs.get()
  }

  /// The repository's format.
  pub fn format(&self) -> ObjectFormat {
    self.format
  }

  /// Admits one object: named by `naming` once, checked against the id its source claims, its bytes held; a commit
  /// read for its tree, parents and date. The id, and whether the push held it already.
  pub fn admit<N, R>(
    &mut self,
    store: &mut ContentStore,
    naming: &N,
    incoming: Incoming<'_>,
  ) -> Result<(ObjectId, Admitted), PushRefused<R>>
  where
    N: Naming<Id = ObjectId, Refused = NameRefused>,
  {
    let number = incoming.kind.pack_number();
    let id = naming
      .name(number, &[], incoming.content)
      .map_err(|reason| PushRefused::NotNamed { reason })?;
    if let Some(claimed) = incoming.claimed
      && claimed != id
    {
      return Err(PushRefused::IdMismatch { id: claimed });
    }
    let room_before = store.room();
    let admitted = self
      .quarantine
      .hold_named(store, id.as_bytes(), number, incoming.content)
      .map_err(|refused| held_refused(refused, id))?;
    if admitted == Admitted::New {
      let room = store.room();
      let tag_ok = match incoming.kind {
        Kind::Commit => {
          self.read_commit(id, incoming.content, room)?;
          true
        }
        Kind::Tag => self.read_tag(id, incoming.content, room),
        Kind::Tree | Kind::Blob => true,
      };
      self.note_direct_object(
        incoming.kind,
        incoming.content,
        room_before.max(room),
        tag_ok,
      );
    }
    self.sealed = false;
    self.deepest = self.deepest.max(incoming.depth);
    Ok((id, admitted))
  }

  /// Admits one object of the push's own pack (module docs, "Read in place while judged"), as [`Push::admit`] admits
  /// one, its entry beginning at `offset` in the pack [`Push::extend_pack`] was handed: named, checked and read as a
  /// commit from `incoming`'s bytes, which are then kept no further than the objects read lately (`recent`, taken whole,
  /// no copy). The id, and whether the push held it already.
  pub fn admit_placed<N, R>(
    &mut self,
    store: &ContentStore,
    naming: &N,
    (incoming, offset): (Incoming<'_>, u64),
  ) -> Result<(ObjectId, Admitted), PushRefused<R>>
  where
    N: Naming<Id = ObjectId, Refused = NameRefused>,
  {
    let id = naming
      .name(incoming.kind.pack_number(), &[], incoming.content)
      .map_err(|reason| PushRefused::NotNamed { reason })?;
    if let Some(claimed) = incoming.claimed
      && claimed != id
    {
      return Err(PushRefused::IdMismatch { id: claimed });
    }
    self.admit_placed_inner(store, (incoming, offset), id, None, true)
  }

  /// Encodes optional unpack-time `(raw_len, crc, base, base_offset)` into `Placed`'s compact
  /// 13-byte inline fields (`raw_len: u32`, `crc: u32`, `delta_back: u32`, `entry_tag`), spilling
  /// only `raw_len >= u32::MAX` or non-back-offset bases (`REF_DELTA`, forward deltas, or distance
  /// `>= 4 GiB`) into sparse side maps.
  fn encode_entry(
    &mut self,
    offset: u64,
    entry: Option<(u64, u32, Option<ObjectId>, Option<u64>)>,
  ) -> (u32, u32, u32, EntryTag) {
    let Some((raw_len, crc, base, base_offset)) = entry else {
      return (0, 0, 0, EntryTag::Fallback);
    };
    let raw_len_u32 = match u32::try_from(raw_len) {
      Ok(short) if short < u32::MAX => short,
      _ => {
        self.large_raw_lens.insert(offset, raw_len);
        u32::MAX
      }
    };
    let Some(base_id) = base else {
      return (raw_len_u32, crc, 0, EntryTag::Whole);
    };
    let candidate_off = base_offset
      .or_else(|| self.placed.get(&base_id).map(|placed| placed.offset))
      .or_else(|| self.passed_over.get(&base_id).copied());
    if let Some(base_idx) = candidate_off
      .filter(|&base_off| base_off != offset)
      .and_then(|base_off| self.entries.index_of(base_off))
      .filter(|&idx| self.entries.id_at(idx) == Some(base_id))
    {
      return (raw_len_u32, crc, base_idx, EntryTag::DeltaBack);
    }
    self.delta_bases.insert(offset, base_id);
    (raw_len_u32, crc, 0, EntryTag::DeltaSpilled)
  }

  /// Decodes precomputed [`PackEntry`] metadata from a compact [`Placed`] record, returning `None`
  /// for `EntryTag::Fallback` or if a spilled side-map entry is absent.
  fn decode_entry(&self, placed: &Placed) -> Option<PackEntry> {
    if placed.entry_tag == EntryTag::Fallback {
      return None;
    }
    let raw_len = if placed.raw_len == u32::MAX {
      *self.large_raw_lens.get(&placed.offset)?
    } else {
      u64::from(placed.raw_len)
    };
    let (base, external_ref) = match placed.entry_tag {
      EntryTag::Fallback => return None,
      EntryTag::Whole => (None, false),
      EntryTag::DeltaBack => (Some(self.entries.id_at(placed.delta_back)?), false),
      EntryTag::DeltaSpilled => {
        let base_id = *self.delta_bases.get(&placed.offset)?;
        let external =
          !self.placed.contains_key(&base_id) && !self.passed_over.contains_key(&base_id);
        (Some(base_id), external)
      }
    };
    Some(PackEntry {
      raw_len,
      crc: placed.crc,
      base,
      external_ref,
    })
  }

  /// Stores a parsed commit in `self.commits`, appending its parent ids to their flat
  /// pool so commits allocate zero per-commit `Vec`s.
  fn append_commit<R>(
    &mut self,
    id: ObjectId,
    tree: ObjectId,
    parents: &[ObjectId],
    date: u64,
  ) -> Result<(), PushRefused<R>> {
    let start = u32::try_from(self.commits.parents.len())
      .map_err(|_| PushRefused::Content(ContentRefused::CountExhausted))?;
    let len = u32::try_from(parents.len())
      .map_err(|_| PushRefused::Content(ContentRefused::CountExhausted))?;
    let _ = start
      .checked_add(len)
      .ok_or(PushRefused::Content(ContentRefused::CountExhausted))?;
    self.commits.parents.extend_from_slice(parents);
    let named = parents.len();
    let replaced = self.commits.by_id.insert(
      id,
      Arrived {
        tree,
        parents_start: start,
        parents_len: len,
        date,
        generation: 0,
      },
    );
    let gone = replaced.map_or(0, |replaced| {
      usize::try_from(replaced.parents_len).unwrap_or(0)
    });
    self.parents_held = self.parents_held.saturating_sub(gone).saturating_add(named);
    Ok(())
  }

  /// Borrows the parent commit ids of `arrived` from the commits' flat pool.
  pub(crate) fn commit_parents(&self, arrived: &Arrived) -> &[ObjectId] {
    self.commits.parents_of(arrived)
  }

  /// Admits an object whose Git `id`, plain BLAKE3 `identity`, and commit/tag `meta` were already
  /// computed on a worker shard, skipping all hashing and parsing on the owner shard.
  pub fn admit_precomputed<R>(
    &mut self,
    object: PrecomputedPlaced,
  ) -> Result<(ObjectId, Admitted), PushRefused<R>> {
    if object.id.format() != self.format {
      return Err(PushRefused::IdMismatch { id: object.id });
    }
    let number = object.kind.pack_number();
    let again = match (
      self.placed.get(&object.id),
      self.quarantine.object(object.id.as_bytes()),
    ) {
      (Some(placed), _) => Some((placed.number, placed.identity)),
      (None, Some((number, content, _))) => Some((number, content)),
      (None, None) => None,
    };
    self.entries.insert(object.offset, object.id);
    if let Some(held) = again {
      return if held == (number, object.identity) {
        Ok((object.id, Admitted::Again))
      } else {
        Err(PushRefused::Collision { id: object.id })
      };
    }
    match object.meta {
      Some(ParsedMeta::Commit {
        tree,
        parents,
        date,
      }) => self.append_commit(object.id, tree, parents.as_slice(), date)?,
      Some(ParsedMeta::BadCommit) => return Err(PushRefused::BadCommit { id: object.id }),
      Some(ParsedMeta::Tag { target, kind }) => {
        self.tags.insert(object.id, (target, kind));
      }
      None => {}
    }
    let (raw_len, crc, delta_back, entry_tag) = self.encode_entry(
      object.offset,
      Some((object.raw_len, object.crc, object.base, object.base_offset)),
    );
    self.largest = self.largest.max(object.len);
    self
      .placed
      .insert(
        object.id,
        Placed {
          offset: object.offset,
          len: object.len,
          identity: object.identity,
          raw_len,
          crc,
          delta_back,
          number,
          entry_tag,
        },
      )
      .ok_or(PushRefused::Content(ContentRefused::CountExhausted))?;
    self.reachability = ReachabilityState::Unproven;
    self.sealed = false;
    self.deepest = self.deepest.max(object.depth);
    Ok((object.id, Admitted::New))
  }

  /// [`Push::admit_placed`] of an object `id` names already: named by git's rule from these very bytes, in this
  /// repository's format, by the pack's reader (`crate::unpack::Reader`, `name_of` as this store's naming runs it), so
  /// named again it is the same id. A pushed object was hashed twice, once to be named as its delta resolved and once
  /// to be admitted (gate r870, main 01a20182: SHA-1 with collision detection was 13,182 of a push's 23,218 samples,
  /// half of them the second). An id another source claims is admitted through [`Push::admit_placed`], which names it.
  pub fn admit_placed_named<R>(
    &mut self,
    store: &ContentStore,
    (incoming, offset): (Incoming<'_>, u64),
    id: ObjectId,
  ) -> Result<(ObjectId, Admitted), PushRefused<R>> {
    self.admit_placed_inner(store, (incoming, offset), id, None, false)
  }

  /// Like [`Push::admit_placed_named`], recording the entry's unpack-time `(raw_len, crc, base)`
  /// so staging serves it without re-reading pack headers or re-hashing the raw packfile.
  pub fn admit_placed_named_with_entry<R>(
    &mut self,
    store: &ContentStore,
    (incoming, offset): (Incoming<'_>, u64),
    id: ObjectId,
    (raw_len, crc, base): (u64, u32, Option<ObjectId>),
  ) -> Result<(ObjectId, Admitted), PushRefused<R>> {
    self.admit_placed_inner(
      store,
      (incoming, offset),
      id,
      Some((raw_len, crc, base, None)),
      false,
    )
  }

  /// Shared implementation for [`Push::admit_placed`], [`Push::admit_placed_named`], and
  /// [`Push::admit_placed_named_with_entry`].
  fn admit_placed_inner<R>(
    &mut self,
    store: &ContentStore,
    (incoming, offset): (Incoming<'_>, u64),
    id: ObjectId,
    entry: Option<(u64, u32, Option<ObjectId>, Option<u64>)>,
    track_edges: bool,
  ) -> Result<(ObjectId, Admitted), PushRefused<R>> {
    if id.format() != self.format {
      return Err(PushRefused::IdMismatch { id });
    }
    let number = incoming.kind.pack_number();
    let identity = store.object_id(incoming.content);
    let again = match (self.placed.get(&id), self.quarantine.object(id.as_bytes())) {
      (Some(placed), _) => Some((placed.number, placed.identity)),
      (None, Some((number, content, _))) => Some((number, content)),
      (None, None) => None,
    };
    self.entries.insert(offset, id);
    if let Some(held) = again {
      return if held == (number, identity) {
        Ok((id, Admitted::Again))
      } else {
        Err(PushRefused::Collision { id })
      };
    }
    let len = u64::try_from(incoming.content.len())
      .map_err(|_| PushRefused::Content(ContentRefused::CountExhausted))?;
    let room = store.room();
    let tag_ok = match incoming.kind {
      Kind::Commit => {
        self.read_commit(id, incoming.content, room)?;
        true
      }
      Kind::Tag => self.read_tag(id, incoming.content, room),
      Kind::Tree | Kind::Blob => true,
    };
    let (raw_len, crc, delta_back, entry_tag) = self.encode_entry(offset, entry);
    self.largest = self.largest.max(len);
    self
      .placed
      .insert(
        id,
        Placed {
          offset,
          len,
          identity,
          raw_len,
          crc,
          delta_back,
          number,
          entry_tag,
        },
      )
      .ok_or(PushRefused::Content(ContentRefused::CountExhausted))?;
    if track_edges {
      self.note_direct_object(incoming.kind, incoming.content, room, tag_ok);
    } else {
      self.reachability = ReachabilityState::Unproven;
    }
    self.sealed = false;
    self.deepest = self.deepest.max(incoming.depth);
    Ok((id, Admitted::New))
  }

  /// Puts `bytes`, the next of the pack the client sent, in the content store as the push's own pack's next piece
  /// (module docs, "Read in place while judged"), the put begun at the first. Refused (the budget, the storage), what
  /// the put kept so far stays the push's, given back with it.
  ///
  /// # Errors
  /// The store's refusal of the put.
  pub fn extend_pack(
    &mut self,
    store: &mut ContentStore,
    bytes: &[u8],
  ) -> Result<(), ContentRefused> {
    if bytes.is_empty() {
      return Ok(());
    }
    let whole = self.pack_whole;
    let writing = self.pack.get_or_insert_with(|| {
      if whole {
        store.begin_object_whole()
      } else {
        store.begin_object()
      }
    });
    store.put_window(writing, bytes)?;
    self.note_pack_bytes(bytes);
    self.pin_kept(store)
  }

  /// [`Push::extend_pack`], hashing none of `bytes`: each window of the pack they fill is handed out to be hashed
  /// elsewhere (`ContentStore::put_window_prehashed`) and kept once its hash comes back ([`Push::keep_pack_window`]),
  /// its bytes the pack's to read meanwhile. A pack begun by [`Push::extend_pack`] hands none out and is hashed here.
  /// Either way a window the store holds let go is brought back by the bytes put again, so a replay's push needs no
  /// other form of it ([`Push::bringing_back`]).
  ///
  /// # Errors
  /// The store's refusal of the put.
  pub fn extend_pack_prehashed(
    &mut self,
    store: &mut ContentStore,
    bytes: &[u8],
  ) -> Result<Vec<WindowWork>, ContentRefused> {
    if bytes.is_empty() {
      return Ok(Vec::new());
    }
    let writing = self
      .pack
      .get_or_insert_with(|| store.begin_object_prehashed());
    let works = store.put_window_prehashed(writing, bytes)?;
    self.note_pack_bytes(bytes);
    self.pin_kept(store)?;
    Ok(works)
  }

  /// Hands out the pack's last window, its every byte put, to be hashed as the others were; none where nothing is left
  /// to hash elsewhere (`ContentStore::end_prehashed`). What a store short of room keeps here instead is pinned against
  /// a let-go, as every window kept is.
  ///
  /// # Errors
  /// The store's refusal of the put.
  pub fn end_pack_prehashed(
    &mut self,
    store: &mut ContentStore,
  ) -> Result<Option<WindowWork>, ContentRefused> {
    let Some(writing) = self.pack.as_mut() else {
      return Ok(None);
    };
    let work = store.end_prehashed(writing)?;
    self.pin_kept(store)?;
    Ok(work)
  }

  /// Keeps the oldest window of the pack waiting for its hash under `digest`, and pins it against a let-go as every
  /// window kept is.
  ///
  /// # Errors
  /// The store's refusal of the window, or of a hash that is not that window's.
  pub fn keep_pack_window(
    &mut self,
    store: &mut ContentStore,
    digest: WindowDigest,
  ) -> Result<(), ContentRefused> {
    let writing = self.pack.as_mut().ok_or(ContentRefused::NotHeld)?;
    store.keep_prehashed(writing, digest)?;
    self.pin_kept(store)
  }

  /// Counts `bytes` as put of the pack, and keeps its header's as they come.
  fn note_pack_bytes(&mut self, bytes: &[u8]) {
    if self.pack_header_len < PACK_HEADER_LEN {
      let take = PACK_HEADER_LEN
        .saturating_sub(self.pack_header_len)
        .min(bytes.len());
      let end = self.pack_header_len.saturating_add(take);
      if let (Some(dst), Some(src)) = (
        self.pack_header.get_mut(self.pack_header_len..end),
        bytes.get(..take),
      ) {
        dst.copy_from_slice(src);
        self.pack_header_len = end;
      }
    }
    self.pack_len = self.pack_len.saturating_add(crate::to_u64(bytes.len()));
  }

  /// Pins the pack's windows kept since the last pin ([`Push::pin`]).
  fn pin_kept(&mut self, store: &mut ContentStore) -> Result<(), ContentRefused> {
    let kept = self
      .pack
      .as_ref()
      .and_then(|writing| writing.kept_windows().get(self.unlanded.len()..))
      .unwrap_or_default()
      .to_vec();
    self.pin(store, &kept)
  }

  /// Pins each of `windows`, its pack's windows kept since the last pin, against a let-go while the push is unlanded
  /// (B10 of the landed let-go's lift: a landed let-go of the same bytes in another repository took a window this push
  /// held, and its landing then read its pack as none). Refused (a window's count past its width), what it pinned stays
  /// noted, unpinned with the rest.
  fn pin(&mut self, store: &mut ContentStore, windows: &[ContentId]) -> Result<(), ContentRefused> {
    for window in windows {
      store.pin_unlanded(window)?;
      self.unlanded.push(*window);
    }
    Ok(())
  }

  /// Its changeset landed on the node's store: every window it pinned unpinned, so a let-go may take them, read back
  /// from there (B10 of the landed let-go's lift).
  pub fn landed(&mut self, store: &mut ContentStore) {
    for window in self.unlanded.drain(..) {
      store.unpin_unlanded(&window);
    }
  }

  /// Makes its pack's put bring back each window the store holds let go from the bytes it is handed
  /// (`ContentStore::begin_object_whole`): a replay's, whose pack a landed push let go, so its objects read where they
  /// lie. Before its first piece.
  pub fn bringing_back(&mut self) {
    self.pack_whole = true;
  }

  /// The bytes of its own pack put so far.
  pub fn pack_len(&self) -> u64 {
    self.pack_len
  }

  /// The bytes the push itself holds of its own pack: its put's window being filled, at most a window (module docs).
  pub fn pack_held(&self) -> usize {
    self
      .pack
      .as_ref()
      .map_or(0, slates_vcs::Writing::pending_len)
  }

  /// Finishes its pack's put: the pack named in the content store as one content, held by the push until its rows hold
  /// it ([`Push::stored_pack`]); refused, the put given back. A push whose pack is finished, or that brought none,
  /// finishes nothing.
  ///
  /// # Errors
  /// The store's refusal of the put's end.
  pub(crate) fn finish_pack(&mut self, store: &mut ContentStore) -> Result<(), ContentRefused> {
    if self.stored_pack.is_some() {
      return Ok(());
    }
    let Some(mut writing) = self.pack.take() else {
      return Ok(());
    };
    match store.finish_object(&mut writing) {
      Ok(identity) => {
        self.stored_pack = Some((identity, self.pack_len));
        // Its windows past those pinned as they were put, the last kept by the finish, by the pack's own layout.
        let rest: Vec<ContentId> = store
          .object_layout(&identity)
          .into_iter()
          .map(|(window, _)| window)
          .skip(self.unlanded.len())
          .collect();
        self.pin(store, &rest)
      }
      Err(refused) => {
        self.landed(store);
        store.abandon_object(writing);
        Err(refused)
      }
    }
  }

  /// What its reads keep of the objects read lately, widened for the chains its pack carries: the deepest chain the
  /// push's source carried, and one more for its base, times its longest object so far
  /// ([`super::packed::Recent::budget_keeping`]), the growth charged to `admission`, the push's own. Refused room, it
  /// stays as it is: past what the admission grants, a chain's reads are rebuilt from its base, slower, never refused.
  pub fn widen_reading(&self, admission: &mut Admission) -> super::Widening {
    let wanted = super::packed::Recent::budget_keeping(
      self.deepest.saturating_add(1).saturating_mul(self.largest),
    );
    let mut reading = self.reading.borrow_mut();
    let have = crate::to_u64(reading.recent().budget());
    if wanted <= have {
      return super::Widening::Enough;
    }
    if admission.charge(wanted.saturating_sub(have)).is_err() {
      return super::Widening::Refused;
    }
    reading
      .recent()
      .set_budget(usize::try_from(wanted).unwrap_or(usize::MAX));
    super::Widening::Grown
  }

  /// The most bytes its reads may keep of the objects read lately ([`Push::widen_reading`]).
  pub fn reading_budget(&self) -> usize {
    self.reading.borrow_mut().recent().budget()
  }

  /// Keeps `bytes`, the object of type `kind` whose entry begins at `offset` in the push's pack, as read lately (taken
  /// whole, no copy): a delta resolved later starts from it.
  pub fn keep_read(&mut self, offset: u64, kind: Kind, bytes: Vec<u8>) {
    let place = self.own(offset);
    self.reading.get_mut().recent().keep(place, kind, bytes);
  }

  /// [`Push::keep_read`] of an object lent by its reader, whose buffer the reader reuses (main 01a20182's ruling of
  /// 2026-11-28 01:23): its bytes copied where they are kept.
  pub fn keep_read_lent(&mut self, offset: u64, kind: Kind, bytes: &[u8]) {
    let place = self.own(offset);
    self
      .reading
      .get_mut()
      .recent()
      .keep_lent(place, kind, bytes);
  }

  /// The bytes the push's reading keeps lately ([`super::packed::Recent`]).
  pub fn kept_lately(&self) -> usize {
    self.reading.borrow_mut().recent().bytes()
  }

  /// Where the entry at `offset` of the push's own pack is.
  fn own(&self, offset: u64) -> InPack {
    InPack {
      pack: OWN_PACK,
      len: self.pack_len,
      offset,
    }
  }

  /// The bytes of its own pack from `offset` to the end of the window holding them, in `store`: the put's windows while
  /// it is under way, the stored pack's once finished. None past what it put, or where that window is let go.
  fn own_piece<'s>(&'s self, store: &'s ContentStore, offset: u64) -> Option<Cow<'s, [u8]>> {
    if let Some((pack, len)) = self.stored_pack {
      return store.piece(&pack, len, offset);
    }
    store.writing_piece(self.pack.as_ref()?, offset)
  }

  /// The bytes of the object held under `id`: lent from the content store where it is one window there, else copied
  /// out of it; or read from the push's own pack where it lies (module docs), a REF_DELTA's base outside the push read
  /// from `outside` (the repository's). None where the push holds no such object.
  pub fn bytes<'s>(
    &'s self,
    store: &'s ContentStore,
    outside: &dyn Bases,
    id: &ObjectId,
  ) -> Option<Result<Cow<'s, [u8]>, PackedRefused>> {
    let held = self.object(id)?;
    Some(match held.at {
      HeldAt::Stored(content) => {
        stored_bytes(store, &content, held.len).ok_or(PackedRefused::Unread { at: 0 })
      }
      HeldAt::Pack(offset) => self.read_placed(store, outside, offset).map(Cow::Owned),
    })
  }

  /// Like [`Push::bytes`], also serving objects that arrived in this push's pack but were passed
  /// over because the repository already indexed them ([`Push::entry_at`]), reading directly from
  /// the push's in-RAM pack and recent cache rather than a let-go repository pack on disk.
  pub fn pack_bytes<'s>(
    &'s self,
    store: &'s ContentStore,
    outside: &dyn Bases,
    id: &ObjectId,
  ) -> Option<Result<Cow<'s, [u8]>, PackedRefused>> {
    if let Some(read) = self.bytes(store, outside, id) {
      return Some(read);
    }
    let &offset = self.passed_over.get(id)?;
    Some(self.read_placed(store, outside, offset).map(Cow::Owned))
  }

  /// Reads the object whose entry begins at `offset` in the push's pack. Its buffer is the reader's, handed over: an
  /// object's bytes are allocated once for the caller that takes them.
  fn read_placed(
    &self,
    store: &ContentStore,
    outside: &dyn Bases,
    offset: u64,
  ) -> Result<Vec<u8>, PackedRefused> {
    let bases = PushBases {
      push: self,
      store,
      outside,
    };
    let mut out = Vec::new();
    let mut reading = self.reading.borrow_mut();
    let source = PushSource { push: self, store };
    packed::read(
      &source,
      (self.own(offset), self.format),
      &bases,
      (&mut *reading, self.largest.max(store.room())),
      &mut out,
    )
    .map_err(|refused| match refused {
      PackedRefused::Away { pack, at, .. } if pack == OWN_PACK => match self.stored_pack {
        Some((stored, len)) => PackedRefused::Away {
          pack: stored,
          len,
          at,
        },
        None => PackedRefused::Unread { at },
      },
      other => other,
    })?;
    Ok(out)
  }

  /// Admits every object `entries` hands in, in order; how many were new to the push.
  pub fn admit_all<N, E>(
    &mut self,
    store: &mut ContentStore,
    naming: &N,
    entries: &mut E,
  ) -> Result<u64, PushRefused<E::Refused>>
  where
    N: Naming<Id = ObjectId, Refused = NameRefused>,
    E: Entries,
  {
    let mut new: u64 = 0;
    while let Some(next) = entries.next_entry() {
      let incoming = next.map_err(PushRefused::Source)?;
      if self.admit(store, naming, incoming)?.1 == Admitted::New {
        new = new.saturating_add(1);
      }
    }
    Ok(new)
  }

  /// Records an admitted annotated tag's target object id and declared target kind when it parses
  /// cleanly; returns `false` on any malformed tag so direct reachability fails closed.
  fn read_tag(&mut self, id: ObjectId, content: &[u8], room: u64) -> bool {
    if let Ok(tag) = crate::objects::tag::Tag::parse(content, &mut Admission::new(room))
      && let Some(target) = tag.object(self.format)
    {
      self.tags.insert(id, (target, tag.kind()));
      return true;
    }
    false
  }

  /// Updates direct reachability tracking for one newly admitted object whose full bytes passed
  /// through [`Push::admit`] or [`Push::admit_placed`]. Fails closed to
  /// [`ReachabilityState::Unproven`] on any malformed tree/tag, room overflow, or post-decision
  /// admission.
  fn note_direct_object(&mut self, kind: Kind, content: &[u8], room: u64, tag_ok: bool) {
    let ReachabilityState::Tracking(direct) = &mut self.reachability else {
      self.reachability = ReachabilityState::Unproven;
      return;
    };
    direct.room = direct.room.max(room);
    let ok = match kind {
      Kind::Tree => direct.record_tree(content, self.format, room),
      Kind::Tag => tag_ok,
      Kind::Commit | Kind::Blob => true,
    };
    if !ok {
      self.reachability = ReachabilityState::Unproven;
    }
  }

  /// The target object id of an admitted annotated tag, if parsed at admission.
  pub(crate) fn tag_target(&self, id: &ObjectId) -> Option<ObjectId> {
    self.tags.get(id).map(|(target, _)| *target)
  }

  /// What the held object `id` names, as its admission read it: none for an object the push does not hold, or no longer
  /// does ([`Push::release_holds`]), and for a tag git's parser refused.
  pub(crate) fn names(&self, id: &ObjectId) -> Option<Names> {
    if let Some(target) = self.tag_target(id) {
      return Some(Names::Tag { target });
    }
    if let Some(commit) = self.commits.by_id.get(id) {
      return Some(Names::Commit {
        tree: commit.tree,
        first_parent: self.commit_parents(commit).first().copied(),
      });
    }
    match kind_of(self.object(id)?.number)? {
      Kind::Tree => Some(Names::Tree),
      Kind::Blob => Some(Names::Blob),
      Kind::Commit | Kind::Tag => None,
    }
  }

  /// Pre-parsed connectivity metadata for admitted commit or tag `id`, avoiding pack re-inflation
  /// and header re-parsing during connectivity checks.
  pub fn pushed_meta(&self, id: &ObjectId) -> Option<crate::unpack::PushedMeta<'_>> {
    if let Some(commit) = self.commits.by_id.get(id) {
      return Some(crate::unpack::PushedMeta::Commit {
        tree: commit.tree,
        parents: self.commit_parents(commit),
      });
    }
    if let Some((target, Some(kind))) = self.tags.get(id) {
      return Some(crate::unpack::PushedMeta::Tag {
        target: *target,
        kind: *kind,
      });
    }
    None
  }

  /// Whether this push holds any object admitted loose (outside a pack) in its quarantine.
  pub(crate) fn has_loose(&self) -> bool {
    !self.quarantine.is_empty()
  }

  /// Reads a commit's tree, parents and committer's date, within an admission of the store's room.
  fn read_commit<R>(
    &mut self,
    id: ObjectId,
    content: &[u8],
    room: u64,
  ) -> Result<(), PushRefused<R>> {
    let bad = || PushRefused::BadCommit { id };
    let commit = Commit::parse(content, &mut Admission::new(room)).map_err(|_| bad())?;
    let tree = commit.tree(self.format).ok_or_else(bad)?;
    let parents = CommitParents::from_iter(commit.parents(self.format));
    let date = commit
      .committer()
      .and_then(|line| Ident::parse(line).ok())
      .map(|ident| ident.seconds)
      .ok_or_else(bad)?;
    self.append_commit(id, tree, parents.as_slice(), date)
  }

  /// The objects held.
  pub fn len(&self) -> usize {
    self.quarantine.len().saturating_add(self.placed.len())
  }

  /// Whether no object is held.
  pub fn is_empty(&self) -> bool {
    self.quarantine.is_empty() && self.placed.is_empty()
  }

  /// The deepest delta chain the push's source carried.
  pub fn deepest(&self) -> u64 {
    self.deepest
  }

  /// Hands the push a delta chain `depth` deep that its source carried, as a push's record names it (A-662,
  /// `slates-server`'s `vcs_store`): a push replayed from a record holding no object (a later ref of a push without
  /// `atomic`, whose first commit took every object, or a push whose objects another push committed first) carries
  /// its pack's chain to the store's learned depth at its commit, as the live push did.
  pub fn carried(&mut self, depth: u64) {
    self.deepest = self.deepest.max(depth);
  }

  /// Whether the push is sealed: every commit's generation number is known.
  pub fn is_sealed(&self) -> bool {
    self.sealed
  }

  /// The kind, root content and length of the object held under `id`: what a push's record names an object by, its
  /// bytes read back from its root when the record is written (A-662, `slates-server`'s `vcs_store::record`).
  pub fn object(&self, id: &ObjectId) -> Option<HeldObject> {
    if let Some(placed) = self.placed.get(id) {
      return Some(placed.held());
    }
    let (number, content, len) = self.quarantine.object(id.as_bytes())?;
    Some(HeldObject {
      number,
      len,
      identity: content,
      at: HeldAt::Stored(content),
    })
  }

  /// The commits held, with what was read of each: none while they are numbered beside the push
  /// ([`Push::take_commits`]).
  pub(crate) fn commits(&self) -> &Commits {
    &self.commits
  }

  /// Takes the commits out, for another thread to number them while the push is staged as far as it goes without them:
  /// [`Push::seal_with`] brings them back.
  pub(crate) fn take_commits(&mut self) -> Commits {
    core::mem::take(&mut self.commits)
  }

  /// The commits held and the parents they name, all together: what their rows' parts take.
  pub(crate) fn commit_parts(&self) -> (usize, usize) {
    (self.commits.by_id.len(), self.parents_held)
  }

  /// Seals the push with every commit's generation number looked up via `generation_of`, finalizing
  /// exact zero-indegree reachability when every admitted object entered through direct full-byte
  /// admission ([`Push::admit`] / [`Push::admit_placed`]).
  pub(crate) fn seal_with_lookup(&mut self, generation_of: impl Fn(&ObjectId) -> u64) {
    let mut commits = self.take_commits();
    commits.number(generation_of);
    self.seal_with(commits);
  }

  /// [`Push::seal_with_lookup`] of `commits`, the push's own, numbered apart from it ([`Push::take_commits`]).
  pub(crate) fn seal_with(&mut self, commits: Commits) {
    self.commits = commits;
    if let ReachabilityState::Tracking(direct) = &self.reachability {
      let computed = self.finish_direct_reachability(direct);
      self.reachability = ReachabilityState::Decided(computed);
    }
    self.sealed = true;
  }

  /// Derives exact zero-indegree DAG reachability over every held object (quarantine + placed)
  /// from commit, tag, and direct tree edges captured during admission.
  fn finish_direct_reachability(&self, direct: &DirectReachability) -> PushReachability {
    if self.is_empty() {
      return PushReachability::Roots(Vec::new());
    }
    let mut ids = Vec::with_capacity(self.len());
    for (id, _) in self.held() {
      if ids.last() != Some(&id) {
        ids.push(id);
      }
    }
    let words = ids.len().div_ceil(BITSET_WORD_BITS);
    let mut referenced = vec![0_u64; words];
    let mut mark = |target: &ObjectId| {
      if let Ok(index) = ids.binary_search(target) {
        mark_bit(&mut referenced, index);
      }
    };
    for arrived in self.commits.by_id.values() {
      mark(&arrived.tree);
      for parent in self.commit_parents(arrived) {
        mark(parent);
      }
    }
    for (target, _) in self.tags.values() {
      mark(target);
    }
    for target in &direct.tree_targets {
      mark(target);
    }
    collect_unreferenced_roots(&ids, &referenced, direct.room)
  }

  /// Iterates placed pack objects strictly after `after` (from the start when `None`) in `ObjectId`
  /// order, returning `(id, number, len, offset, precomputed_entry)` without per-item tree descents.
  pub(crate) fn placed_after(
    &self,
    after: Option<&ObjectId>,
  ) -> impl Iterator<Item = PlacedRecord> + '_ {
    self.placed.after(after).map(|(id, placed)| {
      (
        *id,
        placed.number,
        placed.len,
        placed.offset,
        self.decode_entry(placed),
      )
    })
  }

  /// The ids of the pack's objects strictly after `after` (from the start when `None`), in their order, each with its
  /// type's number: what finding the new ones reads of them.
  pub(crate) fn placed_kinds_after(
    &self,
    after: Option<&ObjectId>,
  ) -> impl Iterator<Item = (ObjectId, u8)> + '_ {
    self
      .placed
      .after(after)
      .map(|(id, placed)| (*id, placed.number))
  }

  /// An order of the pack's objects to make a part at a time, where they are too many to sort at the first read of them
  /// in order: none where one is made already, or where they are fewer than the buckets would be.
  pub(super) fn placed_to_order(&self) -> Option<RadixOrder> {
    let unmade = self.placed.order.get().is_none();
    (unmade && self.placed.len() > RADIX_BUCKETS).then(RadixOrder::new)
  }

  /// Scatters up to `most` more of the pack's objects into `order`, and how many it scattered.
  pub(super) fn scatter_placed(&self, order: &mut RadixOrder, most: usize) -> usize {
    order.scatter(&self.placed.items, most)
  }

  /// Takes `order`, the places of every object of the pack in the order of their ids ([`sorted_places`]); one of
  /// another count is passed over, for the first read in order to make.
  pub(super) fn set_placed_order(&mut self, order: Vec<u32>) {
    if order.len() == self.placed.len() {
      self.placed.order = OnceCell::from(order);
    }
  }

  /// Every object held, in its ids' order.
  pub(crate) fn held(&self) -> impl Iterator<Item = (ObjectId, HeldObject)> + '_ {
    let mut after = None;
    core::iter::from_fn(move || {
      let next = self.held_after(after.as_ref())?;
      after = Some(next.0);
      Some(next)
    })
  }

  /// The first object held whose id is after `after` (the first for none), as [`Push::held`] answers it (A-722 part 4):
  /// the first of the pack's and the content store's.
  pub(crate) fn held_after(&self, after: Option<&ObjectId>) -> Option<(ObjectId, HeldObject)> {
    let placed = self
      .placed
      .after(after)
      .next()
      .map(|(id, placed)| (*id, placed.held()));
    let stored = self
      .quarantine
      .object_after(after.map(ObjectId::as_bytes))
      .and_then(|(id, number, content, len)| {
        let id = ObjectId::from_bytes(self.format, id)?;
        let at = HeldAt::Stored(content);
        Some((
          id,
          HeldObject {
            number,
            len,
            identity: content,
            at,
          },
        ))
      });
    match (placed, stored) {
      (Some(placed), Some(stored)) => Some(if placed.0 <= stored.0 { placed } else { stored }),
      (placed, stored) => placed.or(stored),
    }
  }

  /// Whether the push holds an object of its own pack.
  pub fn has_placed(&self) -> bool {
    !self.placed.is_empty()
  }

  /// Notes whether this push's incoming pack resolved any `REF_DELTA` against an external base
  /// outside the packfile (thin pack).
  pub fn note_external_ref_deltas(&mut self, external: bool) {
    self.has_external_ref_deltas |= external;
  }

  /// Records the exact zero-indegree DAG reachability summary proven for this push's new objects.
  pub fn set_reachability(&mut self, reachability: PushReachability) {
    self.reachability = ReachabilityState::Decided(reachability);
  }

  /// The exact zero-indegree DAG reachability summary proven for this push's new objects.
  pub fn reachability(&self) -> &PushReachability {
    match &self.reachability {
      ReachabilityState::Decided(reachability) => reachability,
      ReachabilityState::Tracking(_) | ReachabilityState::Unproven => &HAS_UNREACHABLE,
    }
  }

  /// Entry count declared in this push's 12-byte packfile header, falling back to `entries.len()`.
  fn pack_entry_count(&self) -> u64 {
    if self.pack_header_len < PACK_HEADER_LEN {
      return crate::to_u64(self.entries.len());
    }
    let count_bytes: [u8; PACK_COUNT_LEN] = self
      .pack_header
      .get(PACK_COUNT_OFFSET..PACK_HEADER_LEN)
      .and_then(|slice| slice.try_into().ok())
      .unwrap_or([0; PACK_COUNT_LEN]);
    u64::from(u32::from_be_bytes(count_bytes))
  }

  /// Stored pack identity and immutable [`PackMeta`] once [`Push::finish_pack`] has finalized it.
  pub fn pack_meta(&self) -> Option<(ContentId, PackMeta)> {
    let (pack, len) = self.stored_pack?;
    Some((
      pack,
      PackMeta {
        len,
        entry_count: self.pack_entry_count(),
        has_external_ref_deltas: self.has_external_ref_deltas,
      },
    ))
  }

  /// Begins a stepped 1-bit-per-object zero-indegree reachability scan over this push's newly
  /// placed objects (used by deterministic replay recovery).
  pub fn reachability_scan(&self, room: u64) -> PushReachabilityScan {
    let ids: Vec<ObjectId> = self.placed.keys().copied().collect();
    let words = ids.len().div_ceil(BITSET_WORD_BITS);
    let mut scan = PushReachabilityScan {
      ids,
      referenced: vec![0_u64; words],
      trees: self
        .placed
        .after(None)
        .filter(|(_, placed)| super::kind_of(placed.number) == Some(Kind::Tree))
        .map(|(id, _)| *id)
        .collect(),
      next_tree: 0,
      room,
      failed: false,
    };
    for arrived in self.commits.by_id.values() {
      scan.mark_target(&arrived.tree);
      for parent in self.commit_parents(arrived) {
        scan.mark_target(parent);
      }
    }
    for (target, _) in self.tags.values() {
      scan.mark_target(target);
    }
    scan
  }

  /// Computes exact zero-indegree DAG reachability over this push's newly placed objects directly
  /// from already-inflated unpacked objects (used by single-pass `replay_pack` without re-reading
  /// trees from the pack).
  pub fn reachability_from_objects(
    &self,
    objects: &[crate::unpack::Object],
    room: u64,
  ) -> PushReachability {
    let mut scan = self.reachability_scan(room);
    for object in objects {
      if object.kind != Kind::Tree || !self.placed.contains_key(&object.id) {
        continue;
      }
      if !mark_tree_object_edges(&mut scan, &object.content, self.format) {
        return PushReachability::HasUnreachable;
      }
    }
    scan.finish()
  }

  /// Where the object held under `id` is in the content store: its own content, for one held whole; where its entry
  /// lies in the push's pack once the staging has put the pack there ([`Push::finish_pack`]); none before.
  pub(crate) fn stored(&self, id: &ObjectId) -> Option<StoredAt> {
    match self.placed.get(id) {
      Some(placed) => {
        let (pack, len) = self.stored_pack?;
        Some(StoredAt::InPack(InPack {
          pack,
          len,
          offset: placed.offset,
        }))
      }
      None => self
        .quarantine
        .object(id.as_bytes())
        .map(|(_, content, _)| StoredAt::Whole(content)),
    }
  }

  /// Notes that the entry beginning at `offset` of the push's pack holds `id`, an object the repository holds already and
  /// the push passes over (A-864): so the entry before it is known to end there, and a delta against it is named.
  pub fn entry_at(&mut self, offset: u64, id: ObjectId) {
    self.entries.insert(offset, id);
    self.passed_over.entry(id).or_insert(offset);
  }

  /// The starting offset and raw byte length of placed object `id`'s entry in the push's pack.
  fn entry_span(&self, id: &ObjectId) -> Option<(u64, u64)> {
    let offset = self.placed.get(id)?.offset;
    let trailer = self
      .pack_len
      .checked_sub(crate::to_u64(self.format.raw_len()))?;
    let end = self.entries.next_offset_after(offset).unwrap_or(trailer);
    let raw_len = end.checked_sub(offset)?;
    Some((offset, raw_len))
  }

  /// Resolves the base object id named by `representation` within the push's pack, paired with
  /// whether it is a `REF_DELTA` whose base lies outside the packfile.
  fn entry_base(
    &self,
    representation: crate::entry::Representation,
  ) -> Option<(Option<ObjectId>, bool)> {
    match representation {
      crate::entry::Representation::Whole(_) => Some((None, false)),
      crate::entry::Representation::OfsDelta { base } => {
        Some((Some(*self.entries.get(base)?), false))
      }
      crate::entry::Representation::RefDelta { base } => {
        let external = !self.placed.contains_key(&base) && !self.passed_over.contains_key(&base);
        Some((Some(base), external))
      }
    }
  }

  /// What a row keeps of placed object `id`'s entry in the push's pack (A-864, `rows::PackedRow`): its raw length, to the
  /// next entry or the pack's trailer; the CRC32 of those raw bytes; for a delta, the object it is a delta against
  /// (an offset delta's by the entry it names, a reference delta's by its name); and whether a `REF_DELTA` names an
  /// external base outside the packfile. Returns `Err(waited)` when any window spanning `[offset, end)` (header or
  /// body) is let go in the content store, and `Ok(None)` for an unplaced object or genuinely missing/malformed pack
  /// bytes.
  pub(crate) fn entry_of(
    &self,
    store: &ContentStore,
    id: &ObjectId,
  ) -> Result<Option<PackEntry>, packed::Waited> {
    let Some(placed) = self.placed.get(id) else {
      return Ok(None);
    };
    let entry = self.decode_entry(placed);
    self.entry_of_placed(store, id, placed.offset, entry)
  }

  /// Resolves [`PackEntry`] for a known placed entry `(id, offset, precomputed)`: serves directly
  /// from `precomputed` without reading pack windows or re-hashing raw bytes, while preserving
  /// let-go window detection on landed packs and fallback computation for callers that did not
  /// unpack through `unpack::Reader`.
  pub(crate) fn entry_of_placed(
    &self,
    store: &ContentStore,
    id: &ObjectId,
    offset: u64,
    precomputed: Option<PackEntry>,
  ) -> Result<Option<PackEntry>, packed::Waited> {
    let resolved = match precomputed {
      Some(entry) => {
        if self.unlanded.is_empty()
          && let Some((pack, len)) = self.stored_pack
        {
          self.check_pack_span_resident(store, pack, len, offset, entry.raw_len)?;
        }
        self
          .precomputed_entry_crcs
          .set(self.precomputed_entry_crcs.get().saturating_add(1));
        entry
      }
      None => {
        let Some(computed) = self.compute_entry_of(store, id)? else {
          return Ok(None);
        };
        computed
      }
    };
    #[cfg(test)]
    let resolved = PackEntry {
      crc: resolved.crc ^ u32::from(MISKEEP_NEXT_CRC.with(|next| next.replace(false))),
      ..resolved
    };
    Ok(Some(resolved))
  }

  /// Checks whether any window spanning `[offset, offset + raw_len)` of a landed (unpinned)
  /// stored pack has been let go, returning `Err(Waited)` on the first away window.
  fn check_pack_span_resident(
    &self,
    store: &ContentStore,
    pack: ContentId,
    len: u64,
    offset: u64,
    raw_len: u64,
  ) -> Result<(), packed::Waited> {
    let window = crate::to_u64(store.window()).max(1);
    let end = offset.saturating_add(raw_len).min(len);
    let mut at = offset;
    while at < end {
      if store.away(&pack, len, at) {
        return Err(packed::Waited {
          pack,
          len,
          offset: at,
        });
      }
      let next = at
        .checked_div(window)
        .unwrap_or(0)
        .saturating_add(1)
        .saturating_mul(window);
      if next <= at {
        break;
      }
      at = next;
    }
    Ok(())
  }

  /// Fallback computation of [`PackEntry`] by reading the entry's header and hashing its raw pack
  /// bytes for callers that admitted placed objects without unpack-time metadata.
  fn compute_entry_of(
    &self,
    store: &ContentStore,
    id: &ObjectId,
  ) -> Result<Option<PackEntry>, packed::Waited> {
    let Some((offset, raw_len)) = self.entry_span(id) else {
      return Ok(None);
    };
    let push_source = PushSource { push: self, store };
    let (source, place): (&dyn PackSource, InPack) = match self.stored_pack {
      Some((pack, len)) => (store, InPack { pack, len, offset }),
      None => (&push_source, self.own(offset)),
    };
    let Some(header) = read_entry_header(source, place, raw_len, self.format)? else {
      return Ok(None);
    };
    let Some((base, external_ref)) = self.entry_base(header.representation) else {
      return Ok(None);
    };
    let crc = match packed::raw_crc(source, place, raw_len) {
      Ok(crc) => crc,
      Err(refused) => return refused.waited().map_or(Ok(None), Err),
    };
    Ok(Some(PackEntry {
      raw_len,
      crc,
      base,
      external_ref,
    }))
  }

  /// The longest object of the push's own pack.
  pub(crate) fn largest(&self) -> u64 {
    self.largest
  }

  /// The pack as the staging put it in the content store, held by the push: its identity and length.
  pub fn stored_pack(&self) -> Option<(ContentId, u64)> {
    self.stored_pack
  }

  /// Gives back the push's holds once its objects' rows hold them, leaving the push empty: the stored pack's one hold,
  /// whatever its objects' count, and each object held whole. Its maps by object (its commits, its objects' places,
  /// its pack's entries) are given up whole, not freed, to be freed after the landing's step ([`Shedding`]).
  pub(crate) fn release_holds(&mut self, store: &mut ContentStore) -> Result<(), ContentRefused> {
    self.shedding.commits = self.take_commits().by_id;
    self.shedding.tags = core::mem::take(&mut self.tags);
    self.shedding.placed = core::mem::take(&mut self.placed).items;
    self.shedding.entries = core::mem::take(&mut self.entries).into_vec();
    self.shedding.passed_over = core::mem::take(&mut self.passed_over);
    self.shedding.delta_bases = core::mem::take(&mut self.delta_bases);
    self.shedding.large_raw_lens = core::mem::take(&mut self.large_raw_lens);
    self.parents_held = 0;
    let placed = self.release_placed(store);
    self.quarantine.abandon(store).and(placed)
  }

  /// Gives back the stored pack's hold and lets go of the pack, its objects, their order and its reading.
  fn release_placed(&mut self, store: &mut ContentStore) -> Result<(), ContentRefused> {
    // Unpinned before its holds go: an unpin after a window's last release would find no count, or a later pinner's.
    self.landed(store);
    let given = match self.stored_pack.take() {
      Some((identity, _)) => store.release(&identity).map(drop),
      None => Ok(()),
    };
    // A put not yet finished (a push refused or abandoned before its staging) is given back: nothing is named.
    if let Some(writing) = self.pack.take() {
      store.abandon_object(writing);
    }
    self.pack_len = 0;
    self.pack_header_len = 0;
    self.placed = PlacedObjects::default();
    self.entries = PackEntries::default();
    self.passed_over = BTreeMap::new();
    self.delta_bases = BTreeMap::new();
    self.large_raw_lens = BTreeMap::new();
    // Discharge `recent` before resetting `Scratch` so its `ContentStore` charge is never leaked.
    self.release_recent(store);
    *self.reading.get_mut() = Scratch::default();
    given
  }

  /// The entries its maps by object hold now: its commits, its tags, its objects' places, its pack's entries, and its passed-over objects.
  #[cfg(test)]
  pub(crate) fn held_entries(&self) -> u64 {
    crate::to_u64(
      self
        .commits
        .by_id
        .len()
        .saturating_add(self.tags.len())
        .saturating_add(self.placed.len())
        .saturating_add(self.entries.len())
        .saturating_add(self.passed_over.len())
        .saturating_add(self.delta_bases.len())
        .saturating_add(self.large_raw_lens.len()),
    )
  }

  /// Takes what its landing gave up to be freed after the landing's step ([`Shedding`]), for its owner to free a slice
  /// a turn; dropped with the push otherwise.
  pub fn take_shedding(&mut self) -> Shedding {
    core::mem::take(&mut self.shedding)
  }

  /// Notes that its landing gave its objects the positions `given`, and keeps `positions`, each object's, to be freed
  /// with the rest the landing gave up ([`Shedding`]). A later ref's landing of the same push gives none, and changes
  /// nothing noted.
  pub(crate) fn landed_at(&mut self, given: core::ops::Range<u64>, positions: PositionMap) {
    if !positions.is_empty() {
      self.given = given;
    }
    self.shedding.positions = Some(positions.into_iter());
  }

  /// Forgets the positions its landing gave its objects ([`Push::landed_at`]): the landing was rolled back, and the
  /// repository, made again from its log, gives them to whatever lands next.
  pub fn forget_landing(&mut self) {
    self.given = 0..0;
  }

  /// Whether its landing gave one of its objects `position`.
  pub(crate) fn gave(&self, position: u64) -> bool {
    self.given.contains(&position)
  }

  /// The rows staged, if the push was staged.
  pub(crate) fn staged(&self) -> Option<&Staged> {
    self.staged.as_ref()
  }

  /// Keeps `staged` as the push's rows (A-722 part 3).
  pub(crate) fn set_staged(&mut self, staged: Staged) {
    self.staged = Some(staged);
  }

  /// The rows staged, taken: a landing adopts them or gives them back.
  pub(crate) fn take_staged(&mut self) -> Option<Staged> {
    self.staged.take()
  }

  /// Charges `store` for the objects the push keeps read lately as they stand ([`super::packed::Recent::true_up`],
  /// A-861): run after each turn of its admission.
  pub fn true_up_recent(&mut self, store: &mut ContentStore) {
    self.reading.get_mut().recent().true_up(store);
  }

  /// Gives back the objects the push keeps read lately and their charge on `store` (A-861): what its landing and its
  /// abandoning run.
  pub fn release_recent(&mut self, store: &mut ContentStore) {
    self.reading.get_mut().recent().release(store);
  }

  /// Releases buffers only needed while unpacking and checking the incoming pack once the push
  /// enters sealing: always drops `recent` (discharging its `ContentStore` hold), and when every
  /// object in the pack was already indexed by the repository (`!has_placed() && !has_loose()`),
  /// drops the raw pack bytes, entry maps, and read scratch immediately so concurrent pushes that
  /// introduce no new objects hold zero pack memory while awaiting turns, homing, or landing.
  pub fn trim_for_sealing(&mut self, store: &mut ContentStore) {
    self.release_recent(store);
    if self.placed.is_empty() && self.quarantine.is_empty() {
      self.landed(store);
      if let Some(writing) = self.pack.take() {
        store.abandon_object(writing);
      }
      self.pack_len = 0;
      self.pack_header_len = 0;
      self.entries = PackEntries::default();
      self.passed_over = BTreeMap::new();
      self.delta_bases = BTreeMap::new();
      self.large_raw_lens = BTreeMap::new();
      *self.reading.get_mut() = Scratch::default();
    }
  }

  /// Gives back every hold the push took, its staged rows' included, leaving nothing behind.
  pub fn abandon(mut self, store: &mut ContentStore) -> Result<(), ContentRefused> {
    self.release_recent(store);
    let staged = self.staged.take().map(|staged| staged.fork.release(store));
    let placed = self.release_placed(store);
    let quarantine = self.quarantine.abandon(store).and(placed);
    match staged {
      Some(Err(slates_vcs::IndexRefused::Content(refused))) => quarantine.and(Err(refused)),
      _ => quarantine,
    }
  }
}

/// A refusal of holding the named object `id`, in the push's terms.
fn held_refused<R>(refused: AdmitRefused<Infallible>, id: ObjectId) -> PushRefused<R> {
  match refused {
    AdmitRefused::Content(content) => PushRefused::Content(content),
    AdmitRefused::Collision { .. } => PushRefused::Collision { id },
    AdmitRefused::IdMismatch { .. } => PushRefused::IdMismatch { id },
    AdmitRefused::NotNamed { reason, .. } => match reason {},
  }
}

impl Placed {
  /// As the push answers a held object.
  fn held(&self) -> HeldObject {
    HeldObject {
      number: self.number,
      len: self.len,
      identity: self.identity,
      at: HeldAt::Pack(self.offset),
    }
  }
}

/// Where an object is in the content store (A-722's record v4): its own content, held whole; or where its entry lies in
/// a pack held as one content.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoredAt {
  /// Its own content: its root.
  Whole(ContentId),
  /// An entry of a pack.
  InPack(InPack),
}

/// Where a push's objects are read from: its own pack, and the packs the repository holds in the content store, which
/// a thin pack's REF_DELTA base may lie in (A-722's record v4), each by its identity.
struct PushSource<'a> {
  push: &'a Push,
  store: &'a ContentStore,
}

/// Reads a non-empty piece of `place` at `at` from `source`, returning `Err(Waited)` when that
/// window is let go in the content store and `Ok(None)` when genuinely unread/missing.
fn piece_or_away<'s>(
  source: &'s dyn PackSource,
  place: InPack,
  at: u64,
) -> Result<Option<Cow<'s, [u8]>>, packed::Waited> {
  match source.piece(&place.pack, place.len, at) {
    Some(piece) if !piece.is_empty() => Ok(Some(piece)),
    _ if source.away(&place.pack, place.len, at) => Err(packed::Waited {
      pack: place.pack,
      len: place.len,
      offset: at,
    }),
    _ => Ok(None),
  }
}

/// Reads and parses the pack entry header spanning `[place.offset, place.offset + raw_len)`,
/// propagating `Err(Waited)` if any window carrying the header bytes is let go.
fn read_entry_header(
  source: &dyn PackSource,
  place: InPack,
  raw_len: u64,
  format: ObjectFormat,
) -> Result<Option<crate::entry::Header>, packed::Waited> {
  let longest = crate::to_u64(crate::entry::longest_header(format)).min(raw_len);
  let mut head = Vec::new();
  while crate::to_u64(head.len()) < longest {
    let at = place.offset.saturating_add(crate::to_u64(head.len()));
    let Some(piece) = piece_or_away(source, place, at)? else {
      return Ok(None);
    };
    let want = usize::try_from(longest)
      .unwrap_or(usize::MAX)
      .saturating_sub(head.len());
    head.extend_from_slice(piece.get(..want).unwrap_or(&piece));
  }
  let mut admission = Admission::new(u64::MAX);
  Ok(
    crate::entry::read(&head, place.offset, format, &mut admission)
      .ok()
      .flatten()
      .map(|(header, _)| header),
  )
}

impl PackSource for PushSource<'_> {
  fn piece(&self, pack: &ContentId, len: u64, offset: u64) -> Option<Cow<'_, [u8]>> {
    if *pack == OWN_PACK {
      return self.push.own_piece(self.store, offset);
    }
    self.store.piece(pack, len, offset)
  }

  fn away(&self, pack: &ContentId, len: u64, offset: u64) -> bool {
    if *pack == OWN_PACK {
      return self
        .push
        .stored_pack
        .is_some_and(|(stored, stored_len)| self.store.away(&stored, stored_len, offset));
    }
    self.store.away(pack, len, offset)
  }
}

/// Where a REF_DELTA's base is for an object of the push's pack: an entry of the pack, an object the push holds in the
/// content store, else outside the push.
struct PushBases<'a> {
  push: &'a Push,
  store: &'a ContentStore,
  outside: &'a dyn Bases,
}

impl Bases for PushBases<'_> {
  fn locate(&self, id: &ObjectId, whole: &mut Vec<u8>, room: u64) -> Option<Base> {
    let Some(held) = self.push.object(id) else {
      return self.outside.locate(id, whole, room);
    };
    match held.at {
      HeldAt::Pack(offset) => Some(Base::InPack(self.push.own(offset))),
      HeldAt::Stored(content) => {
        if held.len > room {
          return None;
        }
        let bytes = stored_bytes(self.store, &content, held.len)?;
        whole.clear();
        whole.extend_from_slice(&bytes);
        Some(Base::Whole(super::kind_of(held.number)?))
      }
    }
  }
}

/// The bytes of the content `len` bytes long at `content`: lent where the store holds it as one window, else assembled.
pub fn stored_bytes<'s>(
  store: &'s ContentStore,
  content: &ContentId,
  len: u64,
) -> Option<Cow<'s, [u8]>> {
  let mut windows = store.windows(content);
  if let (Some(Ok(window)), None) = (windows.next(), windows.next())
    && u64::try_from(window.len()).ok() == Some(len)
  {
    return Some(window);
  }
  store.object_bytes(content, len).map(Cow::Owned)
}

#[cfg(test)]
mod tests {
  use std::borrow::Cow;
  use std::cell::Cell;
  use std::collections::BTreeMap;
  use std::convert::Infallible;

  use slates_vcs::ContentStore;

  use super::{Incoming, MISKEEP_NEXT_CRC, PackEntry, PrecomputedPlaced, Push};
  use crate::Admission;
  use crate::delta::{self, Sizes};
  use crate::entry::{self, Header, Representation};
  use crate::object_name::{Kind, ObjectFormat, ObjectId};
  use crate::out::Out;
  use crate::receive::verify_unpacked;
  use crate::store::Repository;
  use crate::store::hook_view::Quantum;
  use crate::store::learn::Clock;
  use crate::unpack::{self, Contents, DeferredBatch, Keep, NoIndex, ObjectRef, Outside, Reader};

  /// Shape: test content store budget for CRC oracle and staging pacing tests.
  const TEST_BUDGET: u64 = 16 << 20;

  /// Shape: small window so pack entries straddle window boundaries in CRC oracle tests.
  const TEST_WINDOW: usize = 256;

  /// Shape: synthetic ticking clock step (ns) for adaptive staging pacing tests.
  const TEST_TICK_NS: u64 = 1;

  /// Shape: multi-unit quantum (ns) for adaptive staging pacing comparison.
  const TEST_ADAPTIVE_QUANTUM_NS: u64 = 50;

  /// Captured real stock-git push packs (whole, `OFS_DELTA`, `REF_DELTA`, thin deltas).
  const CAPTURED_PUSHES: [(&str, &[u8], &[u8]); 6] = [
    (
      "create",
      include_bytes!("../../fixtures/push/create.request.bin"),
      include_bytes!("../../fixtures/push/create.before.pack"),
    ),
    (
      "update",
      include_bytes!("../../fixtures/push/update.request.bin"),
      include_bytes!("../../fixtures/push/update.before.pack"),
    ),
    (
      "non-ff",
      include_bytes!("../../fixtures/push/non-ff.request.bin"),
      include_bytes!("../../fixtures/push/non-ff.before.pack"),
    ),
    (
      "atomic",
      include_bytes!("../../fixtures/push/atomic.request.bin"),
      include_bytes!("../../fixtures/push/atomic.before.pack"),
    ),
    (
      "hidden",
      include_bytes!("../../fixtures/push/hidden.request.bin"),
      include_bytes!("../../fixtures/push/hidden.before.pack"),
    ),
    (
      "fsck",
      include_bytes!("../../fixtures/push/fsck.request.bin"),
      include_bytes!("../../fixtures/push/fsck.before.pack"),
    ),
  ];

  /// Outside base objects indexed by id for thin-pack CRC oracle tests.
  type OutsideMap = BTreeMap<ObjectId, (Kind, Vec<u8>)>;

  /// Captured unpack entry fields recorded by [`OracleSite`].
  struct OracleEntry {
    offset: u64,
    stored: u64,
    crc: u32,
    kind: Kind,
    id: ObjectId,
    base: Option<ObjectId>,
    depth: u64,
    content: Vec<u8>,
  }

  /// In-memory keeper + outside-base site for unpack CRC oracle tests.
  struct OracleSite {
    outside: OutsideMap,
    kept: BTreeMap<ObjectId, Vec<u8>>,
    entries: Vec<OracleEntry>,
  }

  impl Outside for OracleSite {
    fn object(&self, id: &ObjectId) -> Option<(Kind, &[u8])> {
      self.outside.get(id).map(|(k, b)| (*k, b.as_slice()))
    }
  }

  impl Contents for OracleSite {
    fn content(&self, _at: usize, id: &ObjectId) -> Option<Cow<'_, [u8]>> {
      self.kept.get(id).map(|b| Cow::Borrowed(b.as_slice()))
    }
  }

  impl Keep for OracleSite {
    fn keep(
      &mut self,
      _at: usize,
      object: ObjectRef<'_>,
      hold: crate::Hold,
      admission: &mut Admission,
    ) -> Result<(), unpack::Refusal> {
      self.kept.insert(object.id, object.content.to_vec());
      self.entries.push(OracleEntry {
        offset: object.offset,
        stored: object.stored,
        crc: object.crc,
        kind: object.kind,
        id: object.id,
        base: object.chain.map(|c| c.base),
        depth: object.chain.map_or(0, |c| c.depth),
        content: object.content.to_vec(),
      });
      admission.release(hold);
      Ok(())
    }

    fn release(&mut self, hold: crate::Hold, admission: &mut Admission) {
      admission.release(hold);
    }
  }

  /// Counting clock that advances by `TEST_TICK_NS` on every call and records total samples.
  struct CountingClock {
    now: u64,
    calls: Cell<u64>,
  }

  impl CountingClock {
    fn new() -> Self {
      Self {
        now: 0,
        calls: Cell::new(0),
      }
    }
  }

  impl Clock for CountingClock {
    fn now_ns(&mut self) -> u64 {
      let current = self.now;
      self.now = self.now.saturating_add(TEST_TICK_NS);
      self.calls.set(self.calls.get().saturating_add(1));
      current
    }
  }

  fn extract_pack(request: &[u8]) -> &[u8] {
    let at = request
      .windows(4)
      .position(|magic| magic == b"PACK")
      .unwrap();
    &request[at..]
  }

  struct EmptyOutside;

  impl Outside for EmptyOutside {
    fn object(&self, _id: &ObjectId) -> Option<(Kind, &[u8])> {
      None
    }
  }

  fn read_outside(pack: &[u8]) -> BTreeMap<ObjectId, (Kind, Vec<u8>)> {
    let mut admission = Admission::new(u64::MAX);
    let mut reader = Reader::new(ObjectFormat::Sha1, &NoIndex);
    reader.read(pack, &mut admission).unwrap();
    let unpacked = reader.finish_with(&EmptyOutside, &mut admission).unwrap();
    unpacked
      .objects
      .into_iter()
      .map(|object| (object.id, (object.kind, object.content)))
      .collect()
  }

  /// Builds a valid delta copying the first `prefix_len` bytes of `base` and inserting `suffix`.
  fn make_simple_delta(base: &[u8], prefix_len: usize, suffix: &[u8]) -> Vec<u8> {
    let mut delta = Vec::new();
    let target_len = prefix_len.saturating_add(suffix.len());
    delta::write_sizes(
      Sizes {
        source: crate::to_u64(base.len()),
        target: crate::to_u64(target_len),
      },
      &mut delta,
    );
    delta::write_copy(0, crate::to_u64(prefix_len), &mut delta).unwrap();
    delta::write_insert(suffix, &mut delta);
    delta
  }

  /// Writes a custom pack carrying whole, `OFS_DELTA`, in-pack `REF_DELTA`, thin `REF_DELTA`,
  /// and duplicate entries so every representation is covered by the CRC oracle.
  fn build_mixed_pack(format: ObjectFormat) -> (Vec<u8>, OutsideMap) {
    use flate2::Compression;
    use flate2::write::ZlibEncoder;
    use std::io::Write;

    let base_bytes = b"shared prefix for delta testing in slates push crc oracle\n".to_vec();
    let base_id = crate::object_name::name_of(format, Kind::Blob, &base_bytes).unwrap();
    let mut outside = BTreeMap::new();
    outside.insert(base_id, (Kind::Blob, base_bytes.clone()));

    let whole_bytes = b"whole blob content inside mixed pack with extra bytes\n".to_vec();
    let whole_id = crate::object_name::name_of(format, Kind::Blob, &whole_bytes).unwrap();
    let ofs_delta = make_simple_delta(&whole_bytes, 32, b"OFS delta change\n");
    let ref_delta = make_simple_delta(&whole_bytes, 32, b"REF delta change\n");
    let thin_delta = make_simple_delta(&base_bytes, 32, b"thin delta!\n");

    let deflate = |raw: &[u8]| -> Vec<u8> {
      let mut enc = ZlibEncoder::new(Vec::new(), Compression::default());
      enc.write_all(raw).unwrap();
      enc.finish().unwrap()
    };

    let mut out = Vec::new();
    // 5 entries: whole, OFS_DELTA, duplicate whole, in-pack REF_DELTA, thin REF_DELTA.
    let mut writer = crate::pack::Writer::new(format, 5, &mut out);
    let mut written = 12u64;
    let mut hdr = Vec::new();

    let whole_offset = written;
    entry::write(
      Header {
        representation: Representation::Whole(Kind::Blob),
        size: crate::to_u64(whole_bytes.len()),
      },
      whole_offset,
      &mut hdr,
    )
    .unwrap();
    let body = deflate(&whole_bytes);
    writer.put(&hdr);
    writer.put(&body);
    written = written
      .saturating_add(crate::to_u64(hdr.len()))
      .saturating_add(crate::to_u64(body.len()));

    let ofs_offset = written;
    hdr.clear();
    entry::write(
      Header {
        representation: Representation::OfsDelta { base: whole_offset },
        size: crate::to_u64(ofs_delta.len()),
      },
      ofs_offset,
      &mut hdr,
    )
    .unwrap();
    let body = deflate(&ofs_delta);
    writer.put(&hdr);
    writer.put(&body);
    written = written
      .saturating_add(crate::to_u64(hdr.len()))
      .saturating_add(crate::to_u64(body.len()));

    // Duplicate of `whole_bytes`.
    hdr.clear();
    entry::write(
      Header {
        representation: Representation::Whole(Kind::Blob),
        size: crate::to_u64(whole_bytes.len()),
      },
      written,
      &mut hdr,
    )
    .unwrap();
    let body = deflate(&whole_bytes);
    writer.put(&hdr);
    writer.put(&body);
    written = written
      .saturating_add(crate::to_u64(hdr.len()))
      .saturating_add(crate::to_u64(body.len()));

    // In-pack REF_DELTA referencing `whole_id`.
    hdr.clear();
    entry::write(
      Header {
        representation: Representation::RefDelta { base: whole_id },
        size: crate::to_u64(ref_delta.len()),
      },
      written,
      &mut hdr,
    )
    .unwrap();
    let body = deflate(&ref_delta);
    writer.put(&hdr);
    writer.put(&body);
    written = written
      .saturating_add(crate::to_u64(hdr.len()))
      .saturating_add(crate::to_u64(body.len()));

    // Thin REF_DELTA referencing `base_id` outside the pack.
    hdr.clear();
    entry::write(
      Header {
        representation: Representation::RefDelta { base: base_id },
        size: crate::to_u64(thin_delta.len()),
      },
      written,
      &mut hdr,
    )
    .unwrap();
    let body = deflate(&thin_delta);
    writer.put(&hdr);
    writer.put(&body);

    writer.finish().unwrap();
    (out, outside)
  }

  /// Asserts that every placed object in `push` has byte-identical `(raw_len, crc32, base)`
  /// between the unpack-precomputed fast path (`entry_of`) and the reference pack re-read
  /// (`compute_entry_of`), and that the non-vacuity counter advances for every placed object.
  fn assert_push_crc_oracle(label: &str, store: &ContentStore, push: &Push) {
    let before = push.precomputed_entry_crcs();
    let ids: Vec<ObjectId> = push.placed.keys().copied().collect();
    for id in &ids {
      let fast = push.entry_of(store, id).unwrap().unwrap();
      let oracle = push.compute_entry_of(store, id).unwrap().unwrap();
      assert_eq!(fast, oracle, "{label}: mismatch for object {id}");
    }
    assert_eq!(
      push.precomputed_entry_crcs().saturating_sub(before),
      crate::to_u64(ids.len()),
      "{label}: non-vacuity counter must advance once per placed object"
    );
  }

  /// Runs synchronous `read_into` (optionally 1-byte chunked) and verifies the CRC oracle.
  fn verify_sync_unpack_oracle(
    label: &str,
    pack: &[u8],
    outside: BTreeMap<ObjectId, (Kind, Vec<u8>)>,
    chunk_size: usize,
  ) {
    let mut store = ContentStore::new(TEST_BUDGET, TEST_WINDOW).unwrap();
    let mut push = Push::new(ObjectFormat::Sha1);
    push.extend_pack(&mut store, pack).unwrap();

    let mut site = OracleSite {
      outside,
      kept: BTreeMap::new(),
      entries: Vec::new(),
    };
    let mut admission = Admission::new(u64::MAX);
    let mut reader = Reader::new(ObjectFormat::Sha1, &NoIndex);
    for chunk in pack.chunks(chunk_size) {
      reader.read_into(chunk, &mut admission, &mut site).unwrap();
    }
    reader.finish_into(&mut admission, &mut site).unwrap();
    for OracleEntry {
      offset,
      stored,
      crc,
      kind,
      id,
      base,
      depth,
      content,
    } in site.entries
    {
      let incoming = Incoming {
        kind,
        claimed: Some(id),
        content: &content,
        depth,
      };
      push
        .admit_placed_named_with_entry::<Infallible>(
          &store,
          (incoming, offset),
          id,
          (stored, crc, base),
        )
        .unwrap();
    }
    push.finish_pack(&mut store).unwrap();
    assert_push_crc_oracle(label, &store, &push);
    push.abandon(&mut store).unwrap();
  }

  /// Runs deferred `read_deferred` + `resolve_turn_deferred` + `verify_unpacked` + `settle_named`
  /// + `admit_precomputed` and verifies the CRC oracle.
  fn verify_deferred_unpack_oracle(
    label: &str,
    pack: &[u8],
    outside: BTreeMap<ObjectId, (Kind, Vec<u8>)>,
    chunk_size: usize,
  ) {
    let mut store = ContentStore::new(TEST_BUDGET, TEST_WINDOW).unwrap();
    let mut push = Push::new(ObjectFormat::Sha1);
    push.extend_pack(&mut store, pack).unwrap();

    let mut site = OracleSite {
      outside,
      kept: BTreeMap::new(),
      entries: Vec::new(),
    };
    let mut admission = Admission::new(u64::MAX);
    let mut reader = Reader::new(ObjectFormat::Sha1, &NoIndex);
    let mut batch = DeferredBatch::default();

    let flush = |reader: &mut Reader<'_, NoIndex>,
                 site: &mut OracleSite,
                 push: &mut Push,
                 admission: &mut Admission,
                 batch: &mut DeferredBatch| {
      for unverified in batch.take() {
        let verified = verify_unpacked(ObjectFormat::Sha1, u64::MAX, unverified);
        let body = verified.outcome.unwrap();
        let settled_chain = reader.settle_named(verified.at, body.id).unwrap();
        site.kept.insert(body.id, body.content.clone());
        let placed = PrecomputedPlaced {
          offset: verified.offset,
          kind: verified.kind,
          id: body.id,
          identity: body.content_id,
          len: crate::to_u64(body.content.len()),
          depth: verified.depth,
          raw_len: verified.stored,
          crc: verified.crc,
          base: settled_chain.map(|(c, _)| c.base),
          base_offset: settled_chain.and_then(|(_, off)| off),
          meta: body.meta,
        };
        push.admit_precomputed::<Infallible>(placed).unwrap();
        admission.release(verified.hold);
      }
    };

    for chunk in pack.chunks(chunk_size) {
      reader
        .read_deferred(chunk, &mut admission, &mut site, &mut batch)
        .unwrap();
      flush(
        &mut reader,
        &mut site,
        &mut push,
        &mut admission,
        &mut batch,
      );
    }
    loop {
      let mut clock = CountingClock::new();
      let quantum = Quantum {
        clock: &mut clock,
        ns: u64::MAX,
      };
      let step = reader
        .resolve_turn_deferred(&mut admission, &mut site, &mut batch, (u64::MAX, quantum))
        .unwrap();
      flush(
        &mut reader,
        &mut site,
        &mut push,
        &mut admission,
        &mut batch,
      );
      if step == unpack::DeferredResolve::Done {
        break;
      }
    }
    push.finish_pack(&mut store).unwrap();
    assert_push_crc_oracle(label, &store, &push);
    push.abandon(&mut store).unwrap();
  }

  /// A-864 / Wave-3 zero-reCRC oracle: do unpack captured stock-git packs and a synthetic mixed
  /// pack (whole, `OFS_DELTA`, in-pack `REF_DELTA`, thin `REF_DELTA`, duplicate, and 1-byte
  /// streaming) through both synchronous and deferred paths, plus hostile truncated/corrupt packs.
  /// Expect: precomputed `(raw_len, crc32, base)` matches `compute_entry_of` (`read_entry_header`
  /// and `packed::raw_crc`) byte-for-byte on every object, non-vacuity counter advances for every
  /// placed object, and corrupt/truncated packs are refused cleanly.
  #[test]
  fn unpack_captured_entry_crc_matches_raw_crc_oracle_across_all_representations() {
    for (name, request, before) in CAPTURED_PUSHES {
      let pack = extract_pack(request);
      let outside = read_outside(before);
      verify_sync_unpack_oracle(name, pack, outside.clone(), pack.len().max(1));
      verify_deferred_unpack_oracle(name, pack, outside, 1);
    }

    let (mixed_pack, outside) = build_mixed_pack(ObjectFormat::Sha1);
    verify_sync_unpack_oracle("mixed-sync-1byte", &mixed_pack, outside.clone(), 1);
    verify_deferred_unpack_oracle("mixed-deferred-1byte", &mixed_pack, outside.clone(), 1);

    // Hostile: truncated pack and bit-flipped pack body are refused cleanly.
    let mut truncated = mixed_pack.clone();
    truncated.truncate(mixed_pack.len().saturating_sub(25));
    let mut site = OracleSite {
      outside: outside.clone(),
      kept: BTreeMap::new(),
      entries: Vec::new(),
    };
    let mut admission = Admission::new(u64::MAX);
    let mut reader = Reader::new(ObjectFormat::Sha1, &NoIndex);
    let mut batch = DeferredBatch::default();
    let read_res = reader.read_deferred(&truncated, &mut admission, &mut site, &mut batch);
    let res = read_res.and_then(|_| {
      let mut clock = CountingClock::new();
      reader.resolve_turn_deferred(
        &mut admission,
        &mut site,
        &mut batch,
        (
          u64::MAX,
          Quantum {
            clock: &mut clock,
            ns: u64::MAX,
          },
        ),
      )
    });
    assert!(res.is_err(), "truncated pack must be refused");
    batch.release_all(&mut admission);

    let mut flipped = mixed_pack;
    let mid = flipped.len() / 2;
    flipped[mid] ^= 0x01;
    let mut reader = Reader::new(ObjectFormat::Sha1, &NoIndex);
    let read_res = reader.read_deferred(&flipped, &mut admission, &mut site, &mut batch);
    let res = read_res.and_then(|_| {
      let mut clock = CountingClock::new();
      reader.resolve_turn_deferred(
        &mut admission,
        &mut site,
        &mut batch,
        (
          u64::MAX,
          Quantum {
            clock: &mut clock,
            ns: u64::MAX,
          },
        ),
      )
    });
    assert!(res.is_err(), "bit-flipped pack must be refused");
    batch.release_all(&mut admission);
  }

  /// A-864 fault injection parity: do flip the next CRC via `miskeep_next_crc()` on a push whose
  /// entries were precomputed during unpack. Expect: the next `entry_of` returns `crc ^ 1` via
  /// the precomputed fast path and subsequent reads return the exact CRC.
  #[test]
  fn precomputed_entry_crc_honors_miskeep_fault_injection() {
    let (mixed_pack, outside) = build_mixed_pack(ObjectFormat::Sha1);
    let mut store = ContentStore::new(TEST_BUDGET, TEST_WINDOW).unwrap();
    let mut push = Push::new(ObjectFormat::Sha1);
    push.extend_pack(&mut store, &mixed_pack).unwrap();
    let mut site = OracleSite {
      outside,
      kept: BTreeMap::new(),
      entries: Vec::new(),
    };
    let mut admission = Admission::new(u64::MAX);
    let mut reader = Reader::new(ObjectFormat::Sha1, &NoIndex);
    reader
      .read_into(&mixed_pack, &mut admission, &mut site)
      .unwrap();
    reader.finish_into(&mut admission, &mut site).unwrap();
    for OracleEntry {
      offset,
      stored,
      crc,
      kind,
      id,
      base,
      depth,
      content,
    } in site.entries
    {
      let incoming = Incoming {
        kind,
        claimed: Some(id),
        content: &content,
        depth,
      };
      push
        .admit_placed_named_with_entry::<Infallible>(
          &store,
          (incoming, offset),
          id,
          (stored, crc, base),
        )
        .unwrap();
    }
    push.finish_pack(&mut store).unwrap();
    let first = *push.placed.keys().next().unwrap();
    let exact = push.compute_entry_of(&store, &first).unwrap().unwrap();
    MISKEEP_NEXT_CRC.with(|next| next.set(true));
    let corrupted = push.entry_of(&store, &first).unwrap().unwrap();
    assert_eq!(
      corrupted,
      PackEntry {
        crc: exact.crc ^ 1,
        ..exact
      }
    );
    assert_eq!(push.precomputed_entry_crcs(), 1);
    let restored = push.entry_of(&store, &first).unwrap().unwrap();
    assert_eq!(restored, exact);
    assert_eq!(push.precomputed_entry_crcs(), 2);
    push.abandon(&mut store).unwrap();
  }

  /// Wave-3 staging determinism & clock-pacing gate: do stage the same captured pack push under
  /// `quantum.ns == 0` (1-unit stepping) and `quantum.ns == TEST_ADAPTIVE_QUANTUM_NS` (adaptive
  /// batch pacing). Expect: byte-identical positions, rows, store usage, non-zero precomputed
  /// entry CRCs, and strictly fewer clock samples under adaptive pacing.
  #[test]
  fn stage_turn_adaptive_pacing_matches_unit_stepping_and_reduces_clock_calls() {
    let (_, request, before) = CAPTURED_PUSHES[1];
    let before_pack = before;
    let push_pack = extract_pack(request);

    let stage_with = |quantum_ns: u64| -> (Repository, ContentStore, u64, u64, Vec<ObjectId>) {
      let mut store = ContentStore::new(TEST_BUDGET, TEST_WINDOW).unwrap();
      let mut repo = Repository::new(ObjectFormat::Sha1);
      // Seed `before` objects into `repo`.
      let before_objs = read_outside(before_pack);
      if !before_objs.is_empty() {
        let mut seed = Push::new(ObjectFormat::Sha1);
        for (id, (kind, bytes)) in &before_objs {
          seed
            .admit::<_, Infallible>(
              &mut store,
              &repo.naming(),
              Incoming {
                kind: *kind,
                claimed: Some(*id),
                content: bytes,
                depth: 0,
              },
            )
            .unwrap();
        }
        repo.seal(&store, &mut seed).unwrap();
        repo.stage(&mut store, &mut seed).unwrap();
        let head = before_objs
          .iter()
          .find_map(|(id, (k, _))| (*k == Kind::Commit).then_some(*id))
          .unwrap();
        let mv = repo.admit(&store, &seed, 1, Some(head)).unwrap();
        repo.commit(&mut store, &mut seed, &[mv]).unwrap();
      }

      // Unpack `push_pack` with precomputed CRCs.
      let mut push = Push::new(ObjectFormat::Sha1);
      push.extend_pack(&mut store, push_pack).unwrap();
      let mut site = OracleSite {
        outside: before_objs,
        kept: BTreeMap::new(),
        entries: Vec::new(),
      };
      let mut admission = Admission::new(u64::MAX);
      let mut reader = Reader::new(ObjectFormat::Sha1, &NoIndex);
      reader
        .read_into(push_pack, &mut admission, &mut site)
        .unwrap();
      reader.finish_into(&mut admission, &mut site).unwrap();
      let mut pushed_ids = Vec::new();
      for OracleEntry {
        offset,
        stored,
        crc,
        kind,
        id,
        base,
        depth,
        content,
      } in site.entries
      {
        if repo.object(&store, &id).is_some() {
          push.entry_at(offset, id);
          continue;
        }
        pushed_ids.push(id);
        let incoming = Incoming {
          kind,
          claimed: Some(id),
          content: &content,
          depth,
        };
        push
          .admit_placed_named_with_entry::<Infallible>(
            &store,
            (incoming, offset),
            id,
            (stored, crc, base),
          )
          .unwrap();
      }
      let mut staging = repo.sealing(&mut store, &mut push).unwrap();
      let mut clock = CountingClock::new();
      loop {
        let done = repo
          .stage_turn(
            &mut store,
            &mut push,
            &mut staging,
            Quantum {
              clock: &mut clock,
              ns: quantum_ns,
            },
          )
          .unwrap();
        if done {
          break;
        }
      }
      let crc_hits = push.precomputed_entry_crcs();
      let tip = pushed_ids
        .iter()
        .copied()
        .find(|id| push.object(id).is_some_and(|h| h.number == 1))
        .unwrap();
      let mv = repo.admit(&store, &push, 2, Some(tip)).unwrap();
      repo.commit(&mut store, &mut push, &[mv]).unwrap();
      (repo, store, clock.calls.get(), crc_hits, pushed_ids)
    };

    let (unit_repo, mut unit_store, unit_clocks, unit_crcs, ids) = stage_with(0);
    let (paced_repo, mut paced_store, paced_clocks, paced_crcs, _) =
      stage_with(TEST_ADAPTIVE_QUANTUM_NS);
    assert!(unit_crcs > 0, "non-vacuity: precomputed entry CRCs ran");
    assert_eq!(unit_crcs, paced_crcs);
    assert!(
      paced_clocks < unit_clocks,
      "adaptive pacing must reduce clock samples ({paced_clocks} vs {unit_clocks})"
    );
    assert_eq!(
      (unit_store.used(), unit_store.charged()),
      (paced_store.used(), paced_store.charged())
    );
    for id in &ids {
      assert_eq!(
        unit_repo.object(&unit_store, id),
        paced_repo.object(&paced_store, id),
        "staged row mismatch for {id}"
      );
    }
    unit_repo.release(&mut unit_store).unwrap();
    paced_repo.release(&mut paced_store).unwrap();
  }

  /// Object ids built by [`seed_compact_layout_fixture`].
  struct CompactLayoutIds {
    blob_a: ObjectId,
    tree: ObjectId,
    commit0: ObjectId,
    commit1: ObjectId,
    commit2: ObjectId,
    merge: ObjectId,
  }

  /// Seeds a repository with a root commit (`commit0`) and admits 1-parent and 3-parent follow-up
  /// commits into a [`Push`] via [`Push::admit_precomputed`].
  fn seed_compact_layout_fixture(
    store: &mut ContentStore,
    repo: &mut Repository,
    push: &mut Push,
    blob_b: &[u8],
  ) -> CompactLayoutIds {
    use crate::object_name::name_of;

    let blob_a = b"base blob payload for compact layout test\n";
    let blob_a_id = name_of(ObjectFormat::Sha1, Kind::Blob, blob_a).unwrap();
    let blob_b_id = name_of(ObjectFormat::Sha1, Kind::Blob, blob_b).unwrap();
    let mut tree = Vec::new();
    tree.extend_from_slice(b"100644 a.txt\0");
    tree.extend_from_slice(blob_a_id.as_bytes());
    let tree_id = name_of(ObjectFormat::Sha1, Kind::Tree, &tree).unwrap();

    let commit0 = format!(
      "tree {tree_id}\nauthor A <a@example.com> 100 +0000\ncommitter A <a@example.com> 100 +0000\n\nroot\n"
    )
    .into_bytes();
    let commit0_id = name_of(ObjectFormat::Sha1, Kind::Commit, &commit0).unwrap();
    let commit1 = format!(
      "tree {tree_id}\nparent {commit0_id}\nauthor A <a@example.com> 101 +0000\ncommitter A <a@example.com> 101 +0000\n\none\n"
    )
    .into_bytes();
    let commit1_id = name_of(ObjectFormat::Sha1, Kind::Commit, &commit1).unwrap();
    let commit2 = format!(
      "tree {tree_id}\nparent {commit0_id}\nauthor A <a@example.com> 102 +0000\ncommitter A <a@example.com> 102 +0000\n\ntwo\n"
    )
    .into_bytes();
    let commit2_id = name_of(ObjectFormat::Sha1, Kind::Commit, &commit2).unwrap();
    let merge = format!(
      "tree {tree_id}\nparent {commit0_id}\nparent {commit1_id}\nparent {commit2_id}\nauthor A <a@example.com> 103 +0000\ncommitter A <a@example.com> 103 +0000\n\nmerge\n"
    )
    .into_bytes();
    let merge_id = name_of(ObjectFormat::Sha1, Kind::Commit, &merge).unwrap();

    // Seed `blob_a` in repository so a thin `REF_DELTA` against an external base exercises
    // `EntryTag::DeltaSpilled` alongside an in-pack `OFS_DELTA` (`EntryTag::DeltaBack`).
    let mut seed = Push::new(ObjectFormat::Sha1);
    let seed_pack = crate::pack::of_whole(
      ObjectFormat::Sha1,
      [
        (Kind::Blob, blob_a.as_slice()),
        (Kind::Tree, tree.as_slice()),
        (Kind::Commit, commit0.as_slice()),
      ]
      .into_iter(),
    )
    .unwrap();
    seed.extend_pack(store, &seed_pack).unwrap();
    for (kind, id, bytes) in [
      (Kind::Blob, blob_a_id, blob_a.as_slice()),
      (Kind::Tree, tree_id, tree.as_slice()),
      (Kind::Commit, commit0_id, commit0.as_slice()),
    ] {
      seed
        .admit::<_, Infallible>(
          store,
          &repo.naming(),
          Incoming {
            kind,
            claimed: Some(id),
            content: bytes,
            depth: 0,
          },
        )
        .unwrap();
    }
    repo.seal(store, &mut seed).unwrap();
    repo.stage(store, &mut seed).unwrap();
    let seed_mv = repo.admit(store, &seed, 1, Some(commit0_id)).unwrap();
    repo.commit(store, &mut seed, &[seed_mv]).unwrap();

    let push_pack = crate::pack::of_whole(
      ObjectFormat::Sha1,
      [
        (Kind::Blob, blob_b),
        (Kind::Commit, commit1.as_slice()),
        (Kind::Commit, commit2.as_slice()),
        (Kind::Commit, merge.as_slice()),
      ]
      .into_iter(),
    )
    .unwrap();
    push.extend_pack(store, &push_pack).unwrap();
    for (kind, id, bytes, offset) in [
      (Kind::Blob, blob_b_id, blob_b, 12u64),
      (Kind::Commit, commit1_id, commit1.as_slice(), 64u64),
      (Kind::Commit, commit2_id, commit2.as_slice(), 128u64),
      (Kind::Commit, merge_id, merge.as_slice(), 192u64),
    ] {
      let meta = super::parse_meta(ObjectFormat::Sha1, kind, bytes, u64::MAX);
      let placed = PrecomputedPlaced {
        kind,
        id,
        identity: slates_vcs::ContentId::of(bytes),
        len: crate::to_u64(bytes.len()),
        depth: 0,
        offset,
        raw_len: 32,
        crc: 0x1234_5678,
        base: None,
        base_offset: None,
        meta,
      };
      push.admit_precomputed::<Infallible>(placed).unwrap();
    }

    CompactLayoutIds {
      blob_a: blob_a_id,
      tree: tree_id,
      commit0: commit0_id,
      commit1: commit1_id,
      commit2: commit2_id,
      merge: merge_id,
    }
  }

  /// Exercises `encode_entry`/`decode_entry` for inline `DeltaBack` + `large_raw_lens` spill.
  fn assert_delta_back_and_large_raw_len_spill(
    push: &mut Push,
    blob_b: &[u8],
    ids: &CompactLayoutIds,
  ) {
    use super::{EntryTag, Placed};

    let huge_len = u64::from(u32::MAX).saturating_add(17);
    let (raw_len, crc, delta_back, entry_tag) =
      push.encode_entry(192, Some((huge_len, 0xabcd, Some(ids.commit1), Some(64))));
    assert_eq!(entry_tag, EntryTag::DeltaBack);
    assert_eq!(
      push.delta_bases.len(),
      0,
      "OFS_DELTA must stay inline via DeltaBack"
    );
    assert_eq!(
      push.large_raw_lens.len(),
      1,
      "raw_len >= u32::MAX must spill cleanly"
    );
    let synthetic_back = Placed {
      offset: 192,
      len: crate::to_u64(blob_b.len()),
      identity: slates_vcs::ContentId::of(blob_b),
      raw_len,
      crc,
      delta_back,
      number: Kind::Blob.pack_number(),
      entry_tag,
    };
    assert_eq!(
      push.decode_entry(&synthetic_back),
      Some(PackEntry {
        raw_len: huge_len,
        crc: 0xabcd,
        base: Some(ids.commit1),
        external_ref: false,
      })
    );
  }

  /// Exercises `encode_entry`/`decode_entry` for external `REF_DELTA` (`DeltaSpilled`) and clears
  /// the synthetic spill entries before real staging.
  fn assert_delta_spilled_round_trip(push: &mut Push, blob_b: &[u8], ids: &CompactLayoutIds) {
    use super::{EntryTag, Placed};

    let (raw_len, crc, delta_back, entry_tag) =
      push.encode_entry(256, Some((99, 0xbeef, Some(ids.blob_a), None)));
    assert_eq!(entry_tag, EntryTag::DeltaSpilled);
    assert_eq!(
      push.delta_bases.len(),
      1,
      "external REF_DELTA spills base id"
    );
    let synthetic_spilled = Placed {
      offset: 256,
      len: crate::to_u64(blob_b.len()),
      identity: slates_vcs::ContentId::of(blob_b),
      raw_len,
      crc,
      delta_back,
      number: Kind::Blob.pack_number(),
      entry_tag,
    };
    assert_eq!(
      push.decode_entry(&synthetic_spilled),
      Some(PackEntry {
        raw_len: 99,
        crc: 0xbeef,
        base: Some(ids.blob_a),
        external_ref: true,
      })
    );
    push.delta_bases.clear();
    push.large_raw_lens.clear();
  }

  /// Drives `Repository::stage_turn` unit-by-unit (`ns = 0`) and returns
  /// `(saw_transient, saw_sealing_zero, max_sealing_bytes, final_bytes)`.
  fn drive_staging_tracking_transient_bytes(
    store: &mut ContentStore,
    repo: &mut Repository,
    push: &mut Push,
  ) -> (bool, bool, u64, u64) {
    let mut staging = repo.sealing(store, push).unwrap();
    let mut clock = CountingClock::new();
    let mut saw_transient = false;
    let mut saw_sealing_zero = false;
    let mut max_sealing_bytes = 0u64;
    loop {
      let bytes = staging.transient_bytes();
      saw_transient |= bytes > 0;
      if staging.is_sealing() {
        saw_sealing_zero = true;
        max_sealing_bytes = max_sealing_bytes.max(bytes);
      }
      if repo
        .stage_turn(
          store,
          push,
          &mut staging,
          Quantum {
            clock: &mut clock,
            ns: 0,
          },
        )
        .unwrap()
      {
        return (
          saw_transient,
          saw_sealing_zero,
          max_sealing_bytes,
          staging.transient_bytes(),
        );
      }
    }
  }

  /// Asserts `Staging::transient_bytes()` is non-zero during build and drops to `0` upon
  /// `Step::Sealing` and completion.
  fn assert_staging_eager_drop(store: &mut ContentStore, repo: &mut Repository, push: &mut Push) {
    let (saw_transient, saw_sealing_zero, max_sealing_bytes, final_bytes) =
      drive_staging_tracking_transient_bytes(store, repo, push);
    assert_eq!(
      max_sealing_bytes, 0,
      "Staging transient buffers must be 0 in Step::Sealing"
    );
    assert_eq!(final_bytes, 0);
    assert!(
      saw_transient,
      "non-vacuity: Staging held transient buffers during build"
    );
    assert!(
      saw_sealing_zero,
      "non-vacuity: Staging entered Step::Sealing with 0 transient bytes"
    );
  }

  /// Wave-3 RSS compact-layout & eager-drop gate:
  /// 1. Asserts compact per-object layouts (`Placed <= 64 B`, `Arrived <= 64 B`,
  ///    `FreshItem <= 48 B`) — preventing per-object bloat across 424k-object pushes.
  /// 2. Exercises `CommitParents` (`Zero`, `One`, `Many`), flat `Push::commit_parents` pool,
  ///    `EntryTag::DeltaBack` (zero `delta_bases` spill on OFS_DELTA), `EntryTag::DeltaSpilled`
  ///    (thin REF_DELTA round-trip), and `large_raw_lens` (`> u32::MAX` raw length spill).
  /// 3. Steps `Repository::stage_turn` unit-by-unit and asserts `staging.transient_bytes() > 0`
  ///    during `Generations`/`Fresh`/`Rows` and `== 0` upon entering `Step::Sealing`.
  #[test]
  fn compact_layouts_flat_parent_pool_entry_spills_and_staging_eager_drop() {
    use super::{Arrived, Placed};

    const {
      assert!(
        core::mem::size_of::<Placed>() <= 64,
        "Placed regressed above 64 B"
      );
      assert!(
        core::mem::size_of::<Arrived>() <= 64,
        "Arrived regressed above 64 B"
      );
      assert!(
        crate::store::repository::staging::FRESH_ITEM_SIZE <= 48,
        "FreshItem regressed above 48 B"
      );
    }

    let mut store = ContentStore::new(TEST_BUDGET, TEST_WINDOW).unwrap();
    let mut repo = Repository::new(ObjectFormat::Sha1);
    let mut push = Push::new(ObjectFormat::Sha1);
    let blob_b = b"base blob payload for compact layout test - delta\n";
    let ids = seed_compact_layout_fixture(&mut store, &mut repo, &mut push, blob_b);

    assert_eq!(
      push.delta_bases.len(),
      0,
      "whole entries must not spill delta_bases"
    );
    assert_eq!(
      push.large_raw_lens.len(),
      0,
      "small entries must not spill large_raw_lens"
    );
    assert_delta_back_and_large_raw_len_spill(&mut push, blob_b, &ids);
    assert_delta_spilled_round_trip(&mut push, blob_b, &ids);

    // Verify flat `commit_parents` pool & `pushed_meta` for 1-parent and 3-parent commits.
    assert_eq!(
      push.commits().named().len(),
      5,
      "1 + 1 + 3 parents in flat pool"
    );
    assert_eq!(
      push.pushed_meta(&ids.commit1),
      Some(crate::unpack::PushedMeta::Commit {
        tree: ids.tree,
        parents: core::slice::from_ref(&ids.commit0),
      })
    );
    assert_eq!(
      push.pushed_meta(&ids.merge),
      Some(crate::unpack::PushedMeta::Commit {
        tree: ids.tree,
        parents: &[ids.commit0, ids.commit1, ids.commit2],
      })
    );

    assert_staging_eager_drop(&mut store, &mut repo, &mut push);

    push.abandon(&mut store).unwrap();
    repo.release(&mut store).unwrap();
    assert_eq!((store.used(), store.charged()), (0, 0));
  }

  /// Wave-6 `PackEntries` & zero-alloc `rows::encode_parts_into` parity gate:
  /// Do: insert entries in-order, out-of-order, and duplicate-offset into `PackEntries`, and
  /// compare `rows::encode_parts_into` against `rows::encode` across whole, packed, commit, and
  /// tag rows.
  /// Expect: stable `u32` indices resolve every base id in O(1), `next_offset_after` matches the
  /// exact sorted successor regardless of arrival order, and `encode_parts_into` produces
  /// byte-identical payloads to `encode`.
  #[test]
  fn w6_pack_entries_out_of_order_and_rows_encode_parts_parity() {
    use super::super::rows::{CommitRow, ObjectRow, PackedRow, encode, encode_parts_into};
    use super::PackEntries;

    let id_a = crate::object_name::name_of(ObjectFormat::Sha1, Kind::Blob, b"a").unwrap();
    let id_b = crate::object_name::name_of(ObjectFormat::Sha1, Kind::Blob, b"b").unwrap();
    let id_c = crate::object_name::name_of(ObjectFormat::Sha1, Kind::Blob, b"c").unwrap();
    let mut entries = PackEntries::default();
    entries.insert(100, id_a);
    entries.insert(300, id_c);
    entries.insert(200, id_b);
    entries.insert(200, id_b);
    assert_eq!(entries.len(), 3);
    let idx_a = entries.index_of(100).unwrap();
    let idx_b = entries.index_of(200).unwrap();
    assert_eq!(
      (entries.id_at(idx_a), entries.id_at(idx_b)),
      (Some(id_a), Some(id_b))
    );
    assert_eq!(
      (
        entries.next_offset_after(100),
        entries.next_offset_after(200),
        entries.next_offset_after(300),
      ),
      (Some(200), Some(300), None)
    );
    // Subsequent out-of-order insert invalidates `sorted_fallback` cleanly.
    let id_d = crate::object_name::name_of(ObjectFormat::Sha1, Kind::Blob, b"d").unwrap();
    entries.insert(150, id_d);
    assert_eq!(
      (
        entries.next_offset_after(100),
        entries.next_offset_after(150),
      ),
      (Some(150), Some(200))
    );

    let rows = [
      ObjectRow {
        kind: Kind::Blob,
        len: 42,
        position: 7,
        pack: Some(PackedRow {
          offset: 100,
          len: 30,
          crc: 0xdead_beef,
          base: Some(3),
        }),
        commit: None,
        tag_target: None,
      },
      ObjectRow {
        kind: Kind::Commit,
        len: 210,
        position: 0,
        pack: None,
        commit: Some(CommitRow {
          tree: 1,
          date: 1_700_000_000,
          generation: 5,
          parents: vec![2, 4],
        }),
        tag_target: None,
      },
      ObjectRow {
        kind: Kind::Tag,
        len: 90,
        position: 9,
        pack: Some(PackedRow {
          offset: 200,
          len: 50,
          crc: 0x1234_5678,
          base: None,
        }),
        commit: None,
        tag_target: Some(0),
      },
    ];
    let mut reused = Vec::new();
    for row in &rows {
      let commit = row
        .commit
        .as_ref()
        .map(|c| (c.tree, c.date, c.generation, c.parents.as_slice()));
      encode_parts_into(
        (row.kind, row.len, row.position),
        row.pack,
        commit,
        row.tag_target,
        &mut reused,
      );
      assert_eq!(reused, encode(row));
    }
  }

  /// Deterministic clock returning `0` for `zero_reads` samples and `deadline` thereafter, driving
  /// a phase transition at the exact turn deadline without wall-clock dependence.
  struct DeadlineAtTransitionClock {
    zero_reads: usize,
    deadline: u64,
  }

  impl Clock for DeadlineAtTransitionClock {
    fn now_ns(&mut self) -> u64 {
      if self.zero_reads == 0 {
        return self.deadline;
      }
      self.zero_reads -= 1;
      0
    }
  }

  /// Admits `count` distinct blobs prefixed with `prefix` into `push`.
  fn admit_prefix_blobs(
    store: &mut ContentStore,
    naming: &crate::store::GitNaming,
    push: &mut Push,
    prefix: &str,
    count: usize,
  ) {
    for idx in 0..count {
      let body = format!("{prefix}-{idx:06}").into_bytes();
      push
        .admit::<_, Infallible>(
          store,
          naming,
          Incoming {
            kind: Kind::Blob,
            content: &body,
            claimed: None,
            depth: 0,
          },
        )
        .unwrap();
    }
  }

  /// Measures the exact `ContentStore::used()` delta written by one `Step::Rows` row under
  /// `quantum.ns == 0`.
  fn measure_single_row_delta(naming: &crate::store::GitNaming) -> u64 {
    let mut store = ContentStore::new(TEST_BUDGET, TEST_WINDOW).unwrap();
    let mut repo = Repository::new(ObjectFormat::Sha1);
    let mut push = Push::new(ObjectFormat::Sha1);
    admit_prefix_blobs(&mut store, naming, &mut push, "stride-ref", 4);
    let mut staging = repo.sealing(&mut store, &mut push).unwrap();
    let mut clock = CountingClock::new();
    let mut delta = 0u64;
    loop {
      let before = store.used();
      let done = repo
        .stage_turn(
          &mut store,
          &mut push,
          &mut staging,
          Quantum {
            clock: &mut clock,
            ns: 0,
          },
        )
        .unwrap();
      let added = store.used().saturating_sub(before);
      if added > 0 && added < 4096 {
        delta = added;
        break;
      }
      if done {
        break;
      }
    }
    let _ = staging.abandon(&mut store);
    push.abandon(&mut store).unwrap();
    repo.release(&mut store).unwrap();
    delta
  }

  /// R1 P2 regression gate (`TurnPace::check` / `Staging::stride`):
  /// Do: stage 2,047 blobs (`1+2+...+1024`) through `Step::Fresh`, then run `Step::Positions` on a
  /// deterministic clock that ramps stride to `2048` and expires (`now >= deadline`) on the exact
  /// `BatchOutcome::Transitioned` check into `Step::Rows`; then call `stage_turn` once with
  /// `quantum.ns = 1`.
  /// Expect: `Step::Rows` starts at stride `1` and writes strictly 1 row (`store.used()` delta
  /// equals the 1-row baseline, never inheriting `Step::Positions`'s `2048` stride).
  #[test]
  fn stage_turn_resets_stride_on_phase_transition_at_deadline() {
    let naming = crate::store::GitNaming {
      format: ObjectFormat::Sha1,
    };
    let one_row_bytes = measure_single_row_delta(&naming);
    assert!(one_row_bytes > 0, "1-row baseline delta must be non-zero");

    let mut store = ContentStore::new(TEST_BUDGET, TEST_WINDOW).unwrap();
    let mut repo = Repository::new(ObjectFormat::Sha1);
    let mut push = Push::new(ObjectFormat::Sha1);
    let exact_count = 2047usize;
    admit_prefix_blobs(&mut store, &naming, &mut push, "stride-exact", exact_count);
    let mut staging = repo.sealing(&mut store, &mut push).unwrap();
    let mut unit_clock = CountingClock::new();
    // Advance past Generations(1), Packing(1), Forking(1), and Fresh(2047 items + 1 transition).
    for _ in 0..(3 + exact_count + 1) {
      let done = repo
        .stage_turn(
          &mut store,
          &mut push,
          &mut staging,
          Quantum {
            clock: &mut unit_clock,
            ns: 0,
          },
        )
        .unwrap();
      assert!(!done);
    }

    // `Step::Positions` runs 11 doubling batches (2047 items) at t=0, then transitions to
    // `Step::Rows` on batch 12 where `pace.check` reads `now == 100 >= deadline`.
    let mut pos_clock = DeadlineAtTransitionClock {
      zero_reads: 12,
      deadline: 100,
    };
    let before_pos = store.used();
    let done = repo
      .stage_turn(
        &mut store,
        &mut push,
        &mut staging,
        Quantum {
          clock: &mut pos_clock,
          ns: 100,
        },
      )
      .unwrap();
    assert!(!done);
    assert_eq!(store.used(), before_pos, "Step::Positions writes no rows");

    // Next turn enters `Step::Rows` with `quantum.ns = 1`: `CountingClock` advances +1 per read so
    // the very first batch hits `now >= deadline` and must write strictly 1 row.
    let mut row_clock = CountingClock::new();
    let before_rows = store.used();
    let done = repo
      .stage_turn(
        &mut store,
        &mut push,
        &mut staging,
        Quantum {
          clock: &mut row_clock,
          ns: 1,
        },
      )
      .unwrap();
    assert!(!done);
    assert_eq!(
      store.used().saturating_sub(before_rows),
      one_row_bytes,
      "Step::Rows must execute strictly 1 row after deadline-expired phase transition"
    );
    staging.abandon(&mut store).unwrap();
    push.abandon(&mut store).unwrap();
    repo.release(&mut store).unwrap();
  }

  /// R1 P3 HashDoS regression gate (`ObjectIdBuildHasher` & `OffsetBuildHasher`):
  /// Do: build two fresh `ObjectIdBuildHasher` and `OffsetBuildHasher` instances and hash SHA-1
  /// object ids (including keys differing only in high bits) and pack offsets.
  /// Expect: each builder is deterministic across repeated calls, distinct builders produce
  /// different hash outputs (per-map random seed), and SHA-1 hashing mixes beyond raw prefix folding.
  #[test]
  fn w6_seeded_hashers_randomize_per_map_and_mix_sha1_keys() {
    use super::super::repository::ObjectIdBuildHasher;
    use super::OffsetBuildHasher;
    use std::hash::BuildHasher as _;

    let oid_a = ObjectIdBuildHasher::new();
    let oid_b = ObjectIdBuildHasher::new();
    let mut raw_a = [0u8; 20];
    let mut raw_b = [0u8; 20];
    raw_a[..8].copy_from_slice(&0x0000_1234_5678_9abcu64.to_le_bytes());
    raw_b[..8].copy_from_slice(&0x8000_1234_5678_9abcu64.to_le_bytes());
    let id_a = ObjectId::from_bytes(ObjectFormat::Sha1, &raw_a).unwrap();
    let id_b = ObjectId::from_bytes(ObjectFormat::Sha1, &raw_b).unwrap();
    let id_c = crate::object_name::name_of(ObjectFormat::Sha1, Kind::Blob, b"seed-c").unwrap();
    let id_d = crate::object_name::name_of(ObjectFormat::Sha1, Kind::Blob, b"seed-d").unwrap();

    assert_eq!(oid_a.hash_one(id_a), oid_a.hash_one(id_a));
    let raw_word = u64::from_le_bytes(raw_a[..8].try_into().unwrap());
    let unmixed = raw_word ^ (raw_word >> u32::BITS);
    assert_ne!(
      oid_a.hash_one(id_a),
      unmixed,
      "SHA-1 ObjectIdHasher must not skip mixing"
    );
    let oids = [id_a, id_b, id_c, id_d];
    assert!(
      oids
        .iter()
        .any(|id| oid_a.hash_one(id) != oid_b.hash_one(id)),
      "distinct ObjectIdBuildHasher instances must use independent random seeds"
    );
    assert!(
      (0..4u8).any(|lane| {
        let mut lo = raw_a;
        let mut hi = raw_b;
        lo[0] ^= lane;
        hi[0] ^= lane;
        let left = ObjectId::from_bytes(ObjectFormat::Sha1, &lo).unwrap();
        let right = ObjectId::from_bytes(ObjectFormat::Sha1, &hi).unwrap();
        (oid_a.hash_one(left) & 0xffff) != (oid_a.hash_one(right) & 0xffff)
      }),
      "high-bit key difference must avalanche into SwissTable H1 low bits"
    );

    let off_a = OffsetBuildHasher::new();
    let off_b = OffsetBuildHasher::new();
    let offsets = [12u64, 1024, 65_536, 1 << 40];
    assert_eq!(off_a.hash_one(1024u64), off_a.hash_one(1024u64));
    assert!(
      offsets
        .iter()
        .any(|&off| off_a.hash_one(off) != off_b.hash_one(off)),
      "distinct OffsetBuildHasher instances must use independent random seeds"
    );
  }

  /// W13.2-E review R1, P1 (B10 of the landed let-go's lift). Do: put a push's pack of two windows and a part, its
  /// windows hashed elsewhere, in a store with no room for a copy of the last, so ending the pack keeps it at once; then
  /// another repository's landing of the same bytes marks every window landed and lets it go. Expect: no window is let
  /// go while the push is unlanded, the last one too, and the pack reads whole; once the push lands each may go. Red
  /// before: the last window was kept unpinned, and the let-go took it.
  #[test]
  fn end_pack_prehashed_inline_flush_must_pin_tail_window_against_b10_eviction() {
    use slates_vcs::ContentId;
    use slates_vcs::content::{LetGoRefused, WindowWork};
    /// Shape: the shortest window whose hash joins its object's.
    const WINDOW: usize = 1024;
    let pack: Vec<u8> = (0..2 * WINDOW + WINDOW / 2)
      .map(|at| u8::try_from(at % 251).unwrap())
      .collect();
    let len = crate::to_u64(pack.len());
    // Room for the pack and all but a byte of its last window's copy.
    let mut store = ContentStore::new(len + crate::to_u64(WINDOW / 2) - 1, WINDOW).unwrap();
    let mut push = Push::new(ObjectFormat::Sha1);
    for piece in pack.chunks(WINDOW) {
      let works = push.extend_pack_prehashed(&mut store, piece).unwrap();
      for digest in works.into_iter().map(WindowWork::hash) {
        push.keep_pack_window(&mut store, digest).unwrap();
      }
    }
    let last = push.end_pack_prehashed(&mut store).unwrap();
    assert!(last.is_none(), "no room for a copy, so it is kept here");
    let windows: Vec<ContentId> = pack.chunks(WINDOW).map(ContentId::of).collect();
    let lettings = |store: &mut ContentStore| -> Vec<Result<u64, LetGoRefused>> {
      let mut letting = Vec::new();
      for window in &windows {
        assert!(store.mark_landed(window));
        letting.push(store.let_go(window));
      }
      letting
    };
    assert_eq!(
      lettings(&mut store),
      [Err(LetGoRefused::Unlanded); 3],
      "no window goes while the push is unlanded"
    );
    push.finish_pack(&mut store).unwrap();
    let (identity, _) = push.stored_pack().unwrap();
    assert_eq!(store.object_bytes(&identity, len), Some(pack));
    push.landed(&mut store);
    assert!(
      lettings(&mut store).iter().all(Result::is_ok),
      "once landed, each may go"
    );
  }
}
