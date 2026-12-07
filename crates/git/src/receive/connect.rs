//! The connectivity check (A-620 part 1; §4.17.2 "A push", item 5: "every object a new commit, tree
//! or tag names is either in the push or in the repository's index", in time "proportional to the
//! new objects", walking no history; git's `check_connected` and `set_connectivity_errors`,
//! v2.50.1, which ask `rev-list --objects` for the new tips not reachable from any ref).
//!
//! The walk is of the pushed objects alone. An object the repository holds ends it, since nothing
//! enters the repository before its push has passed this check. Each pushed object names others: a
//! commit its tree and parents, a tree its entries (a submodule's commit excepted, as git's walk
//! excepts it: it lies in another repository), a tag its object. A name that is neither pushed nor
//! held makes the object, and every pushed object that reaches it, incomplete: `Shallow` when it is
//! a parent of a commit the client called shallow (the push would make the repository shallow),
//! `Missing` otherwise. An object that cannot be read is `Missing`, since what it names cannot be
//! known.
//!
//! **Zero-reinflate acceleration (Wave-3).** Commits and annotated tags are read from pre-parsed
//! metadata via [`crate::unpack::Contents::pushed_meta`] when available, falling back to
//! [`crate::unpack::Contents::content`] otherwise. For trees, worker-shard verification groups
//! deduplicate valid non-gitlink `(Kind, ObjectId)` targets into [`ChunkTreeTargets`], merged on
//! the owner shard into a strictly admission-bounded [`TreeEdgeSet`] (capped at one quarter of
//! remaining admission, released immediately once tree targets finish or overflow). When every tree
//! in the pack is covered and every unique target exists with matching [`Kind`] in `pushed` or
//! `repository`, `Pass::TreeTargets` proves every pushed tree complete without re-inflating evicted
//! trees; any missing/wrong-kind target, malformed tree, or memory-cap overflow releases
//! `TreeEdgeSet` immediately and runs the exact per-tree `judge_tree` + `Pass::Propagate` path.
//!
//! **A let-go window** (goal 93 item 2b; w-git's read sweep, precondition B1 of the landed let-go's lift, main's order
//! of 2026-11-26). A pushed object's bytes may be read through a base in a window of a landed pack that is let go (a
//! thin pack's REF_DELTA against the repository's object), and the read answers none with the window named
//! ([`crate::unpack::Contents::content_away`]). The walk then stops its turn at that object, in either pass, so the
//! push's driver brings the window back, and reads it again next turn; met again with nothing read between, the object
//! is `Missing`, as one that cannot be read is ([`crate::away`]'s one rule).
//!
//! **Bounds** (A-719: a push's working set is the slice in flight, never its history). No per-entry
//! edge table is ever built: `TreeEdgeSet` stores only unique `(Kind, ObjectId)` targets (at most
//! the pack's distinct objects, ~16 MiB for git/git vs 485 MiB for an edge table) and drops to 0
//! bytes on overflow or completion. The propagation stack is bounded by history depth times widest
//! object and charged as it grows.

use super::{Pushed, Refusal, Repository, Request, reserve};
use crate::away::WaitOnce;
use crate::object_name::{Kind, MAX_RAW_LEN, ObjectFormat, ObjectId, SHA1_RAW_LEN};
use crate::objects::{self, ObjectRefused, commit::Commit, tag::Tag};
use crate::store::PushReachability;
use crate::store::hook_view::Quantum;
use crate::store::learn::Clock;
use crate::unpack::{Placed, PushedMeta};
use crate::{Admission, Hold};

/// Derived: Knuth's 64-bit golden-ratio multiplier for hashing `(Kind, ObjectId)` tree targets.
const TARGET_HASH_MIX: u64 = 0x9e37_79b9_7f4a_7c15;

/// Format: bytes of a SHA-1/SHA-256 object id prefix folded into one 64-bit hash word.
const TARGET_HASH_WORD_BYTES: usize = core::mem::size_of::<u64>();

/// Derived: minimum power-of-two slot count for open-addressed tree-target deduplication tables.
const MIN_TARGET_TABLE_SLOTS: usize = 64;

/// Derived: cap the optional deduplicated tree-target set to one quarter (`1 / 4`) of remaining
/// admission room so mandatory pack, delta-application, and connectivity structures always retain
/// at least three-quarters of admission headroom; overflowing cleanly drops the set to `0` bytes
/// and falls back to exact per-tree checking.
const TREE_EDGE_ROOM_DIVISOR: u64 = 4;

/// Derived: linear-probing max load divisor (`1 / 2` => <= 50% load factor).
const TARGET_LOAD_DIVISOR: usize = 2;

/// Derived: geometric growth slack divisor (`1 / 4` => 1.25x growth instead of 2x power-of-two
/// doubling) bounding unused target-vector capacity slack to at most 20%.
const TARGET_GROW_SLACK_DIVISOR: usize = 4;

/// Derived: binary halving for adaptive clock pacing inside [`Walk::turn`], converging in O(log N)
/// clock samples without overshooting the turn quantum.
const WALK_QUANTUM_HALF_DIVISOR: u128 = 2;

/// Non-vacuity counters proving zero-reinflate connectivity paths executed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WalkCounters {
  /// Pushed commits and annotated tags judged directly from [`PushedMeta`] without reading bytes.
  pub meta_judged: u64,
  /// Unique deduplicated `(Kind, ObjectId)` tree targets verified in `Pass::TreeTargets`.
  pub tree_targets_verified: u64,
  /// Pushed trees skipped in `Pass::States` after `Pass::TreeTargets` proved all targets valid.
  pub trees_skipped: u64,
}

/// One unique non-gitlink target `(Kind, ObjectId)` referenced by a valid pushed tree.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct TreeTarget {
  /// Expected target object kind implied by the tree entry's mode (`Tree` or `Blob`).
  pub(crate) kind: Kind,
  /// Target object id.
  pub(crate) id: ObjectId,
}

/// Compact SHA-1 tree target (`1 + 20 = 21` bytes vs `34` bytes for `(Kind, ObjectId)`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sha1Target {
  kind: Kind,
  bytes: [u8; SHA1_RAW_LEN],
}

/// Compact SHA-256 tree target (`1 + 32 = 33` bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sha256Target {
  kind: Kind,
  bytes: [u8; MAX_RAW_LEN],
}

/// Format-exact compact storage for unique tree targets so SHA-1 pushes pay 21 bytes per unique
/// target rather than 34 bytes (`(Kind, ObjectId)` with 12 zero bytes + redundant format tag).
#[derive(Debug, Default)]
enum TargetStore {
  #[default]
  Empty,
  Sha1(Vec<Sha1Target>),
  Sha256(Vec<Sha256Target>),
}

impl TargetStore {
  /// Empty target store typed for `format`.
  fn for_format(format: ObjectFormat) -> Self {
    match format {
      ObjectFormat::Sha1 => Self::Sha1(Vec::new()),
      ObjectFormat::Sha256 => Self::Sha256(Vec::new()),
    }
  }

  /// Number of stored targets.
  fn len(&self) -> usize {
    match self {
      Self::Empty => 0,
      Self::Sha1(items) => items.len(),
      Self::Sha256(items) => items.len(),
    }
  }

  /// Allocated slot capacity of the underlying vector.
  fn capacity(&self) -> usize {
    match self {
      Self::Empty => 0,
      Self::Sha1(items) => items.capacity(),
      Self::Sha256(items) => items.capacity(),
    }
  }

  /// Size of one element for `format`.
  fn item_size(format: ObjectFormat) -> usize {
    match format {
      ObjectFormat::Sha1 => core::mem::size_of::<Sha1Target>(),
      ObjectFormat::Sha256 => core::mem::size_of::<Sha256Target>(),
    }
  }

  /// Allocated byte capacity currently held by the underlying vector.
  #[cfg(test)]
  fn byte_capacity(&self) -> u64 {
    match self {
      Self::Empty => 0,
      Self::Sha1(items) => crate::to_u64(items.capacity())
        .saturating_mul(crate::to_u64(core::mem::size_of::<Sha1Target>())),
      Self::Sha256(items) => crate::to_u64(items.capacity())
        .saturating_mul(crate::to_u64(core::mem::size_of::<Sha256Target>())),
    }
  }

  /// Ensures storage is initialized for `format` and has capacity for at least `want_cap` items.
  fn reserve_to(&mut self, format: ObjectFormat, want_cap: usize) -> bool {
    if matches!(self, Self::Empty) {
      *self = Self::for_format(format);
    }
    match (self, format) {
      (Self::Sha1(items), ObjectFormat::Sha1) => {
        let extra = want_cap.saturating_sub(items.len());
        items.try_reserve_exact(extra).is_ok()
      }
      (Self::Sha256(items), ObjectFormat::Sha256) => {
        let extra = want_cap.saturating_sub(items.len());
        items.try_reserve_exact(extra).is_ok()
      }
      _ => false,
    }
  }

