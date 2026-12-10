//! Server-side `ShardBudget`-charged `PackOrderTable` cache for parallel partial-clone assembly
//! (§4.17.2, Wave 13.2B `W13.2-A2`).
//!
//! **Why this exists.** A cold `git clone --filter=blob:none` or `--filter=blob:limit=<N>` over a
//! clean single-pack repository previously ran `OrderScan` + serial `StoreOwner` `loose()` across
//! every wanted object (`196.4 ms` on `git/git`). Scanning `Repository::index()` once per pack
//! into a compact offset-sorted table of [`PackEntryMeta`] lets every filtered clone filter by
//! `wanted` bitset in `< 1 ms`, verify closed `OFS_DELTA` chains and run the monotone output-offset
//! fixpoint in RAM, and fan out verified extent reads and `OFS_DELTA` rewrites across all parked
//! `BulkPool` helpers.
//!
//! **Invariants.**
//! - **R2 (no `Arc`, no locks, zero `unsafe`):** Cache lives in shard-thread-local `RefCell`
//!   storage keyed by `(owner_shard, owner_generation, repository, pack, pack_len, entry_count)`.
//!   Borrowers never clone the entry table: lookups run a closure against `&PackOrderTable` and
//!   return only the filtered slice plan.
//! - **R3 (derived bounds):** Cache ceiling derives from live shard headroom divided by
//!   `bulk_pool::INBOX_SLOTS^2` (`25%` of available shard budget when `INBOX_SLOTS == 2`), never a
//!   hardcoded byte limit. Every cached table is pre-charged to `ShardBudget` via
//!   [`crate::vcs_store::parallel_read::ShardBudgetGuard`] before allocating its `Vec` and evicted
//!   LRU when the cap or live shard pressure tightens.

use core::cell::RefCell;
use core::mem::size_of;
use std::collections::VecDeque;

use slates_db::catalog::RepositoryId;
use slates_git::entry::PACK_HEADER_LEN;
use slates_git::object_name::ObjectFormat;
use slates_git::store::{PackRowMeta, Repository, scan_single_pack_rows};
use slates_machine::{Derived, derived};
use slates_vcs::{ContentId, ContentStore};

use crate::vcs_store::parallel_read::{ParallelReadBudget, ShardBudgetGuard};

/// Counter: filtered partial-clone requests that hit a resident `ShardBudget`-charged
/// [`PackOrderTable`] without rescanning `Repository::index()` (W13.2-A2 non-vacuity).
/// Format: a counter name.
pub(crate) const PACK_ORDER_TABLE_HITS: &str = "vcs.git.upload.pack_order_table_hits";

/// Sentinel stored in [`PackEntryMeta::base_position`] for whole (non-delta) pack entries.
/// Format: reserved maximum `u32` position sentinel (`u32::MAX`), never assigned to a valid entry.
pub(crate) const NO_BASE_POSITION: u32 = u32::MAX;

/// Compact offset-sorted pack entry metadata kept in [`PackOrderTable`] (40 bytes per entry).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PackEntryMeta {
  /// Byte offset of the entry inside the single packfile (`>= PACK_HEADER_LEN`).
  pub(crate) offset: u64,
  /// Raw byte length of the entry in the source packfile (header + compressed payload).
  pub(crate) raw_len: u32,
  /// Uncompressed object length in bytes.
  pub(crate) obj_len: u64,
  /// Repository object position (`< NO_BASE_POSITION`).
  pub(crate) position: u32,
  /// Base object position for delta entries, or [`NO_BASE_POSITION`] for whole entries.
  pub(crate) base_position: u32,
  /// Git pack object kind number (`Kind::pack_number()`).
  pub(crate) kind: u8,
  /// Stored CRC32 over the raw entry bytes in the source packfile.
  pub(crate) crc32: u32,
}

impl PackEntryMeta {
  /// Whether this entry is stored as a delta against another entry in the same packfile.
  #[inline]
  pub(crate) const fn is_delta(self) -> bool {
    self.base_position != NO_BASE_POSITION
  }
}