  /// Appends `target` into the matching format vector.
  fn push(&mut self, target: TreeTarget) -> bool {
    match (self, target.id.format()) {
      (Self::Sha1(items), ObjectFormat::Sha1) => {
        let Ok(bytes) = <[u8; SHA1_RAW_LEN]>::try_from(target.id.as_bytes()) else {
          return false;
        };
        items.push(Sha1Target {
          kind: target.kind,
          bytes,
        });
        true
      }
      (Self::Sha256(items), ObjectFormat::Sha256) => {
        let Ok(bytes) = <[u8; MAX_RAW_LEN]>::try_from(target.id.as_bytes()) else {
          return false;
        };
        items.push(Sha256Target {
          kind: target.kind,
          bytes,
        });
        true
      }
      _ => false,
    }
  }

  /// Returns whether slot `idx` equals `target` without reconstructing an `ObjectId`.
  fn equals_at(&self, idx: usize, target: TreeTarget) -> bool {
    match (self, target.id.format()) {
      (Self::Sha1(items), ObjectFormat::Sha1) => {
        <&[u8; SHA1_RAW_LEN]>::try_from(target.id.as_bytes()).is_ok_and(|raw| {
          items
            .get(idx)
            .is_some_and(|item| item.kind == target.kind && item.bytes == *raw)
        })
      }
      (Self::Sha256(items), ObjectFormat::Sha256) => {
        <&[u8; MAX_RAW_LEN]>::try_from(target.id.as_bytes()).is_ok_and(|raw| {
          items
            .get(idx)
            .is_some_and(|item| item.kind == target.kind && item.bytes == *raw)
        })
      }
      _ => false,
    }
  }

  /// Hashes the target at slot `idx` for open-addressed table rehashing.
  fn hash_at(&self, idx: usize) -> Option<u64> {
    match self {
      Self::Empty => None,
      Self::Sha1(items) => items
        .get(idx)
        .map(|item| hash_target_bytes(item.kind, &item.bytes)),
      Self::Sha256(items) => items
        .get(idx)
        .map(|item| hash_target_bytes(item.kind, &item.bytes)),
    }
  }

  /// Reads target `idx` back as a [`TreeTarget`].
  fn get(&self, idx: usize) -> Option<TreeTarget> {
    match self {
      Self::Empty => None,
      Self::Sha1(items) => items.get(idx).and_then(|item| {
        ObjectId::from_bytes(ObjectFormat::Sha1, &item.bytes).map(|id| TreeTarget {
          kind: item.kind,
          id,
        })
      }),
      Self::Sha256(items) => items.get(idx).and_then(|item| {
        ObjectId::from_bytes(ObjectFormat::Sha256, &item.bytes).map(|id| TreeTarget {
          kind: item.kind,
          id,
        })
      }),
    }
  }

  /// Drops unused trailing capacity before shipping deduplicated targets across shards.
  fn shrink_to_fit(&mut self) {
    match self {
      Self::Empty => {}
      Self::Sha1(items) => items.shrink_to_fit(),
      Self::Sha256(items) => items.shrink_to_fit(),
    }
  }
}

/// Deduplicated non-gitlink `(Kind, ObjectId)` tree targets extracted on a worker shard for one
/// verification group (`verify_unpacked_group`).
#[derive(Debug, Default)]
pub struct ChunkTreeTargets {
  /// Compact format-exact unique targets referenced by valid trees in this group.
  targets: TargetStore,
  /// Count of valid tree entries in this group covered by `targets` (duplicates included).
  pub(crate) trees_covered: usize,
  /// True when any tree failed parsing or exceeded the worker-local dedup memory cap.
  pub(crate) malformed: bool,
}

#[cfg(test)]
impl ChunkTreeTargets {
  /// Materializes all stored unique `(Kind, ObjectId)` targets for differential oracle tests.
  pub(crate) fn targets_vec(&self) -> Vec<(Kind, ObjectId)> {
    (0..self.targets.len())
      .filter_map(|idx| self.targets.get(idx).map(|t| (t.kind, t.id)))
      .collect()
  }
}

/// Hashes `(kind, raw_bytes)` using the cryptographic digest prefix without SipHash overhead.
#[inline]
fn hash_target_bytes(kind: Kind, raw: &[u8]) -> u64 {
  let head = raw
    .first_chunk::<TARGET_HASH_WORD_BYTES>()
    .map_or(0_u64, |chunk| u64::from_le_bytes(*chunk));
  let mixed = (head ^ u64::from(kind.pack_number())).wrapping_mul(TARGET_HASH_MIX);
  mixed ^ (mixed >> u32::BITS)
}

/// Masks a 64-bit hash to a power-of-two table slot (`mask == table_len - 1`) before narrowing to
/// `W`, so 32-bit (`i686`) targets spread across all slots instead of collapsing hashes with
/// non-zero upper 32 bits onto slot `0`.
#[inline]
fn hash_slot_as<W: TryFrom<u64> + Default>(hash: u64, mask: u64) -> W {
  W::try_from(hash & mask).unwrap_or_default()
}

/// Maps a 64-bit target hash onto a `usize` open-addressed slot (`mask == table_len - 1`).
#[inline]
fn hash_slot(hash: u64, mask: usize) -> usize {
  hash_slot_as(hash, crate::to_u64(mask))
}

/// Probes `table` for a SHA-1 `(kind, raw)` target without constructing an [`ObjectId`].
#[inline]
fn probe_raw_sha1(
  table: &[u32],
  items: &[Sha1Target],
  kind: Kind,
  raw: &[u8; SHA1_RAW_LEN],
  hash: u64,
) -> Option<(usize, bool)> {
  let mask = table.len().checked_sub(1)?;
  let mut slot = hash_slot(hash, mask);
  for _ in 0..table.len() {
    let entry = *table.get(slot)?;
    if entry == 0 {
      return Some((slot, false));
    }
    let idx = usize::try_from(entry.saturating_sub(1)).ok()?;
    if items
      .get(idx)
      .is_some_and(|item| item.kind == kind && item.bytes == *raw)
    {
      return Some((slot, true));
    }
    slot = slot.wrapping_add(1) & mask;
  }
  None
}

/// Probes `table` for a SHA-256 `(kind, raw)` target without constructing an [`ObjectId`].
#[inline]
fn probe_raw_sha256(
  table: &[u32],
  items: &[Sha256Target],
  kind: Kind,
  raw: &[u8; MAX_RAW_LEN],
  hash: u64,
) -> Option<(usize, bool)> {
  let mask = table.len().checked_sub(1)?;
  let mut slot = hash_slot(hash, mask);
  for _ in 0..table.len() {
    let entry = *table.get(slot)?;
    if entry == 0 {
      return Some((slot, false));
    }
    let idx = usize::try_from(entry.saturating_sub(1)).ok()?;
    if items
      .get(idx)
      .is_some_and(|item| item.kind == kind && item.bytes == *raw)
    {
      return Some((slot, true));
    }
    slot = slot.wrapping_add(1) & mask;
  }
  None
}

/// Probes `table` for raw `(kind, raw)` against `targets`, returning `(slot, present)`.
#[inline]
fn probe_raw_slot(
  table: &[u32],
  targets: &TargetStore,
  kind: Kind,
  raw: &[u8],
  hash: u64,
) -> Option<(usize, bool)> {
  match targets {
    TargetStore::Sha1(items) => {
      let arr = <&[u8; SHA1_RAW_LEN]>::try_from(raw).ok()?;
      probe_raw_sha1(table, items, kind, arr, hash)
    }
    TargetStore::Sha256(items) => {
      let arr = <&[u8; MAX_RAW_LEN]>::try_from(raw).ok()?;
      probe_raw_sha256(table, items, kind, arr, hash)
    }
    TargetStore::Empty => None,
  }
}

/// Returns the slot index in `table` holding `target` (or the first empty slot where it belongs).
fn probe_slot(table: &[u32], targets: &TargetStore, target: TreeTarget) -> Option<(usize, bool)> {
  let mask = table.len().checked_sub(1)?;
  let hash = hash_target_bytes(target.kind, target.id.as_bytes());
  let mut slot = hash_slot(hash, mask);
  for _ in 0..table.len() {
    let entry = *table.get(slot)?;
    if entry == 0 {
      return Some((slot, false));
    }
    let idx = usize::try_from(entry.saturating_sub(1)).ok()?;
    if targets.equals_at(idx, target) {
      return Some((slot, true));
    }
    slot = slot.wrapping_add(1) & mask;
  }
  None
}

/// Rebuilds an open-addressed `u32` slot table of `new_slots` (power of two) for `targets`.
fn rehash_table(targets: &TargetStore, new_slots: usize) -> Option<Vec<u32>> {
  let mut table = Vec::new();
  table.try_reserve_exact(new_slots).ok()?;
  table.resize(new_slots, 0);
  let mask = new_slots.checked_sub(1)?;
  for idx in 0..targets.len() {
    let code = u32::try_from(idx.saturating_add(1)).ok()?;
    let hash = targets.hash_at(idx)?;
    let mut slot = hash_slot(hash, mask);
    for _ in 0..new_slots {
      let cell = table.get_mut(slot)?;
      if *cell == 0 {
        *cell = code;
        break;
      }
      slot = slot.wrapping_add(1) & mask;
    }
  }
  Some(table)
}