/// Unique generation-scoped cache key for one repository's single packfile on one shard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PackTableKey {
  /// Owning `(shard_id, state_generation)` binding the cached `ShardBudgetGuard` to its live shard.
  pub(crate) owner: (u16, u64),
  /// Repository whose position numbering `entries` carries.
  pub(crate) repository: RepositoryId,
  /// Content id of the single packfile.
  pub(crate) pack: ContentId,
  /// Total byte length of the packfile.
  pub(crate) pack_len: u64,
  /// Declared entry count of the packfile.
  pub(crate) entry_count: u64,
}

/// Offset-sorted entry index for one clean single-pack repository, charged to `ShardBudget`.
///
/// Field drop order is load-bearing: `entries` frees its heap allocation strictly before `budget`
/// returns its `ShardBudget` reservation.
pub(crate) struct PackOrderTable {
  key: PackTableKey,
  entries: Vec<PackEntryMeta>,
  max_position: u32,
  has_ref_delta: bool,
  charged_bytes: u64,
  budget: ShardBudgetGuard,
}

impl PackOrderTable {
  /// Offset-sorted pack entries covering the entire packfile without overlaps.
  #[inline]
  pub(crate) fn entries(&self) -> &[PackEntryMeta] {
    &self.entries
  }

  /// Highest repository object position present in [`Self::entries`].
  #[inline]
  pub(crate) const fn max_position(&self) -> u32 {
    self.max_position
  }

  /// Whether a prior verified pass detected an internal `REF_DELTA` or non-canonical header length
  /// in this pack, instructing future filtered clones to skip straight to `loose()` pre-fixpoint.
  #[inline]
  pub(crate) const fn has_ref_delta(&self) -> bool {
    self.has_ref_delta
  }
}

/// Derived byte ceiling for the shard-local [`PackOrderCache`]: one quarter of live shard headroom
/// (`available / bulk_pool::INBOX_SLOTS^2`), keeping `>= 75%` headroom for active parallel waves
/// and sibling shard work (R3).
pub(crate) fn derived_pack_table_cache_cap(total_available: u64) -> Derived<u64> {
  let slots = u64::try_from(crate::bulk_pool::INBOX_SLOTS)
    .unwrap_or(1)
    .max(1);
  let divisor = slots.saturating_mul(slots).max(1);
  derived!(
    total_available.checked_div(divisor).unwrap_or(0),
    "total_available / bulk_pool::INBOX_SLOTS^2 (bounded PackOrderTable cache ceiling)",
    ["ShardBudget::admittable", "bulk_pool::INBOX_SLOTS"]
  )
}

/// Bounded LRU cache of `ShardBudget`-charged [`PackOrderTable`] entries on one shard thread.
#[derive(Default)]
struct PackOrderCache {
  /// Entries ordered least-recently-used at the front, most-recently-used at the back.
  tables: VecDeque<PackOrderTable>,
  /// Sum of `table.charged_bytes` currently retained for the active `(shard, generation)`.
  total_bytes: u64,
}

impl PackOrderCache {
  /// Purges any cached tables belonging to a dead `(shard, generation)` so stale guards discard
  /// safely on teardown and never poison live `total_bytes` accounting.
  fn purge_stale_owners(&mut self, live_owner: Option<(u16, u64)>) {
    let mut kept = VecDeque::with_capacity(self.tables.len());
    let mut sum = 0_u64;
    while let Some(mut table) = self.tables.pop_front() {
      if Some(table.key.owner) == live_owner {
        sum = sum.saturating_add(table.charged_bytes);
        kept.push_back(table);
      } else {
        table.entries.clear();
        table.budget.discard_on_teardown();
      }
    }
    self.tables = kept;
    self.total_bytes = sum;
  }

  /// Evicts least-recently-used tables until `total_bytes <= target_max`, returning freed bytes.
  fn evict_down_to(&mut self, target_max: u64) -> u64 {
    let mut freed = 0_u64;
    while self.total_bytes > target_max {
      let Some(table) = self.tables.pop_front() else {
        self.total_bytes = 0;
        break;
      };
      let bytes = table.charged_bytes;
      self.total_bytes = self.total_bytes.saturating_sub(bytes);
      freed = freed.saturating_add(bytes);
      drop(table);
    }
    freed
  }