/// Computes the byte footprint of `target_cap` compact targets of `format`.
fn target_store_bytes(format: ObjectFormat, target_cap: usize) -> u64 {
  crate::to_u64(target_cap).saturating_mul(crate::to_u64(TargetStore::item_size(format)))
}

/// Computes the byte footprint of `table_cap` open-addressed `u32` hash slots.
fn table_slot_bytes(table_cap: usize) -> u64 {
  crate::to_u64(table_cap).saturating_mul(crate::to_u64(core::mem::size_of::<u32>()))
}

/// Target power-of-two slot count keeping open-addressed hash load <= 50%.
fn next_table_slots(current: usize, needed: usize) -> Option<usize> {
  let min_slots = needed
    .saturating_mul(TARGET_LOAD_DIVISOR)
    .max(MIN_TARGET_TABLE_SLOTS);
  if current >= min_slots {
    Some(current)
  } else {
    min_slots.checked_next_power_of_two()
  }
}

/// Target compact vector capacity using 1.25x geometric growth (`TARGET_GROW_SLACK_DIVISOR`)
/// instead of 2x power-of-two doubling, bounding unused slack to <= 20%.
fn next_target_cap(current: usize, needed: usize) -> usize {
  if current >= needed {
    return current;
  }
  let slack = current.checked_div(TARGET_GROW_SLACK_DIVISOR).unwrap_or(0);
  current
    .saturating_add(slack)
    .max(needed)
    .max(MIN_TARGET_TABLE_SLOTS)
}

/// Worker-local bounded deduplicator used inside `verify_unpacked_group` before shipping only the
/// compact shrunk unique [`TargetStore`] back to the owner shard.
pub(crate) struct LocalTargetDedup {
  format: ObjectFormat,
  targets: TargetStore,
  table: Vec<u32>,
  trees_covered: usize,
  malformed: bool,
  byte_cap: u64,
}

impl LocalTargetDedup {
  /// Starts a worker-local deduplicator bounded to `room / TREE_EDGE_ROOM_DIVISOR` bytes.
  pub(crate) fn new(format: ObjectFormat, room: u64) -> Self {
    Self {
      format,
      targets: TargetStore::for_format(format),
      table: Vec::new(),
      trees_covered: 0,
      malformed: false,
      byte_cap: room.checked_div(TREE_EDGE_ROOM_DIVISOR).unwrap_or(0),
    }
  }

  /// Marks this group unable to accelerate tree connectivity (fallback to exact `judge_tree`).
  pub(crate) fn mark_malformed(&mut self) {
    self.malformed = true;
    self.targets = TargetStore::Empty;
    self.table = Vec::new();
  }

  /// Prepares to record entries of one tree during a fused single-pass `tree::fsck_each` walk.
  #[inline]
  pub(crate) fn begin_tree(&mut self, format: ObjectFormat) {
    if self.malformed || format != self.format {
      self.mark_malformed();
    }
  }

  /// Records one decoded tree entry directly during a fused `tree::fsck_each` walk, skipping
  /// gitlinks (`Kind::Commit`) and avoiding per-entry `ObjectId` copies on duplicate hits.
  #[inline]
  pub(crate) fn record_entry(&mut self, entry: &crate::objects::tree::Entry<'_>) {
    if self.malformed {
      return;
    }
    let kind = entry.kind();
    if kind == Kind::Commit {
      return;
    }
    if !self.insert_raw(kind, entry.id) {
      self.mark_malformed();
    }
  }

  /// Completes a valid tree recorded through [`Self::begin_tree`] and [`Self::record_entry`].
  #[inline]
  pub(crate) fn finish_tree(&mut self) {
    if !self.malformed {
      self.trees_covered = self.trees_covered.saturating_add(1);
    }
  }

  /// Inserts raw `(kind, raw)` into the worker-local table, probing existing slots before growing
  /// so repeated targets across consecutive tree revisions pay zero capacity checks or copies.
  #[inline]
  fn insert_raw(&mut self, kind: Kind, raw: &[u8]) -> bool {
    let hash = hash_target_bytes(kind, raw);
    let mut cached_slot = None;
    if !self.table.is_empty() {
      let Some((slot, present)) = probe_raw_slot(&self.table, &self.targets, kind, raw, hash)
      else {
        return false;
      };
      if present {
        return true;
      }
      cached_slot = Some(slot);
    }
    self.insert_raw_miss(kind, raw, hash, cached_slot)
  }

  /// Cold path of [`Self::insert_raw`] for a genuinely new target not yet in `self.table`.
  #[cold]
  fn insert_raw_miss(
    &mut self,
    kind: Kind,
    raw: &[u8],
    hash: u64,
    cached_slot: Option<usize>,
  ) -> bool {
    let prev_table_len = self.table.len();
    let next_len = self.targets.len().saturating_add(1);
    if !self.ensure_capacity(next_len) {
      return false;
    }
    let slot = match cached_slot {
      Some(slot) if self.table.len() == prev_table_len => slot,
      _ => {
        let Some((slot, present)) = probe_raw_slot(&self.table, &self.targets, kind, raw, hash)
        else {
          return false;
        };
        if present {
          return true;
        }
        slot
      }
    };
    let Ok(code) = u32::try_from(next_len) else {
      return false;
    };
    if !self.push_raw(kind, raw) {
      return false;
    }
    if let Some(cell) = self.table.get_mut(slot) {
      *cell = code;
      true
    } else {
      false
    }
  }

  /// Appends a raw `(kind, raw)` target into `self.targets` without constructing an `ObjectId`.
  fn push_raw(&mut self, kind: Kind, raw: &[u8]) -> bool {
    match &mut self.targets {
      TargetStore::Sha1(items) => {
        let Ok(bytes) = <[u8; SHA1_RAW_LEN]>::try_from(raw) else {
          return false;
        };
        items.push(Sha1Target { kind, bytes });
        true
      }
      TargetStore::Sha256(items) => {
        let Ok(bytes) = <[u8; MAX_RAW_LEN]>::try_from(raw) else {
          return false;
        };
        items.push(Sha256Target { kind, bytes });
        true
      }
      TargetStore::Empty => false,
    }
  }

  /// Grows `targets` and `table` within `self.byte_cap`.
  fn ensure_capacity(&mut self, needed: usize) -> bool {
    let Some(want_table) = next_table_slots(self.table.len(), needed) else {
      return false;
    };
    let want_targets = next_target_cap(self.targets.capacity(), needed);
    if want_table == self.table.len() && want_targets == self.targets.capacity() {
      return true;
    }
    let want_bytes =
      target_store_bytes(self.format, want_targets).saturating_add(table_slot_bytes(want_table));
    if want_bytes > self.byte_cap {
      return false;
    }
    if want_targets > self.targets.capacity() && !self.targets.reserve_to(self.format, want_targets)
    {
      return false;
    }
    if want_table > self.table.len() {
      let Some(rehashed) = rehash_table(&self.targets, want_table) else {
        return false;
      };
      self.table = rehashed;
    }
    true
  }

  /// Drops the hash index and shrinks unused vector capacity before shipping across shards.
  pub(crate) fn finish(mut self) -> ChunkTreeTargets {
    self.targets.shrink_to_fit();
    ChunkTreeTargets {
      targets: self.targets,
      trees_covered: self.trees_covered,
      malformed: self.malformed,
    }
  }
}

/// Bounded, admission-charged deduplicated set of all unique `(Kind, ObjectId)` targets referenced
/// by pushed trees across all verified worker groups.
#[derive(Debug, Default)]
pub(crate) struct TreeEdgeSet {
  targets: TargetStore,
  table: Vec<u32>,
  trees_covered: usize,
  invalidated: bool,
  targets_charged: u64,
  table_charged: u64,
  targets_holds: Vec<Hold>,
  table_holds: Vec<Hold>,
}

impl TreeEdgeSet {
  /// Merges one worker group's deduplicated [`ChunkTreeTargets`] into this set within admission
  /// bounds; any malformed tree or memory-cap overflow releases all holds and marks the set
  /// invalidated so `Walk` falls back cleanly to exact per-tree `judge_tree`.
  pub(crate) fn merge_chunk(&mut self, chunk: ChunkTreeTargets, admission: &mut Admission) {
    if self.invalidated {
      return;
    }
    if chunk.malformed {
      self.invalidate(admission);
      return;
    }
    for idx in 0..chunk.targets.len() {
      let Some(target) = chunk.targets.get(idx) else {
        self.invalidate(admission);
        return;
      };
      if !self.insert(target, admission) {
        self.invalidate(admission);
        return;
      }
    }
    self.trees_covered = self.trees_covered.saturating_add(chunk.trees_covered);
  }