  /// Evicts least-recently-used tables until at least `needed` bytes have been freed (or empty).
  fn evict_at_least(&mut self, needed: u64) -> u64 {
    if needed == 0 {
      return 0;
    }
    let mut freed = 0_u64;
    while freed < needed {
      let Some(table) = self.tables.pop_front() else {
        self.total_bytes = 0;
        break;
      };
      let bytes = table.charged_bytes;
      self.total_bytes = self.total_bytes.saturating_sub(bytes);
      freed = freed.saturating_add(bytes);
      drop(table);
    }
    freed
  }

  /// Evicts every cached table immediately, returning total bytes released.
  fn evict_all(&mut self) -> u64 {
    let freed = self.total_bytes;
    self.tables.clear();
    self.total_bytes = 0;
    freed
  }

  /// Moves matching `key` to the MRU tail and returns a reference to it if present.
  fn touch(&mut self, key: PackTableKey) -> Option<&PackOrderTable> {
    let idx = self.tables.iter().position(|table| table.key == key)?;
    let last = self.tables.len().saturating_sub(1);
    if idx < last
      && let Some(table) = self.tables.remove(idx)
    {
      self.tables.push_back(table);
    }
    self.tables.back()
  }

  /// Removes any prior entry for `key` before inserting a fresh table.
  fn remove_key(&mut self, key: PackTableKey) {
    if let Some(idx) = self.tables.iter().position(|table| table.key == key)
      && let Some(removed) = self.tables.remove(idx)
    {
      self.total_bytes = self.total_bytes.saturating_sub(removed.charged_bytes);
      drop(removed);
    }
  }
}

std::thread_local! {
  /// Shard-local LRU cache of `ShardBudget`-charged [`PackOrderTable`] instances (R2, zero locks).
  static PACK_ORDER_CACHE: RefCell<PackOrderCache> = RefCell::new(PackOrderCache::default());
}

/// Pre-charged empty buffer ready to receive scanned [`PackEntryMeta`] rows without calling
/// `ShardBudgetGuard::acquire` inside a `ShardState` borrow.
pub(crate) struct ReservedPackTable {
  key: PackTableKey,
  entries: Vec<PackEntryMeta>,
  charged_bytes: u64,
  budget: ShardBudgetGuard,
}

impl ReservedPackTable {
  /// Scans `repository` inside an active `lend_held_objects` closure and converts this reservation
  /// into an offset-sorted, structurally validated [`PackOrderTable`].
  pub(crate) fn populate(
    mut self,
    repository: &Repository,
    store: &ContentStore,
    format: ObjectFormat,
  ) -> Option<PackOrderTable> {
    let expected = usize::try_from(self.key.entry_count).ok()?;
    let ok = scan_single_pack_rows(repository, store, self.key.pack, |row| {
      if self.entries.len() >= expected {
        return false;
      }
      let Some(meta) = convert_pack_row(row) else {
        return false;
      };
      self.entries.push(meta);
      true
    });
    if !ok || self.entries.len() != expected {
      return None;
    }
    self.entries.sort_unstable_by_key(|entry| entry.offset);
    let max_position = validate_sorted_entries(&self.entries, self.key.pack_len, format)?;
    Some(PackOrderTable {
      key: self.key,
      entries: self.entries,
      max_position,
      has_ref_delta: false,
      charged_bytes: self.charged_bytes,
      budget: self.budget,
    })
  }
}

/// Converts a scanned [`PackRowMeta`] into compact [`PackEntryMeta`], refusing sentinel-colliding
/// or `> u32::MAX` lengths without truncation.
fn convert_pack_row(row: PackRowMeta) -> Option<PackEntryMeta> {
  let raw_len = u32::try_from(row.raw_len).ok()?;
  if raw_len == 0 {
    return None;
  }
  let position = u32::try_from(row.position).ok()?;
  if position == NO_BASE_POSITION {
    return None;
  }
  let base_position = match row.base_position {
    None => NO_BASE_POSITION,
    Some(base) => {
      let narrow = u32::try_from(base).ok()?;
      if narrow == NO_BASE_POSITION {
        return None;
      }
      narrow
    }
  };
  Some(PackEntryMeta {
    offset: row.offset,
    raw_len,
    obj_len: row.obj_len,
    position,
    base_position,
    kind: row.kind,
    crc32: row.crc32,
  })
}