  /// Invalidates this set, freeing all buffers and returning every admission hold immediately.
  pub(crate) fn invalidate(&mut self, admission: &mut Admission) {
    self.invalidated = true;
    self.release(admission);
  }

  /// Drops the open-addressed hash table immediately once insertion finishes (entering
  /// `Pass::TreeTargets`), releasing its memory and admission holds while keeping only the
  /// compact sequential target list for the pass.
  pub(crate) fn finish_inserting(&mut self, admission: &mut Admission) {
    for hold in self.table_holds.drain(..) {
      admission.release(hold);
    }
    self.table_holds = Vec::new();
    self.table = Vec::new();
    self.table_charged = 0;
  }

  /// Frees all buffers and returns every admission hold to `admission`.
  pub(crate) fn release(&mut self, admission: &mut Admission) {
    self.finish_inserting(admission);
    for hold in self.targets_holds.drain(..) {
      admission.release(hold);
    }
    self.targets_holds = Vec::new();
    self.targets = TargetStore::Empty;
    self.targets_charged = 0;
  }

  /// Live heap bytes currently retained by `targets` plus `table` (used by memory-bound tests).
  #[cfg(test)]
  pub(crate) fn retained_bytes(&self) -> u64 {
    self
      .targets
      .byte_capacity()
      .saturating_add(table_slot_bytes(self.table.capacity()))
  }

  /// Live heap bytes currently retained by the hash index `table` alone (used by tests).
  #[cfg(test)]
  pub(crate) fn table_retained_bytes(&self) -> u64 {
    table_slot_bytes(self.table.capacity())
  }

  /// Whether this set covers all `total_trees` tree objects in the pack without invalidation.
  fn covers_all(&self, total_trees: usize) -> bool {
    !self.invalidated && total_trees > 0 && self.trees_covered == total_trees
  }

  /// Returns the unique target at cursor `at`.
  fn get(&self, at: usize) -> Option<TreeTarget> {
    self.targets.get(at)
  }

  /// Inserts `target`, charging incremental growth against `admission` up to
  /// `admission.left() / TREE_EDGE_ROOM_DIVISOR`.
  fn insert(&mut self, target: TreeTarget, admission: &mut Admission) -> bool {
    let next_len = self.targets.len().saturating_add(1);
    if !self.ensure_capacity(target.id.format(), next_len, admission) {
      return false;
    }
    let Some((slot, present)) = probe_slot(&self.table, &self.targets, target) else {
      return false;
    };
    if present {
      return true;
    }
    let Ok(code) = u32::try_from(next_len) else {
      return false;
    };
    if !self.targets.push(target) {
      return false;
    }
    if let Some(cell) = self.table.get_mut(slot) {
      *cell = code;
      true
    } else {
      false
    }
  }

  /// Grows `targets` and `table` while holding incremental byte deltas against `admission`.
  fn ensure_capacity(
    &mut self,
    format: ObjectFormat,
    needed: usize,
    admission: &mut Admission,
  ) -> bool {
    let Some(want_table) = next_table_slots(self.table.len(), needed) else {
      return false;
    };
    let want_targets = next_target_cap(self.targets.capacity(), needed);
    if want_table == self.table.len() && want_targets == self.targets.capacity() {
      return true;
    }
    let delta_targets =
      target_store_bytes(format, want_targets).saturating_sub(self.targets_charged);
    let delta_table = table_slot_bytes(want_table).saturating_sub(self.table_charged);
    if !self.charge_growth(delta_targets, delta_table, admission) {
      return false;
    }
    if want_targets > self.targets.capacity() && !self.targets.reserve_to(format, want_targets) {
      return false;
    }
    if want_table > self.table.len() {
      let Some(rehashed) = rehash_table(&self.targets, want_table) else {
        return false;
      };
      self.table = rehashed;
    }
    true
  }

  /// Charges incremental `targets` and `table` byte growth against `admission` within the quarter-room
  /// cap, keeping their holds separate so `table` is released eagerly at `Pass::TreeTargets`.
  fn charge_growth(
    &mut self,
    delta_targets: u64,
    delta_table: u64,
    admission: &mut Admission,
  ) -> bool {
    let total_delta = delta_targets.saturating_add(delta_table);
    let cap = admission
      .left()
      .checked_div(TREE_EDGE_ROOM_DIVISOR)
      .unwrap_or(0);
    if total_delta > cap {
      return false;
    }
    if delta_targets > 0 {
      let Ok(hold) = admission.hold(delta_targets) else {
        return false;
      };
      self.targets_holds.push(hold);
      self.targets_charged = self.targets_charged.saturating_add(delta_targets);
    }
    if delta_table > 0 {
      let Ok(hold) = admission.hold(delta_table) else {
        return false;
      };
      self.table_holds.push(hold);
      self.table_charged = self.table_charged.saturating_add(delta_table);
    }
    true
  }
}

/// Adaptive per-turn clock pacer for [`Walk::turn`]: starts at stride 1 so `quantum.ns == 0`
/// executes strictly one unit, and scales batch sizes from measured elapsed time while resetting
/// on pass transitions.
struct WalkPace {
  deadline: u64,
  last_sample: u64,
  stride: usize,
}

impl WalkPace {
  /// Starts pacing a turn from `start` until `deadline`.
  fn new(start: u64, deadline: u64) -> Self {
    Self {
      deadline,
      last_sample: start,
      stride: 1,
    }
  }

  /// Samples `clock`, updates `stride`, and returns `true` once `deadline` has been reached.
  fn check(&mut self, clock: &mut dyn Clock, ran: usize, transitioned: bool) -> bool {
    let now = clock.now_ns();
    if now >= self.deadline {
      return true;
    }
    let elapsed = now.saturating_sub(self.last_sample);
    self.last_sample = now;
    if transitioned {
      self.stride = 1;
      return false;
    }
    let doubled = self.stride.saturating_add(self.stride).max(1);
    if elapsed == 0 {
      self.stride = doubled;
      return false;
    }
    let target = u128::from(self.deadline.saturating_sub(now))
      .checked_div(WALK_QUANTUM_HALF_DIVISOR)
      .unwrap_or(0);
    let units = u128::from(crate::to_u64(ran))
      .saturating_mul(target)
      .checked_div(u128::from(elapsed))
      .unwrap_or(1);
    let next = usize::try_from(units).unwrap_or(usize::MAX);
    self.stride = next.clamp(1, doubled);
    false
  }
}

/// Derived: bit width of each word in [`Walk::referenced`].
const REFERENCED_WORD_BITS: usize = u64::BITS as usize;

/// Marks pushed object index `pos` as having in-degree >= 1 from another pushed object.
#[inline]
fn mark_referenced(bits: &mut [u64], pos: usize) {
  let word = pos / REFERENCED_WORD_BITS;
  let bit = pos % REFERENCED_WORD_BITS;
  if let Some(slot) = bits.get_mut(word) {
    *slot |= 1_u64 << bit;
  }
}

/// Returns whether pushed object index `pos` was referenced by another pushed object.
#[inline]
fn is_referenced(bits: &[u64], pos: usize) -> bool {
  let word = pos / REFERENCED_WORD_BITS;
  let bit = pos % REFERENCED_WORD_BITS;
  bits
    .get(word)
    .is_some_and(|slot| (*slot & (1_u64 << bit)) != 0)
}

/// Whether a command's new tip is connected; worse states order later.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum Connected {
  /// Everything it reaches is pushed or held.
  #[default]
  Complete,
  /// It reaches a commit the client called shallow whose parent nothing holds (git's "shallow
  /// update not allowed").
  Shallow,
  /// It reaches an object nothing holds, or one that cannot be read (git's "missing necessary
  /// objects").
  Missing,
}

/// Where a walk of one pushed object stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mark {
  /// Not reached.
  New,
  /// On the stack.
  Open,
  /// Its state is final.
  Done,
}

/// Each command's connectivity, in order: a delete is `Complete`; a new tip pushed has its walk's
/// state; a new tip not pushed is `Complete` when the repository holds it and `Missing` otherwise.
/// The walk run whole ([`Walk`], one turn with no end to its quantum).
pub fn connectivity<R: Repository + ?Sized>(
  request: &Request,
  pushed: &Pushed<'_>,
  repository: &R,
  admission: &mut Admission,
) -> Result<Vec<Connected>, Refusal> {
  let mut walk = Walk::new(request, pushed, admission)?;
  let mut stopped = Stopped;
  while !matches!(
    walk.turn(
      (request, pushed, repository),
      admission,
      unbounded(&mut stopped),
    )?,
    WalkStep::Done
  ) {}
  walk.connected(request, pushed, repository)
}

/// A quantum over `stopped` with no end: a whole walk in one turn.
pub(crate) fn unbounded(stopped: &mut Stopped) -> Quantum<'_> {
  Quantum {
    clock: stopped,
    ns: u64::MAX,
  }
}

/// A clock that never moves: a quantum over it never ends.
#[derive(Debug, Default)]
pub(crate) struct Stopped;

impl Clock for Stopped {
  fn now_ns(&mut self) -> u64 {
    0
  }
}