/// Verifies strictly ascending non-overlapping entry offsets inside
/// `[PACK_HEADER_LEN, pack_len - format.raw_len()]` and returns the maximum object position.
fn validate_sorted_entries(
  entries: &[PackEntryMeta],
  pack_len: u64,
  format: ObjectFormat,
) -> Option<u32> {
  let trailer_len = u64::try_from(format.raw_len()).ok()?;
  let payload_end = pack_len.checked_sub(trailer_len)?;
  if payload_end < PACK_HEADER_LEN {
    return None;
  }
  let mut cursor = PACK_HEADER_LEN;
  let mut max_position = 0_u32;
  for entry in entries {
    if entry.offset < cursor {
      return None;
    }
    let entry_end = entry.offset.checked_add(u64::from(entry.raw_len))?;
    if entry_end > payload_end {
      return None;
    }
    cursor = entry_end;
    max_position = max_position.max(entry.position);
  }
  Some(max_position)
}

/// Queries `PACK_ORDER_CACHE` for `key`, running `visit` on a cache hit without cloning the table
/// and recording [`PACK_ORDER_TABLE_HITS`].
pub(crate) fn with_cached_table<R>(
  key: PackTableKey,
  visit: impl FnOnce(&PackOrderTable) -> R,
) -> Option<R> {
  let live_owner = crate::state::current_owner();
  let result = PACK_ORDER_CACHE
    .try_with(|cell| {
      let mut cache = cell.try_borrow_mut().ok()?;
      cache.purge_stale_owners(live_owner);
      let table = cache.touch(key)?;
      Some(visit(table))
    })
    .ok()
    .flatten()?;
  let _ = crate::state::with_state_counted(|state| state.count(PACK_ORDER_TABLE_HITS, 1));
  Some(result)
}

/// Evicts stale owners and computes `(live_admittable, cached_bytes)` on the active shard.
fn current_cache_headroom() -> Option<(u64, u64)> {
  let live_owner = crate::state::current_owner()?;
  let cached_bytes = PACK_ORDER_CACHE
    .try_with(|cell| {
      let mut cache = cell.try_borrow_mut().ok()?;
      cache.purge_stale_owners(Some(live_owner));
      Some(cache.total_bytes)
    })
    .ok()
    .flatten()?;
  let admittable = crate::state::with_state(|state| state.store.budget.admittable())?;
  Some((admittable, cached_bytes))
}

/// Reserves `ShardBudget` and pre-allocates `Vec<PackEntryMeta>` for `key` OUTSIDE any
/// `ShardState` borrow, evicting LRU cached tables as needed to stay within
/// [`derived_pack_table_cache_cap`].
pub(crate) fn try_reserve_for_build(key: PackTableKey) -> Option<ReservedPackTable> {
  let count = usize::try_from(key.entry_count).ok()?;
  if count == 0 {
    return None;
  }
  let bytes_usize = count.checked_mul(size_of::<PackEntryMeta>())?;
  let estimated = u64::try_from(bytes_usize).ok()?;
  let (admittable, cached_bytes) = current_cache_headroom()?;
  let total_avail = admittable.saturating_add(cached_bytes);
  let cap = derived_pack_table_cache_cap(total_avail).get();
  if estimated > cap {
    return None;
  }
  let target_after_evict = cap.saturating_sub(estimated);
  let _ = PACK_ORDER_CACHE.try_with(|cell| {
    if let Ok(mut cache) = cell.try_borrow_mut() {
      let _ = cache.evict_down_to(target_after_evict);
    }
  });
  let budget = ShardBudgetGuard::acquire(ParallelReadBudget::Shard, estimated).ok()?;
  let mut entries = Vec::new();
  if entries.try_reserve_exact(count).is_err() {
    drop(budget);
    return None;
  }
  Some(ReservedPackTable {
    key,
    entries,
    charged_bytes: estimated,
    budget,
  })
}

/// Reconciles `table`'s `ShardBudgetGuard` if `entries.capacity()` differs from `charged_bytes`,
/// inserts it at the MRU tail of `PACK_ORDER_CACHE`, and invokes `visit(&table)` without cloning.
pub(crate) fn insert_and_visit<R>(
  mut table: PackOrderTable,
  visit: impl FnOnce(&PackOrderTable) -> R,
) -> Option<R> {
  table.entries.shrink_to_fit();
  let actual_usize = table
    .entries
    .capacity()
    .checked_mul(size_of::<PackEntryMeta>())?;
  let actual_bytes = u64::try_from(actual_usize).ok()?;
  if actual_bytes < table.charged_bytes {
    let excess = table.charged_bytes.saturating_sub(actual_bytes);
    table.budget.release_part(excess);
    table.charged_bytes = actual_bytes;
  } else if actual_bytes > table.charged_bytes {
    let delta = actual_bytes.saturating_sub(table.charged_bytes);
    let extra = ShardBudgetGuard::acquire(ParallelReadBudget::Shard, delta).ok()?;
    let merged = actual_bytes;
    drop(extra);
    // Re-acquire combined single guard cleanly so one `ShardBudgetGuard` owns the exact capacity.
    drop(core::mem::replace(
      &mut table.budget,
      ShardBudgetGuard::empty(),
    ));
    table.budget = ShardBudgetGuard::acquire(ParallelReadBudget::Shard, merged).ok()?;
    table.charged_bytes = merged;
  }
  let key = table.key;
  let live_owner = crate::state::current_owner();
  let result = PACK_ORDER_CACHE
    .try_with(|cell| {
      let mut cache = cell.try_borrow_mut().ok()?;
      cache.purge_stale_owners(live_owner);
      cache.remove_key(key);
      cache.total_bytes = cache.total_bytes.saturating_add(table.charged_bytes);
      cache.tables.push_back(table);
      let inserted = cache.tables.back()?;
      Some(visit(inserted))
    })
    .ok()
    .flatten()?;
  Some(result)
}

/// Marks `key`'s cached [`PackOrderTable`] as containing an internal `REF_DELTA` or non-canonical
/// varint length so subsequent filtered clones skip directly to `loose()` before fixpoint.
pub(crate) fn mark_has_ref_delta(key: PackTableKey) {
  let _ = PACK_ORDER_CACHE.try_with(|cell| {
    if let Ok(mut cache) = cell.try_borrow_mut()
      && let Some(table) = cache.tables.iter_mut().find(|t| t.key == key)
    {
      table.has_ref_delta = true;
    }
  });
}

/// Evicts least-recently-used cached [`PackOrderTable`] entries to reclaim at least `needed_bytes`
/// back to `ShardBudget` under live memory pressure, returning the total bytes freed.
pub(crate) fn evict_for_pressure(needed_bytes: u64) -> u64 {
  let live_owner = crate::state::current_owner();
  PACK_ORDER_CACHE
    .try_with(|cell| {
      let Ok(mut cache) = cell.try_borrow_mut() else {
        return 0;
      };
      cache.purge_stale_owners(live_owner);
      cache.evict_at_least(needed_bytes)
    })
    .unwrap_or(0)
}

/// Evicts every cached [`PackOrderTable`] entry on the current shard thread and returns total
/// released bytes.
#[cfg(test)]
pub(crate) fn evict_all() -> u64 {
  let live_owner = crate::state::current_owner();
  PACK_ORDER_CACHE
    .try_with(|cell| {
      let Ok(mut cache) = cell.try_borrow_mut() else {
        return 0;
      };
      cache.purge_stale_owners(live_owner);
      cache.evict_all()
    })
    .unwrap_or(0)
}

/// Current live `ShardBudget` bytes held by `PACK_ORDER_CACHE` on this shard thread.
#[cfg(test)]
pub(crate) fn cached_bytes() -> u64 {
  let live_owner = crate::state::current_owner();
  PACK_ORDER_CACHE
    .try_with(|cell| {
      let Ok(mut cache) = cell.try_borrow_mut() else {
        return 0;
      };
      cache.purge_stale_owners(live_owner);
      cache.total_bytes
    })
    .unwrap_or(0)
}