/// Where a walk stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Pass {
  /// Deduplicated unique `(Kind, ObjectId)` tree targets verified before scanning per-object states.
  TreeTargets,
  /// Each object's own edges out of the pack judged.
  States,
  /// The worst state carried back from each pushed tip, depth first.
  Propagate,
  /// Every tip's state is final.
  Done,
}

/// A frame of the propagation's stack.
#[derive(Clone, Copy, Debug)]
enum Frame {
  /// An object reached from the frame at `parent` (none for a tip), to open, or to fold into it when already done.
  Enter {
    /// The object, by position.
    node: usize,
    /// Where its parent's exit frame is on the stack.
    parent: Option<usize>,
  },
  /// An open object waiting for the children it reached: the worst state folded into it so far.
  Exit {
    /// The object, by position.
    node: usize,
    /// The worst of its own state and its finished children's.
    worst: Connected,
    /// Where its parent's exit frame is on the stack.
    parent: Option<usize>,
  },
}

/// A read push's connectivity walk stopped for a let-go window, or progressed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WalkStep {
  /// More units remain within the current turn's quantum.
  More,
  /// A read met a let-go window: stop this turn now so the driver brings it back before retrying.
  Away,
  /// Every tip's connectivity is final.
  Done,
}

/// The connectivity check made a turn at a time (A-719; the module docs): optionally verifies all
/// deduplicated unique tree targets in `Pass::TreeTargets`, then judges pushed commits/tags (and
/// trees on fallback) in pack order, then propagates worst states only when some object is
/// incomplete.
#[derive(Debug)]
pub(crate) struct Walk {
  /// The commits the client called shallow, sorted.
  shallow: Vec<ObjectId>,
  /// Each pushed object's state, in pack order: its own until the propagation, then final for every object it reached.
  states: Vec<Connected>,
  /// Compact 1-bit-per-pushed-object bitset recording whether each pushed object is targeted by an
  /// edge from another pushed object (in-degree >= 1 in the pushed DAG), populated during Pass 1.
  referenced: Vec<u64>,
  /// Whether the first pass found an object incomplete of its own.
  incomplete: bool,
  /// Deduplicated unique tree targets from worker verification groups; released as soon as
  /// `Pass::TreeTargets` finishes or falls back.
  tree_edges: TreeEdgeSet,
  /// True once `Pass::TreeTargets` verified every unique target across all pushed trees.
  trees_verified: bool,
  /// The pass under way.
  pass: Pass,
  /// The next target/object/command cursor of the active pass.
  at: usize,
  /// The propagation's stack: the open path's exit frames and the children they wait on.
  stack: Vec<Frame>,
  /// Where each object's propagation stands; empty unless the propagation runs.
  marks: Vec<Mark>,
  /// The let-go window the walk last stopped at, kept across its turns ([`crate::away`]'s one rule).
  wait: WaitOnce<u64>,
  /// Non-vacuity counters for zero-reinflate connectivity paths.
  counters: WalkCounters,
}

impl Walk {
  /// A walk of `pushed`, the objects `request`'s pack brought, without pre-collected tree targets.
  pub(crate) fn new(
    request: &Request,
    pushed: &Pushed<'_>,
    admission: &mut Admission,
  ) -> Result<Walk, Refusal> {
    Walk::new_with_trees(request, pushed, TreeEdgeSet::default(), admission)
  }

  /// A walk of `pushed` using pre-collected deduplicated `tree_edges` when they cover every tree
  /// object in `pushed`; otherwise `tree_edges` is released immediately before entering
  /// `Pass::States`.
  pub(crate) fn new_with_trees(
    request: &Request,
    pushed: &Pushed<'_>,
    mut tree_edges: TreeEdgeSet,
    admission: &mut Admission,
  ) -> Result<Walk, Refusal> {
    let total_trees = pushed
      .objects()
      .iter()
      .filter(|object| object.kind == Kind::Tree)
      .count();
    let pass = if tree_edges.covers_all(total_trees) {
      // No more insertions will happen: drop the open-addressed hash table immediately before
      // starting `Pass::TreeTargets`, freeing its pages and admission holds early.
      tree_edges.finish_inserting(admission);
      Pass::TreeTargets
    } else {
      tree_edges.release(admission);
      Pass::States
    };
    let count = pushed.objects().len();
    let tables = match alloc_walk_tables(request, count, admission) {
      Ok(tables) => tables,
      Err(refusal) => {
        tree_edges.release(admission);
        return Err(refusal);
      }
    };
    Ok(Walk {
      shallow: tables.shallow,
      states: tables.states,
      referenced: tables.referenced,
      incomplete: false,
      tree_edges,
      trees_verified: false,
      pass,
      at: 0,
      stack: Vec::new(),
      marks: Vec::new(),
      wait: WaitOnce::default(),
      counters: WalkCounters::default(),
    })
  }

  /// Non-vacuity counters collected during this connectivity walk.
  pub(crate) fn counters(&self) -> WalkCounters {
    self.counters
  }

  /// Live `(total_bytes, table_bytes)` retained by `tree_edges` (for memory-bound tests).
  #[cfg(test)]
  pub(crate) fn tree_edges_retained_bytes(&self) -> (u64, u64) {
    (
      self.tree_edges.retained_bytes(),
      self.tree_edges.table_retained_bytes(),
    )
  }

  /// One turn of the walk over `request`'s `pushed` objects and `repository`, for `quantum` and at
  /// least one unit of work: whether the walk is done, needs another turn, or paused for a let-go window.
  pub(crate) fn turn<R: Repository + ?Sized>(
    &mut self,
    (request, pushed, repository): (&Request, &Pushed<'_>, &R),
    admission: &mut Admission,
    quantum: Quantum<'_>,
  ) -> Result<WalkStep, Refusal> {
    let Quantum { clock, ns } = quantum;
    let start = clock.now_ns();
    let mut pace = WalkPace::new(start, start.saturating_add(ns));
    while self.pass != Pass::Done {
      let before_pass = self.pass;
      let mut ran = 0usize;
      while ran < pace.stride && self.pass == before_pass {
        if self.unit((request, pushed, repository), admission)? == WalkStep::Away {
          return Ok(WalkStep::Away);
        }
        ran = ran.saturating_add(1);
      }
      if self.pass == Pass::Done {
        return Ok(WalkStep::Done);
      }
      if pace.check(clock, ran, self.pass != before_pass) {
        break;
      }
    }
    Ok(if self.pass == Pass::Done {
      WalkStep::Done
    } else {
      WalkStep::More
    })
  }

  /// One unit of the walk: one deduplicated tree target, one object of the first pass, its end,
  /// or a frame of the propagation; `WalkStep::Away` when stopped at a let-go window.
  fn unit<R: Repository + ?Sized>(
    &mut self,
    (request, pushed, repository): (&Request, &Pushed<'_>, &R),
    admission: &mut Admission,
  ) -> Result<WalkStep, Refusal> {
    match self.pass {
      Pass::TreeTargets => Ok(self.tree_target_unit(pushed, repository, admission)),
      Pass::States => match pushed.objects().get(self.at) {
        Some(object) => self.judge(object, (request, pushed, repository)),
        None => {
          self.propagation_begun(admission)?;
          Ok(WalkStep::More)
        }
      },
      Pass::Propagate => self.propagation_unit((request, pushed), admission),
      Pass::Done => Ok(WalkStep::Done),
    }
  }

  /// Verifies one deduplicated unique tree target in `Pass::TreeTargets`, pausing on a let-go
  /// repository window, falling back cleanly to per-tree `Pass::States` on any missing/wrong-kind
  /// target, and releasing `tree_edges` as soon as the pass ends.
  fn tree_target_unit<R: Repository + ?Sized>(
    &mut self,
    pushed: &Pushed<'_>,
    repository: &R,
    admission: &mut Admission,
  ) -> WalkStep {
    let Some(target) = self.tree_edges.get(self.at) else {
      self.trees_verified = true;
      self.tree_edges.release(admission);
      self.pass = Pass::States;
      self.at = 0;
      return WalkStep::More;
    };
    match check_tree_target(target, pushed, repository, &mut self.referenced) {
      TargetVerdict::Complete => {
        self.wait.answered();
        self.counters.tree_targets_verified = self.counters.tree_targets_verified.saturating_add(1);
        self.at = self.at.saturating_add(1);
        WalkStep::More
      }
      TargetVerdict::Away(away) if self.wait.waits(Some(away)) => WalkStep::Away,
      TargetVerdict::Missing | TargetVerdict::Away(_) => {
        self.wait.answered();
        self.trees_verified = false;
        self.referenced.fill(0);
        self.tree_edges.release(admission);
        self.pass = Pass::States;
        self.at = 0;
        WalkStep::More
      }
    }
  }

  /// The first pass's object: its own edges out of the pack judged; or, its read stopped at a let-go window to wait
  /// for, nothing judged and `WalkStep::Away` (the module docs).
  fn judge<R: Repository + ?Sized>(
    &mut self,
    object: &Placed,
    (request, pushed, repository): (&Request, &Pushed<'_>, &R),
  ) -> Result<WalkStep, Refusal> {
    if object.kind == Kind::Tree && self.trees_verified {
      self.wait.answered();
      self.counters.trees_skipped = self.counters.trees_skipped.saturating_add(1);
      self.at = self.at.saturating_add(1);
      return Ok(WalkStep::More);
    }
    // Blobs name no edges, and an object whose collision-checked identity already lives in
    // `repository` is already complete (matching `connected()` and out-of-pack edge checks).
    if object.kind == Kind::Blob || repository.holds(&object.id) {
      self.wait.answered();
      self.at = self.at.saturating_add(1);
      return Ok(WalkStep::More);
    }
    let judged = if object.kind == Kind::Tree {
      judge_tree(
        self.at,
        (request.format, pushed, repository),
        &mut self.referenced,
      )
    } else {
      let shallow = self.is_shallow(object);
      let (judged, used_meta) = judge_object(
        (self.at, object, shallow),
        (request.format, pushed, repository),
        &mut self.referenced,
      )?;
      if used_meta {
        self.counters.meta_judged = self.counters.meta_judged.saturating_add(1);
      }
      judged
    };
    let state = match judged {
      Judge::State(state) => {
        self.wait.answered();
        state
      }
      Judge::Away(away) if self.wait.waits(Some(away)) => return Ok(WalkStep::Away),
      Judge::Missing | Judge::Away(_) => Connected::Missing,
    };
    self.incomplete |= state != Connected::Complete;
    if let Some(slot) = self.states.get_mut(self.at) {
      *slot = state;
    }
    self.at = self.at.saturating_add(1);
    Ok(WalkStep::More)
  }

  /// Whether `object` is a commit the client marked shallow.
  fn is_shallow(&self, object: &Placed) -> bool {
    object.kind == Kind::Commit
      && !self.shallow.is_empty()
      && self.shallow.binary_search(&object.id).is_ok()
  }

  /// The first pass ended: done when no object is incomplete of its own (the module docs), else the propagation begun
  /// from the first command's tip, its marks charged before they are made.
  fn propagation_begun(&mut self, admission: &mut Admission) -> Result<(), Refusal> {
    self.at = 0;
    if !self.incomplete {
      self.pass = Pass::Done;
      return Ok(());
    }
    let count = self.states.len();
    admission
      .charge_items::<Mark>(count)
      .map_err(Refusal::PastAdmission)?;
    reserve(&mut self.marks, count)?;
    self.marks.resize(count, Mark::New);
    self.pass = Pass::Propagate;
    Ok(())
  }

  /// One unit of the propagation: the top frame handled; with none, the next command's pushed tip entered; with no
  /// command left, the propagation done and its tables given back. `WalkStep::Away` when stopped at an object whose
  /// read met a let-go window ([`Walk::enter`]).
  fn propagation_unit(
    &mut self,
    (request, pushed): (&Request, &Pushed<'_>),
    admission: &mut Admission,
  ) -> Result<WalkStep, Refusal> {
    match self.stack.pop() {
      Some(Frame::Enter { node, parent }) => {
        self.enter(node, parent, (request.format, pushed), admission)
      }
      Some(Frame::Exit {
        node,
        worst,
        parent,
      }) => {
        let state = match self.states.get_mut(node) {
          Some(state) => {
            *state = (*state).max(worst);
            *state
          }
          None => worst,
        };
        if let Some(mark) = self.marks.get_mut(node) {
          *mark = Mark::Done;
        }
        self.fold(parent, state);
        Ok(WalkStep::More)
      }
      None => {
        let Some(command) = request.commands.get(self.at) else {
          self.stack = Vec::new();
          self.marks = Vec::new();
          self.pass = Pass::Done;
          return Ok(WalkStep::Done);
        };
        self.at = self.at.saturating_add(1);
        match pushed.position(&command.new) {
          Some(tip) if !command.is_delete() => {
            self.push(
              Frame::Enter {
                node: tip,
                parent: None,
              },
              admission,
            )?;
            Ok(WalkStep::More)
          }
          _ => Ok(WalkStep::More),
        }
      }
    }
  }

  /// `node`, reached from the exit frame at `parent`: folded into it when already done; else opened, its exit frame
  /// pushed and each child not yet done entered after it, a done child folded at once. An object whose read met a
  /// let-go window to wait for is left as it was, its frame put back to be entered again, and `WalkStep::Away`
  /// answered (the module docs); one that cannot be read otherwise is `Missing`.
  fn enter(
    &mut self,
    node: usize,
    parent: Option<usize>,
    (format, pushed): (ObjectFormat, &Pushed<'_>),
    admission: &mut Admission,
  ) -> Result<WalkStep, Refusal> {
    match self.marks.get(node) {
      Some(Mark::New) => {}
      Some(Mark::Done) => {
        let state = self.states.get(node).copied().unwrap_or(Connected::Missing);
        self.fold(parent, state);
        return Ok(WalkStep::More);
      }
      // An object open on the path below cannot be reached again, its names being its children's hashes; nothing
      // to fold.
      Some(Mark::Open) | None => return Ok(WalkStep::More),
    }
    if let Some(mark) = self.marks.get_mut(node) {
      *mark = Mark::Open;
    }
    let own = self.states.get(node).copied().unwrap_or(Connected::Missing);
    let exit = self.stack.len();
    self.push(
      Frame::Exit {
        node,
        worst: own,
        parent,
      },
      admission,
    )?;
    let Some(object) = pushed.objects().get(node) else {
      return Ok(WalkStep::More);
    };
    let mut worst = own;
    let mut refused = None;
    let Self {
      stack,
      marks,
      states,
      ..
    } = self;
    let (read, _) = edges_of((node, object), (format, pushed), &mut |target, _| {
      let Some(child) = pushed.position(&target) else {
        return;
      };
      match marks.get(child) {
        Some(Mark::Done) => {
          worst = worst.max(states.get(child).copied().unwrap_or(Connected::Missing));
        }
        Some(Mark::New) if refused.is_none() => {
          if let Err(past) = grown(stack, admission) {
            refused = Some(past);
            return;
          }
          stack.push(Frame::Enter {
            node: child,
            parent: Some(exit),
          });
        }
        _ => {}
      }
    })?;
    if read {
      self.wait.answered();
    } else if self.wait.waits(pushed.away()) {
      // Nothing was entered under it: its exit frame goes, and its own frame takes the place again.
      self.stack.truncate(exit);
      if let Some(mark) = self.marks.get_mut(node) {
        *mark = Mark::New;
      }
      self.push(Frame::Enter { node, parent }, admission)?;
      return Ok(WalkStep::Away);
    } else {
      worst = Connected::Missing;
    }
    if let Some(Frame::Exit { worst: folded, .. }) = self.stack.get_mut(exit) {
      *folded = (*folded).max(worst);
    }
    refused.map_or(Ok(WalkStep::More), Err)
  }

  /// `state` folded into the exit frame at `parent`, if any.
  fn fold(&mut self, parent: Option<usize>, state: Connected) {
    if let Some(Frame::Exit { worst, .. }) = parent.and_then(|at| self.stack.get_mut(at)) {
      *worst = (*worst).max(state);
    }
  }

  /// `frame` pushed on the stack, its growth charged first.
  fn push(&mut self, frame: Frame, admission: &mut Admission) -> Result<(), Refusal> {
    grown(&mut self.stack, admission)?;
    self.stack.push(frame);
    Ok(())
  }

  /// Each command's connectivity once the walk is done ([`connectivity`]'s answer), charged a
  /// state a command.
  pub(crate) fn connected<R: Repository + ?Sized>(
    &self,
    request: &Request,
    pushed: &Pushed<'_>,
    repository: &R,
  ) -> Result<Vec<Connected>, Refusal> {
    let mut connected = Vec::new();
    reserve(&mut connected, request.commands.len())?;
    for command in &request.commands {
      let state = match pushed.position(&command.new) {
        _ if command.is_delete() => Connected::Complete,
        Some(at) => self.states.get(at).copied().unwrap_or(Connected::Missing),
        None if repository.holds(&command.new) => Connected::Complete,
        None => Connected::Missing,
      };
      connected.push(state);
    }
    Ok(connected)
  }

  /// Exact zero-indegree DAG reachability summary over the pack's newly pushed objects once the
  /// first pass completes: every unreferenced new object must be a non-delete command target tip;
  /// the first orphan bails immediately to [`PushReachability::HasUnreachable`].
  pub(crate) fn reachability<R: Repository + ?Sized>(
    &self,
    request: &Request,
    pushed: &Pushed<'_>,
    repository: &R,
    admission: &mut Admission,
  ) -> Result<PushReachability, Refusal> {
    if pushed.objects().is_empty() {
      return Ok(PushReachability::Roots(Vec::new()));
    }
    if self.incomplete {
      return Ok(PushReachability::HasUnreachable);
    }
    let tips = command_tips(request, admission)?;
    let mut roots = Vec::new();
    for (at, object) in pushed.objects().iter().enumerate() {
      if is_referenced(&self.referenced, at)
        || pushed.position(&object.id) != Some(at)
        || repository.holds(&object.id)
      {
        continue;
      }
      if tips.binary_search(&object.id).is_err() {
        return Ok(PushReachability::HasUnreachable);
      }
      admission
        .charge_items::<ObjectId>(1)
        .map_err(Refusal::PastAdmission)?;
      reserve(&mut roots, 1)?;
      roots.push(object.id);
    }
    Ok(PushReachability::Roots(roots))
  }
}

/// Sorted, deduplicated target ids of all non-delete commands in `request`, charged to `admission`.
fn command_tips(request: &Request, admission: &mut Admission) -> Result<Vec<ObjectId>, Refusal> {
  let count = request
    .commands
    .iter()
    .filter(|command| !command.is_delete())
    .count();
  admission
    .charge_items::<ObjectId>(count)
    .map_err(Refusal::PastAdmission)?;
  let mut tips = Vec::new();
  reserve(&mut tips, count)?;
  for command in &request.commands {
    if !command.is_delete() {
      tips.push(command.new);
    }
  }
  tips.sort_unstable();
  tips.dedup();
  Ok(tips)
}

/// Verdict for one deduplicated tree target in `Pass::TreeTargets`.
enum TargetVerdict {
  /// Target exists in `pushed` or `repository` with matching [`Kind`].
  Complete,
  /// Target is absent or has a different [`Kind`].
  Missing,
  /// Lookup in `repository` met a let-go pack window.
  Away(u64),
}

/// Admission-charged working tables allocated for [`Walk::new_with_trees`].
struct WalkTables {
  /// Per-pushed-object connectivity verdict.
  states: Vec<Connected>,
  /// Compact 1-bit-per-pushed-object zero-indegree reference bitset.
  referenced: Vec<u64>,
  /// Sorted shallow commit ids from the push request.
  shallow: Vec<ObjectId>,
}

/// Allocates and admission-charges the per-object state, zero-indegree bitset, and sorted shallow
/// tables for [`Walk::new_with_trees`].
fn alloc_walk_tables(
  request: &Request,
  count: usize,
  admission: &mut Admission,
) -> Result<WalkTables, Refusal> {
  let words = count.div_ceil(REFERENCED_WORD_BITS);
  admission
    .charge_items::<Connected>(count)
    .map_err(Refusal::PastAdmission)?;
  admission
    .charge_items::<u64>(words)
    .map_err(Refusal::PastAdmission)?;
  let mut states = Vec::new();
  reserve(&mut states, count)?;
  states.resize(count, Connected::Complete);
  let mut referenced = Vec::new();
  reserve(&mut referenced, words)?;
  referenced.resize(words, 0);
  let shallow = sorted(&request.shallow, admission)?;
  Ok(WalkTables {
    states,
    referenced,
    shallow,
  })
}

/// Checks one deduplicated tree target against `pushed` then `repository`, marking `referenced`
/// when the target is in `pushed` with matching [`Kind`].
fn check_tree_target<R: Repository + ?Sized>(
  target: TreeTarget,
  pushed: &Pushed<'_>,
  repository: &R,
  referenced: &mut [u64],
) -> TargetVerdict {
  if let Some(pos) = pushed.position_raw(target.id.as_bytes()) {
    return if pushed.kind_at(pos) == Some(target.kind) {
      mark_referenced(referenced, pos);
      TargetVerdict::Complete
    } else {
      TargetVerdict::Missing
    };
  }
  match repository.kind(&target.id) {
    Some(actual) if actual == target.kind => TargetVerdict::Complete,
    Some(_) => TargetVerdict::Missing,
    None => repository
      .away()
      .map_or(TargetVerdict::Missing, TargetVerdict::Away),
  }
}

/// Room for one more frame on `stack`: when it is full, its capacity doubled (one frame at least), the growth charged
/// to `admission` before it is made.
fn grown(stack: &mut Vec<Frame>, admission: &mut Admission) -> Result<(), Refusal> {
  if stack.len() < stack.capacity() {
    return Ok(());
  }
  let more = stack.capacity().max(1);
  admission
    .charge_items::<Frame>(more)
    .map_err(Refusal::PastAdmission)?;
  reserve(stack, more)
}

/// Outcome of judging one pushed object's direct edges in [`Walk::judge`].
#[derive(Clone, Copy)]
enum Judge {
  /// Object and all its edges were judged.
  State(Connected),
  /// Object could not be read or parsed (not caused by a let-go window).
  Missing,
  /// Object or an edge lookup met a let-go pack window identified by its away token.
  Away(u64),
}

/// Judges a pushed commit or tag at `at` by checking every outgoing edge's presence and expected
/// [`Kind`] against `pushed` then `repository`, marking targets in `pushed` inside `referenced`
/// and returning `(judge, used_preparsed_meta)`.
fn judge_object<R: Repository + ?Sized>(
  (at, object, shallow_commit): (usize, &Placed, bool),
  (format, pushed, repository): (ObjectFormat, &Pushed<'_>, &R),
  referenced: &mut [u64],
) -> Result<(Judge, bool), Refusal> {
  let mut state = Connected::Complete;
  let mut repo_away = None;
  let (read, used_meta) = edges_of((at, object), (format, pushed), &mut |target, expected| {
    if repo_away.is_some() {
      return;
    }
    match judge_edge(
      target,
      expected,
      shallow_commit,
      pushed,
      repository,
      referenced,
    ) {
      Ok(edge_state) => state = state.max(edge_state),
      Err(away) => repo_away = Some(away),
    }
  })?;
  if let Some(away) = repo_away {
    return Ok((Judge::Away(away), used_meta));
  }
  if !read {
    return Ok((pushed.away().map_or(Judge::Missing, Judge::Away), used_meta));
  }
  Ok((Judge::State(state), used_meta))
}

/// Checks one outgoing edge `(target, expected)` against `pushed` then `repository`, marking
/// `referenced` when `target` is in `pushed` with matching `expected` kind.
/// Returns `Err(away)` when the lookup met a let-go pack window in `repository`.
fn judge_edge<R: Repository + ?Sized>(
  target: ObjectId,
  expected: Kind,
  shallow_commit: bool,
  pushed: &Pushed<'_>,
  repository: &R,
  referenced: &mut [u64],
) -> Result<Connected, u64> {
  if let Some(pos) = pushed.position(&target) {
    return Ok(if pushed.kind_at(pos) == Some(expected) {
      mark_referenced(referenced, pos);
      Connected::Complete
    } else {
      Connected::Missing
    });
  }
  match repository.kind(&target) {
    Some(actual) if actual == expected => Ok(Connected::Complete),
    Some(_) => Ok(Connected::Missing),
    None => match repository.away() {
      Some(away) => Err(away),
      None if expected == Kind::Commit && shallow_commit => Ok(Connected::Shallow),
      None => Ok(Connected::Missing),
    },
  }
}

/// Judges one pushed tree at `at` directly from raw entry digests against `pushed` before
/// constructing an [`ObjectId`] or probing `repository`, avoiding 40M enum copies on large pushes
/// while enforcing exact entry-kind, malformed-tree, and gitlink handling and marking `referenced`.
fn judge_tree<R: Repository + ?Sized>(
  at: usize,
  (format, pushed, repository): (ObjectFormat, &Pushed<'_>, &R),
  referenced: &mut [u64],
) -> Judge {
  let Some(content) = pushed.content(at) else {
    return pushed.away().map_or(Judge::Missing, Judge::Away);
  };
  let mut state = Connected::Complete;
  for entry in crate::objects::tree::entries(&content, format) {
    let Ok(entry) = entry else {
      return Judge::Missing;
    };
    match judge_tree_entry(entry, format, pushed, repository, referenced) {
      Ok(entry_state) => state = state.max(entry_state),
      Err(away) => return away.map_or(Judge::Missing, Judge::Away),
    }
  }
  Judge::State(state)
}

/// Checks one raw tree entry against `pushed` then `repository`, skipping gitlinks
/// (`Kind::Commit`) and marking `referenced` when the target is in `pushed` with matching kind.
/// Returns `Err(None)` on a malformed digest or `Err(Some(away))` on a let-go window in
/// `repository`.
fn judge_tree_entry<R: Repository + ?Sized>(
  entry: crate::objects::tree::Entry<'_>,
  format: ObjectFormat,
  pushed: &Pushed<'_>,
  repository: &R,
  referenced: &mut [u64],
) -> Result<Connected, Option<u64>> {
  let expected = entry.kind();
  if expected == Kind::Commit {
    return Ok(Connected::Complete);
  }
  if let Some(pos) = pushed.position_raw(entry.id) {
    return Ok(if pushed.kind_at(pos) == Some(expected) {
      mark_referenced(referenced, pos);
      Connected::Complete
    } else {
      Connected::Missing
    });
  }
  let id = entry.object_id(format).ok_or(None)?;
  match repository.kind(&id) {
    Some(actual) if actual == expected => Ok(Connected::Complete),
    Some(_) => Ok(Connected::Missing),
    None => match repository.away() {
      Some(away) => Err(Some(away)),
      None => Ok(Connected::Missing),
    },
  }
}

/// The edges of the object at position `at`, served from pre-parsed [`PushedMeta`] for commits and
/// annotated tags when available, else from `pushed.content(at)`: returns `(read, used_meta)`.
fn edges_of(
  (at, placed): (usize, &Placed),
  (format, pushed): (ObjectFormat, &Pushed<'_>),
  each: &mut impl FnMut(ObjectId, Kind),
) -> Result<(bool, bool), Refusal> {
  if placed.kind == Kind::Blob {
    return Ok((true, false));
  }
  match (placed.kind, pushed.meta(at)) {
    (Kind::Commit, Some(PushedMeta::Commit { tree, parents })) => {
      each(tree, Kind::Tree);
      for parent in parents {
        each(*parent, Kind::Commit);
      }
      return Ok((true, true));
    }
    (Kind::Tag, Some(PushedMeta::Tag { target, kind })) => {
      each(target, kind);
      return Ok((true, true));
    }
    _ => {}
  }
  match pushed.content(at) {
    Some(content) => Ok((for_each_edge((placed.kind, &content), format, each)?, false)),
    None => Ok((false, false)),
  }
}

/// A sorted copy of `ids`, charged first.
fn sorted(ids: &[ObjectId], admission: &mut Admission) -> Result<Vec<ObjectId>, Refusal> {
  admission
    .charge_items::<ObjectId>(ids.len())
    .map_err(Refusal::PastAdmission)?;
  let mut sorted = Vec::new();
  reserve(&mut sorted, ids.len())?;
  sorted.extend_from_slice(ids);
  sorted.sort_unstable();
  Ok(sorted)
}

/// Hands each object an object of `kind` holding `content` names to `each`, paired with the
/// expected [`Kind`] git requires at that edge: whether the object could be read. The read's
/// transient structures, bounded by the object's own bytes, take a scratch admission of their own
/// (this module's **Bounds**).
fn for_each_edge(
  (kind, content): (Kind, &[u8]),
  format: ObjectFormat,
  each: &mut impl FnMut(ObjectId, Kind),
) -> Result<bool, Refusal> {
  let mut scratch = Admission::new(u64::MAX);
  let read = match kind {
    Kind::Commit => Commit::parse(content, &mut scratch).map(|commit| {
      let tree = commit.tree(format);
      if let Some(tree) = tree {
        each(tree, Kind::Tree);
      }
      commit
        .parents(format)
        .for_each(|parent| each(parent, Kind::Commit));
      tree.is_some()
    }),
    Kind::Tree => tree_edges_raw(content, format, each),
    Kind::Tag => Tag::parse(content, &mut scratch).map(|tag| {
      if let (Some(target), Some(expected)) = (tag.object(format), tag.kind()) {
        each(target, expected);
        true
      } else {
        false
      }
    }),
    Kind::Blob => Ok(true),
  };
  match read {
    Ok(read) => Ok(read),
    Err(ObjectRefused {
      refusal: objects::Refusal::PastAdmission(past),
      ..
    }) => Err(Refusal::PastAdmission(past)),
    Err(_) => Ok(false),
  }
}

/// Hands each object raw tree bytes `content` name to `each` with its mode-implied [`Kind`],
/// skipping submodule commits (`Kind::Commit`), in a single zero-allocation streaming pass
/// matching [`objects::tree::Tree::parse`]: returns whether every non-submodule entry's id
/// decoded cleanly, or `Err` on a malformed entry.
fn tree_edges_raw(
  content: &[u8],
  format: ObjectFormat,
  each: &mut impl FnMut(ObjectId, Kind),
) -> Result<bool, ObjectRefused> {
  let mut whole = true;
  for entry in crate::objects::tree::entries(content, format) {
    let entry = entry?;
    let expected = entry.kind();
    if expected == Kind::Commit {
      continue;
    }
    match entry.object_id(format) {
      Some(id) => each(id, expected),
      None => whole = false,
    }
  }
  Ok(whole)
}

#[cfg(test)]
mod hash_slot_tests {
  use std::collections::BTreeSet;

  use super::{
    Sha1Target, Sha256Target, TargetStore, TreeTarget, hash_slot, hash_slot_as, hash_target_bytes,
    probe_raw_sha1, probe_raw_sha256, probe_slot, rehash_table,
  };
  use crate::object_name::{Kind, MAX_RAW_LEN, ObjectFormat, ObjectId, SHA1_RAW_LEN};

  /// W9 P3 regression: verifies 64-bit-to-masked-slot narrowing masks BEFORE `TryFrom<u64>` so
  /// 32-bit (`i686`, modeled via `W = u32`) builds spread hashes with non-zero upper 32 bits
  /// across table slots rather than collapsing them onto slot `0`.
  #[test]
  fn hash_slot_preserves_masked_low_bits_for_high_64bit_hashes_and_32bit_targets() {
    let cases = [
      (0xdead_beef_0000_002a_u64, 63_u64, 0x2a_u32),
      (u64::MAX, 63, 63),
      ((1_u64 << 63) | 0x15, 127, 0x15),
      ((1_u64 << 32) | 0x07, 4095, 0x07),
      (0xffff_ffff_8000_0001_u64, u64::from(u32::MAX), 0x8000_0001),
      (0x1234_5678_9abc_def0_u64, 0, 0),
    ];
    for (hash, mask, expected) in cases {
      assert_eq!(hash_slot_as::<u32>(hash, mask), expected);
      assert_eq!(
        hash_slot(hash, usize::try_from(mask).unwrap()),
        usize::try_from(expected).unwrap()
      );
    }

    let mut high_bit_count = 0_usize;
    let mut slots_32 = BTreeSet::new();
    for seed in 1_u8..=64 {
      let mut raw = [seed; SHA1_RAW_LEN];
      raw[0] = seed.wrapping_mul(37);
      let hash = hash_target_bytes(Kind::Blob, &raw);
      if hash > u64::from(u32::MAX) {
        high_bit_count += 1;
      }
      let slot_32 = hash_slot_as::<u32>(hash, 63);
      let slot_host = hash_slot(hash, 63);
      assert_eq!(usize::try_from(slot_32).unwrap(), slot_host);
      slots_32.insert(slot_32);
    }
    // Non-vacuity: nearly all 64-bit mixed hashes exceed u32::MAX and still spread across slots.
    assert!(high_bit_count >= 50);
    assert!(slots_32.len() >= 24);
  }

  /// W9 P3 regression: verifies `rehash_table`, `probe_raw_sha1`, `probe_raw_sha256`, and
  /// `probe_slot` agree on exact `hash_slot` placement for both SHA-1 and SHA-256 targets.
  #[test]
  fn table_probe_and_rehash_sites_agree_on_masked_slot_placement() {
    let raw1 = [0x5a_u8; SHA1_RAW_LEN];
    let hash1 = hash_target_bytes(Kind::Blob, &raw1);
    let expected_slot1 = hash_slot(hash1, 63);
    let target1 = TreeTarget {
      kind: Kind::Blob,
      id: ObjectId::from_bytes(ObjectFormat::Sha1, &raw1).unwrap(),
    };
    let store1 = TargetStore::Sha1(vec![Sha1Target {
      kind: Kind::Blob,
      bytes: raw1,
    }]);
    let table1 = rehash_table(&store1, 64).unwrap();
    assert_eq!(table1[expected_slot1], 1);
    assert_eq!(
      probe_slot(&table1, &store1, target1),
      Some((expected_slot1, true))
    );
    let TargetStore::Sha1(ref items1) = store1 else {
      panic!("expected Sha1 store");
    };
    assert_eq!(
      probe_raw_sha1(&table1, items1, Kind::Blob, &raw1, hash1),
      Some((expected_slot1, true))
    );

    let raw256 = [0xa5_u8; MAX_RAW_LEN];
    let hash256 = hash_target_bytes(Kind::Tree, &raw256);
    let expected_slot256 = hash_slot(hash256, 63);
    let target256 = TreeTarget {
      kind: Kind::Tree,
      id: ObjectId::from_bytes(ObjectFormat::Sha256, &raw256).unwrap(),
    };
    let store256 = TargetStore::Sha256(vec![Sha256Target {
      kind: Kind::Tree,
      bytes: raw256,
    }]);
    let table256 = rehash_table(&store256, 64).unwrap();
    assert_eq!(table256[expected_slot256], 1);
    assert_eq!(
      probe_slot(&table256, &store256, target256),
      Some((expected_slot256, true))
    );
    let TargetStore::Sha256(ref items256) = store256 else {
      panic!("expected Sha256 store");
    };
    assert_eq!(
      probe_raw_sha256(&table256, items256, Kind::Tree, &raw256, hash256),
      Some((expected_slot256, true))
    );
  }
}
