//! Server-side `ShardBudget`-charged `PackOrderTable` cache for parallel partial-clone assembly
//! (§4.17.2, Wave 13.2B `W13.2-A2`).
//!
//! **Why this exists.** A cold `git clone --filter=blob:none` previously ran `OrderScan` + serial
//! `StoreOwner` `loose()` across every wanted object (`196.4 ms` on `git/git`). Reading the pack
//! rows of `Repository::index()` once into a compact table of [`PackEntryMeta`] lets every such
//! clone pick its entries by `wanted` in memory, verify closed delta chains, run the monotone
//! output-offset fixpoint, and fan out verified extent reads and delta rewrites across all parked
//! `BulkPool` helpers.
//!
//! **One table a repository, one segment a landed pack.** A landing gives its new objects the next
//! positions and its pack is never dropped, so a table that holds positions `0..objects` is grown
//! by a push, never rebuilt: only the rows past `objects` are read and their packs' segments put
//! after the others. Segments stand in landing order, so a delta's base, in its own pack or (a thin
//! pack's) in one landed before, always stands before it.
//!
//! **One source space.** An entry's offset counts from the first pack's first byte, each pack laid
//! at a base of its own more than a piece past the one before ([`SourcePack`]). Offsets then ascend
//! through the whole table, two entries of one pack stand exactly as far apart as in it, and no
//! read that bridges a gap of a piece joins two packs.
//!
//! **Invariants.**
//! - **R2 (no `Arc`, no locks, zero `unsafe`):** Cache lives in shard-thread-local `RefCell`
//!   storage keyed by `(owner_shard, owner_generation, repository)`. Borrowers never clone a
//!   segment: lookups run a closure against `&PackOrderTable` and return only the filtered plan.
//! - **R3 (derived bounds):** the cache may hold `1 / bulk_pool::INBOX_SLOTS^2` (`25%`) of what the
//!   shard could still admit, the pool's unclaimed extents included (`Store::admittable`, A-98).
//!   The shard's own ledger alone is no measure of room: it holds only extents already claimed, so
//!   on a daemon that had just taken a push it read 36 MB free, then 77 KB, and the 17.0 MB table of
//!   `git/git` was refused on every clone (measured 2026-12-10). Every segment is charged to
//!   `ShardBudget` through [`crate::vcs_store::parallel_read::ShardBudgetGuard`] before its `Vec`
//!   is allocated, and tables are evicted least recently used when the cap or live pressure
//!   tightens.

use core::cell::RefCell;
use core::mem::size_of;
use core::ops::Range;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use slates_db::catalog::RepositoryId;
use slates_git::entry::PACK_HEADER_LEN;
use slates_git::object_name::{ObjectFormat, ObjectId};
use slates_git::store::{
  PackInfo, PackRowCursor, PackRowMeta, PackRowScanStep, PackedRepository, Repository,
  scan_pack_rows_step,
};
use slates_machine::{Derived, derived};
use slates_store::store::PIECE_BYTES;
use slates_vcs::{ContentId, ContentStore};

use crate::vcs_store::parallel_read::{ParallelReadBudget, ParallelReadError, ShardBudgetGuard};

/// Counter: partial clones that found their repository's [`PackOrderTable`] resident, so no row it
/// holds was read again (W13.2-A2 non-vacuity). Format: a counter name.
pub(crate) const PACK_ORDER_TABLE_HITS: &str = "vcs.git.upload.pack_order_table_hits";

/// Sentinel stored in [`PackEntryMeta::base_position`] for whole (non-delta) pack entries.
/// Format: reserved maximum `u32` position sentinel (`u32::MAX`), never assigned to a valid entry.
pub(crate) const NO_BASE_POSITION: u32 = u32::MAX;

/// Derived: entries processed between A-783 shard clock checks (`32` entries = `1,280` bytes = 10
/// Apple Silicon cache lines of `PackEntryMeta`), bounding clock-read overhead while yielding
/// promptly on each shard step quantum (`~6 us`).
pub(crate) const PACE_CHECK_STRIDE: usize = 32;

/// Derived: entries a sort pass copies between shard clock checks: a stride of strides, since a
/// pass moves an entry in a few nanoseconds and a stride alone would spend the pass on the clock.
const SORT_PACE_STRIDE: usize = PACE_CHECK_STRIDE * PACE_CHECK_STRIDE;

/// Format: the values one byte takes, so the piles one pass of [`sort_by_offset`] deals into.
const BYTE_VALUES: usize = 1 << u8::BITS;

/// Cooperative A-783 turn pacer for Shard-0 `PackOrderTable` build, sort, validation, and
/// planning loops so large packs never hold a shard continuously past its quantum without yielding.
pub(crate) struct ShardTurnPace {
  start_ns: u64,
  quantum_ns: u64,
  ceiling_ns: u64,
}

impl ShardTurnPace {
  /// Starts a fresh cooperative shard turn anchored to `step_budget_ns` / `step_ceiling_ns`.
  pub(crate) fn start() -> Self {
    let quantum_ns = slates_rt::futures::step_budget_ns().unwrap_or(0);
    let ceiling_ns = slates_rt::futures::step_ceiling_ns()
      .unwrap_or(quantum_ns)
      .max(quantum_ns);
    Self {
      start_ns: slates_rt::futures::now_ns(),
      quantum_ns,
      ceiling_ns,
    }
  }

  /// Returns `true` when this turn has spent at least one shard quantum and either another task
  /// waits on this shard (`others_waiting()`) or the lone-turn ceiling has elapsed (A-783).
  #[inline]
  pub(crate) fn should_yield(&self) -> bool {
    if self.quantum_ns == 0 {
      return false;
    }
    let elapsed = slates_rt::futures::now_ns().saturating_sub(self.start_ns);
    elapsed >= self.quantum_ns
      && (slates_rt::futures::others_waiting() || elapsed >= self.ceiling_ns)
  }

  /// Checks [`Self::should_yield`] strictly on [`PACE_CHECK_STRIDE`] boundaries.
  #[inline]
  pub(crate) fn should_yield_at_stride(&self, count: usize) -> bool {
    count > 0 && count.checked_rem(PACE_CHECK_STRIDE) == Some(0) && self.should_yield()
  }

  /// Yields once to the shard executor and resets `start_ns` for the next cooperative slice.
  pub(crate) async fn yield_turn(&mut self) {
    slates_rt::futures::yield_now().await;
    self.start_ns = slates_rt::futures::now_ns();
  }
}

/// Compact pack entry metadata kept in [`PackOrderTable`] (40 bytes per entry).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PackEntryMeta {
  /// Byte offset of the entry in the table's source space (module docs).
  pub(crate) offset: u64,
  /// Raw byte length of the entry in its packfile (header + compressed payload).
  pub(crate) raw_len: u32,
  /// Uncompressed object length in bytes.
  pub(crate) obj_len: u64,
  /// Repository object position (`< NO_BASE_POSITION`).
  pub(crate) position: u32,
  /// Base object position for delta entries, or [`NO_BASE_POSITION`] for whole entries.
  pub(crate) base_position: u32,
  /// Git pack object kind number (`Kind::pack_number()`).
  pub(crate) kind: u8,
  /// Whether this entry's on-disk header has been verified as one the rewrite expects (always
  /// `true` for whole entries; fits inside existing struct padding for zero extra RAM).
  pub(crate) delta_verified: bool,
  /// Whether this delta's base lies in a pack landed before its own, so its header names the base
  /// by object name (a thin pack's `REF_DELTA`).
  pub(crate) thin: bool,
  /// Stored CRC32 over the raw entry bytes in its packfile.
  pub(crate) crc32: u32,
}

impl PackEntryMeta {
  /// Whether this entry is stored as a delta.
  #[inline]
  pub(crate) const fn is_delta(self) -> bool {
    self.base_position != NO_BASE_POSITION
  }
}

/// One landed pack's place in the table's source space (module docs).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SourcePack {
  /// Content id of the packfile.
  pub(crate) pack: ContentId,
  /// Where its first byte lies, a whole number of pieces from the space's start.
  pub(crate) base: u64,
}

/// The name a thin delta's header must give its base: what [`base_name`] keeps of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ThinBase {
  /// The delta's offset in the source space.
  offset: u64,
  /// Its base's name.
  name: u64,
}

/// The leading bytes of `id` as one word: enough to tell that a pack and the index disagree on a
/// thin delta's base, in the eight bytes an in-pack delta keeps its base's offset in.
pub(crate) fn base_name(id: &ObjectId) -> u64 {
  id.as_bytes()
    .first_chunk::<{ size_of::<u64>() }>()
    .map_or(0, |leading| u64::from_be_bytes(*leading))
}

/// Cache key of one repository's table on one shard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PackTableKey {
  /// Owning `(shard_id, state_generation)` binding the cached `ShardBudgetGuard`s to their shard.
  pub(crate) owner: (u16, u64),
  /// Repository whose position numbering the entries carry.
  pub(crate) repository: RepositoryId,
}

/// The objects indexed in one landed pack, by offset, charged to `ShardBudget`.
///
/// Field drop order is load-bearing: `entries` and `thin_bases` free their heap allocations
/// strictly before `budget` returns their `ShardBudget` reservation.
pub(crate) struct PackSegment {
  source: SourcePack,
  pack_len: u64,
  /// Whether a delta in the pack may name a base outside it ([`PackInfo::thin`]).
  thin: bool,
  /// The lowest position it indexes: every one below it landed before.
  first_position: u32,
  entries: Vec<PackEntryMeta>,
  thin_bases: Vec<ThinBase>,
  charged_bytes: u64,
  budget: ShardBudgetGuard,
}

impl PackSegment {
  /// A segment for `pack` with room for `rows` entries, charged before it is allocated.
  fn reserve(key: PackTableKey, pack: &PackInfo, rows: usize) -> Option<PackSegment> {
    let charged_bytes = segment_bytes(rows, if pack.thin { rows } else { 0 })?;
    let budget = acquire_budget_preserving(Some(key), charged_bytes)?;
    let mut entries = Vec::new();
    entries.try_reserve_exact(rows).ok()?;
    Some(PackSegment {
      source: SourcePack {
        pack: pack.pack_id,
        base: 0,
      },
      pack_len: pack.pack_len,
      thin: pack.thin,
      first_position: NO_BASE_POSITION,
      entries,
      thin_bases: Vec::new(),
      charged_bytes,
      budget,
    })
  }

  /// Its place in the source space.
  #[inline]
  pub(crate) const fn source(&self) -> SourcePack {
    self.source
  }

  /// Its entries, in ascending source offsets.
  #[inline]
  pub(crate) fn entries(&self) -> &[PackEntryMeta] {
    &self.entries
  }

  /// The name the thin delta at `offset` must give its base.
  pub(crate) fn thin_base_name(&self, offset: u64) -> Option<u64> {
    let at = self
      .thin_bases
      .binary_search_by_key(&offset, |thin| thin.offset)
      .ok()?;
    self.thin_bases.get(at).map(|thin| thin.name)
  }

  /// Returns what the segment was charged and did not need.
  fn settle_charge(&mut self) -> Option<()> {
    self.entries.shrink_to_fit();
    self.thin_bases.shrink_to_fit();
    let held = segment_bytes(self.entries.capacity(), self.thin_bases.capacity())?;
    let spare = self.charged_bytes.checked_sub(held)?;
    self.budget.release_part(spare);
    self.charged_bytes = held;
    Some(())
  }
}

/// The heap bytes of `entries` entries and `thin_bases` thin bases.
fn segment_bytes(entries: usize, thin_bases: usize) -> Option<u64> {
  let entries = entries.checked_mul(size_of::<PackEntryMeta>())?;
  let thin_bases = thin_bases.checked_mul(size_of::<ThinBase>())?;
  u64::try_from(entries.checked_add(thin_bases)?).ok()
}

/// Every object at positions `0..objects` of one repository, a segment a pack in landing order
/// (module docs).
pub(crate) struct PackOrderTable {
  key: PackTableKey,
  segments: Vec<PackSegment>,
  objects: u64,
  source_end: u64,
  entry_count: usize,
  has_ref_delta: bool,
  unverified_delta_count: usize,
}

impl PackOrderTable {
  /// A table holding nothing yet.
  const fn empty(key: PackTableKey) -> Self {
    Self {
      key,
      segments: Vec::new(),
      objects: 0,
      source_end: 0,
      entry_count: 0,
      has_ref_delta: false,
      unverified_delta_count: 0,
    }
  }

  /// Its packs' entries, in landing order.
  #[inline]
  pub(crate) fn segments(&self) -> &[PackSegment] {
    &self.segments
  }

  /// How many of the repository's positions it holds, from the first.
  #[inline]
  pub(crate) const fn objects(&self) -> u64 {
    self.objects
  }

  /// Its entries in all.
  #[inline]
  pub(crate) const fn entry_count(&self) -> usize {
    self.entry_count
  }

  /// Total thin-delta entries across all segments.
  #[inline]
  pub(crate) fn thin_count(&self) -> usize {
    self.segments.iter().fold(0_usize, |sum, segment| {
      sum.saturating_add(segment.thin_bases.len())
    })
  }

  /// Whether a pack is known to hold a delta the rewrite cannot carry (a `REF_DELTA` to a base in
  /// its own pack, a header longer than git writes, or a base its pack holds a second copy of), so
  /// a clone goes straight to `loose()`.
  #[inline]
  pub(crate) const fn has_ref_delta(&self) -> bool {
    self.has_ref_delta
  }

  /// Whether every delta header has already been verified as one the rewrite expects.
  #[inline]
  pub(crate) const fn all_deltas_verified(&self) -> bool {
    self.unverified_delta_count == 0
  }

  /// Whether its packs are `packed`'s, as far as `packed` goes (a clone may hold an older version of
  /// the repository): only then does a position name the same object in both.
  pub(crate) fn agrees_with(&self, packed: &PackedRepository) -> bool {
    let named: BTreeSet<ContentId> = packed.packs.iter().map(|pack| pack.pack_id).collect();
    self
      .segments
      .iter()
      .filter(|segment| u64::from(segment.first_position) < packed.objects)
      .all(|segment| named.contains(&segment.source.pack))
  }

  /// The bytes its segments are charged.
  fn charged_bytes(&self) -> u64 {
    self.segments.iter().fold(0_u64, |sum, segment| {
      sum.saturating_add(segment.charged_bytes)
    })
  }

  /// Puts `built`'s packs after its own.
  fn append(&mut self, built: BuiltSegments) {
    self.segments.extend(built.segments);
    self.objects = built.positions.end;
    self.source_end = built.source_end;
    self.entry_count = self.entry_count.saturating_add(built.entry_count);
    self.has_ref_delta |= built.has_ref_delta;
    self.unverified_delta_count = self
      .unverified_delta_count
      .saturating_add(built.unverified_delta_count);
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
    ["Store::admittable", "bulk_pool::INBOX_SLOTS"]
  )
}

/// Bounded LRU cache of `ShardBudget`-charged [`PackOrderTable`] entries on one shard thread.
#[derive(Default)]
struct PackOrderCache {
  /// Entries ordered least-recently-used at the front, most-recently-used at the back.
  tables: VecDeque<PackOrderTable>,
}

impl PackOrderCache {
  /// The bytes its tables are charged.
  fn total_bytes(&self) -> u64 {
    self.tables.iter().fold(0_u64, |sum, table| {
      sum.saturating_add(table.charged_bytes())
    })
  }

  /// Total `ShardBudget` bytes held by idle tables eligible for eviction (all tables other than
  /// `keep`).
  fn evictable_bytes(&self, keep: Option<PackTableKey>) -> u64 {
    self
      .tables
      .iter()
      .filter(|table| Some(table.key) != keep)
      .fold(0_u64, |sum, table| {
        sum.saturating_add(table.charged_bytes())
      })
  }

  /// Drops any tables belonging to a dead `(shard, generation)`, whose guards are discarded rather
  /// than credited to the live shard.
  fn purge_stale_owners(&mut self, live_owner: Option<(u16, u64)>) {
    if self
      .tables
      .iter()
      .all(|table| Some(table.key.owner) == live_owner)
    {
      return;
    }
    for mut table in core::mem::take(&mut self.tables) {
      if Some(table.key.owner) == live_owner {
        self.tables.push_back(table);
        continue;
      }
      for segment in &mut table.segments {
        segment.entries = Vec::new();
        segment.thin_bases = Vec::new();
        segment.budget.discard_on_teardown();
      }
    }
  }

  /// Evicts least-recently-used tables but `keep` until at least `needed` bytes are freed (or none
  /// is left), returning the bytes freed.
  fn evict_at_least(&mut self, keep: Option<PackTableKey>, needed: u64) -> u64 {
    let mut freed = 0_u64;
    let mut idx = 0_usize;
    while freed < needed && idx < self.tables.len() {
      if self
        .tables
        .get(idx)
        .is_some_and(|table| Some(table.key) == keep)
      {
        idx = idx.saturating_add(1);
      } else if let Some(table) = self.tables.remove(idx) {
        freed = freed.saturating_add(table.charged_bytes());
      }
    }
    freed
  }

  /// Moves matching `key` to the MRU tail and returns it if present.
  fn touch(&mut self, key: PackTableKey) -> Option<&mut PackOrderTable> {
    let idx = self.tables.iter().position(|table| table.key == key)?;
    let last = self.tables.len().saturating_sub(1);
    if idx < last
      && let Some(table) = self.tables.remove(idx)
    {
      self.tables.push_back(table);
    }
    self.tables.back_mut()
  }
}

std::thread_local! {
  /// Shard-local LRU cache of `ShardBudget`-charged [`PackOrderTable`] instances (R2, zero locks).
  static PACK_ORDER_CACHE: RefCell<PackOrderCache> = RefCell::new(PackOrderCache::default());
}

/// Runs `visit` over the shard's cache, tables of a dead shard dropped first; `None` where the
/// cache is already lent or the thread is ending.
fn with_cache<R>(visit: impl FnOnce(&mut PackOrderCache) -> R) -> Option<R> {
  let live_owner = crate::state::current_owner();
  PACK_ORDER_CACHE
    .try_with(|cell| {
      let mut cache = cell.try_borrow_mut().ok()?;
      cache.purge_stale_owners(live_owner);
      Some(visit(&mut cache))
    })
    .ok()
    .flatten()
}

/// The packs a repository's resident table lacks, each charged and allocated before its rows are
/// read, outside any `ShardState` borrow.
pub(crate) struct TableBuild {
  key: PackTableKey,
  positions: Range<u64>,
  source_end: u64,
  segments: Vec<PackSegment>,
  by_pack: BTreeMap<ContentId, usize>,
  latest: usize,
  read: u64,
}

/// Why [`TableBuild::populate`] failed to build the new segments.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TablePopulateError {
  /// Shard budget or heap allocation refused temporary sort scratch or thin-base buffers.
  Room,
  /// A pack row was missing, malformed, outside its pack bounds, or lacked a thin-delta base id.
  Rows,
}

/// The packs a [`TableBuild`] read, sorted, placed and ready to stand after a table's own.
pub(crate) struct BuiltSegments {
  key: PackTableKey,
  positions: Range<u64>,
  source_end: u64,
  segments: Vec<PackSegment>,
  entry_count: usize,
  has_ref_delta: bool,
  unverified_delta_count: usize,
}

impl TableBuild {
  /// Takes one row into its pack's segment: refused for a pack the build did not reserve, past the
  /// room reserved for it, or past the widths an entry keeps.
  fn take_row(&mut self, row: PackRowMeta) -> bool {
    let is_latest = self
      .segments
      .get(self.latest)
      .is_some_and(|segment| segment.source.pack == row.pack);
    if !is_latest {
      let Some(&at) = self.by_pack.get(&row.pack) else {
        return false;
      };
      self.latest = at;
    }
    let (Some(segment), Some(meta)) = (self.segments.get_mut(self.latest), convert_pack_row(row))
    else {
      return false;
    };
    if segment.entries.len() >= segment.entries.capacity() {
      return false;
    }
    segment.first_position = segment.first_position.min(meta.position);
    segment.entries.push(meta);
    self.read = self.read.saturating_add(1);
    true
  }

  /// Reads every row the build reserved for, in A-783 slices.
  async fn read_rows<F>(&mut self, pace: &mut ShardTurnPace, lend_repo: &mut F) -> Option<()>
  where
    F: FnMut(&mut dyn FnMut(&Repository, &ContentStore)),
  {
    let positions = self.positions.clone();
    let mut cursor: Option<PackRowCursor> = None;
    loop {
      let mut step_out = PackRowScanStep::Failed;
      lend_repo(&mut |repository, store| {
        step_out = scan_pack_rows_step(
          repository,
          store,
          &positions,
          cursor,
          |row| self.take_row(row),
          |scanned| pace.should_yield_at_stride(scanned),
        );
      });
      match step_out {
        PackRowScanStep::Done => break,
        PackRowScanStep::More(next) => {
          cursor = Some(next);
          pace.yield_turn().await;
        }
        PackRowScanStep::Failed => return None,
      }
    }
    (self.read == positions.end.saturating_sub(positions.start)).then_some(())
  }

  /// Reads the reserved packs' rows, sorts each pack's by offset, and lays the packs after the
  /// resident table's in landing order, in A-783 slices.
  pub(crate) async fn populate<F>(
    mut self,
    format: ObjectFormat,
    pace: &mut ShardTurnPace,
    lend_repo: &mut F,
  ) -> Result<BuiltSegments, TablePopulateError>
  where
    F: FnMut(&mut dyn FnMut(&Repository, &ContentStore)),
  {
    self
      .read_rows(pace, lend_repo)
      .await
      .ok_or(TablePopulateError::Rows)?;
    let mut built = BuiltSegments {
      key: self.key,
      positions: self.positions,
      source_end: self.source_end,
      segments: Vec::new(),
      entry_count: 0,
      has_ref_delta: false,
      unverified_delta_count: 0,
    };
    let mut segments = self.segments;
    segments.retain(|segment| !segment.entries.is_empty());
    segments.sort_unstable_by_key(|segment| segment.first_position);
    for mut segment in segments {
      sort_by_offset(&mut segment.entries, segment.pack_len, Some(self.key), pace).await?;
      built
        .place(&mut segment, format, pace)
        .await
        .ok_or(TablePopulateError::Rows)?;
      name_thin_bases(&mut segment, pace, lend_repo).await?;
      segment.settle_charge().ok_or(TablePopulateError::Room)?;
      built.segments.push(segment);
    }
    Ok(built)
  }
}

impl BuiltSegments {
  /// Verifies that `segment`'s entries ascend without overlap inside their pack, lays them at the
  /// next base of the source space, and marks the deltas whose base landed before.
  async fn place(
    &mut self,
    segment: &mut PackSegment,
    format: ObjectFormat,
    pace: &mut ShardTurnPace,
  ) -> Option<()> {
    let trailer_len = u64::try_from(format.raw_len()).ok()?;
    let payload_end = segment.pack_len.checked_sub(trailer_len)?;
    let base = self.source_end;
    let mut cursor = PACK_HEADER_LEN;
    for chunk in segment.entries.chunks_mut(PACE_CHECK_STRIDE) {
      for entry in chunk {
        cursor = place_entry(entry, (base, cursor, payload_end), segment.first_position)?;
        self.has_ref_delta |= entry.thin && !segment.thin;
        self.unverified_delta_count = self
          .unverified_delta_count
          .saturating_add(usize::from(entry.is_delta()));
      }
      if pace.should_yield() {
        pace.yield_turn().await;
      }
    }
    segment.source.base = base;
    self.source_end = base_after(base, segment.pack_len)?;
    self.entry_count = self.entry_count.checked_add(segment.entries.len())?;
    Some(())
  }
}

/// Lays one entry at `base`, returning where it ends in its pack: refused where it begins before
/// `cursor` or ends past `payload_end`.
fn place_entry(
  entry: &mut PackEntryMeta,
  (base, cursor, payload_end): (u64, u64, u64),
  first_position: u32,
) -> Option<u64> {
  let end = entry.offset.checked_add(u64::from(entry.raw_len))?;
  if entry.offset < cursor || end > payload_end {
    return None;
  }
  entry.offset = entry.offset.checked_add(base)?;
  entry.thin = entry.is_delta() && entry.base_position < first_position;
  Some(end)
}

/// Where the pack after one of `pack_len` bytes at `base` begins: the first whole piece more than a
/// piece past its end.
fn base_after(base: u64, pack_len: u64) -> Option<u64> {
  let piece = u64::try_from(PIECE_BYTES).ok()?;
  base
    .checked_add(pack_len)?
    .checked_next_multiple_of(piece)?
    .checked_add(piece)
}

/// Keeps the name of each of `segment`'s thin deltas' bases, in A-783 slices.
async fn name_thin_bases<F>(
  segment: &mut PackSegment,
  pace: &mut ShardTurnPace,
  lend_repo: &mut F,
) -> Result<(), TablePopulateError>
where
  F: FnMut(&mut dyn FnMut(&Repository, &ContentStore)),
{
  if !segment.thin {
    return Ok(());
  }
  let thin = segment.entries.iter().filter(|entry| entry.thin).count();
  segment
    .thin_bases
    .try_reserve_exact(thin)
    .map_err(|_| TablePopulateError::Room)?;
  let mut at = 0_usize;
  while at < segment.entries.len() {
    let mut named = None;
    lend_repo(&mut |repository, store| named = name_slice(segment, at, (repository, store), pace));
    at = named.ok_or(TablePopulateError::Rows)?;
    if at < segment.entries.len() {
      pace.yield_turn().await;
    }
  }
  Ok(())
}

/// One slice of [`name_thin_bases`] from entry `at`: the entry the next slice begins at.
fn name_slice(
  segment: &mut PackSegment,
  at: usize,
  (repository, store): (&Repository, &ContentStore),
  pace: &ShardTurnPace,
) -> Option<usize> {
  let mut next = at;
  while let Some(entry) = segment.entries.get(next) {
    if entry.thin {
      let id = repository.id_at(store, u64::from(entry.base_position))?;
      segment.thin_bases.push(ThinBase {
        offset: entry.offset,
        name: base_name(&id),
      });
    }
    next = next.saturating_add(1);
    if pace.should_yield_at_stride(next.saturating_sub(at)) {
      break;
    }
  }
  Some(next)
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
    delta_verified: base_position == NO_BASE_POSITION,
    thin: false,
    crc32: row.crc32,
  })
}

/// Sorts a pack's entries by offset in A-783 slices: one pass for each byte an offset in a pack of
/// `pack_len` bytes needs, the lowest first, each pass a read in order and [`BYTE_VALUES`] writes in
/// order into a second buffer charged for the sort alone (evicting idle LRU tables other than `keep`
/// on pressure). A stride's worth is sorted in place.
///
/// Measured 2026-12-10 on `git/git`'s 424,533 entries, Apple M5 Max under load: the three-way
/// quicksort this replaces took 66 ms of a 128 ms cold plan and first wave.
pub(crate) async fn sort_by_offset(
  entries: &mut Vec<PackEntryMeta>,
  pack_len: u64,
  keep: Option<PackTableKey>,
  pace: &mut ShardTurnPace,
) -> Result<(), TablePopulateError> {
  if entries.len() <= PACE_CHECK_STRIDE {
    entries.sort_unstable_by_key(|entry| entry.offset);
    return Ok(());
  }
  let scratch_bytes = segment_bytes(entries.len(), 0).ok_or(TablePopulateError::Room)?;
  let scratch_budget =
    acquire_budget_preserving(keep, scratch_bytes).ok_or(TablePopulateError::Room)?;
  let mut scratch: Vec<PackEntryMeta> = Vec::new();
  scratch
    .try_reserve_exact(entries.len())
    .map_err(|_| TablePopulateError::Room)?;
  for chunk in entries.chunks(SORT_PACE_STRIDE) {
    scratch.extend_from_slice(chunk);
    if pace.should_yield() {
      pace.yield_turn().await;
    }
  }
  let digits = usize::try_from(
    u64::BITS
      .saturating_sub(pack_len.leading_zeros())
      .div_ceil(u8::BITS),
  )
  .map_err(|_| TablePopulateError::Rows)?;
  for digit in 0..digits {
    deal_by_byte(entries, &mut scratch, digit, pace).await;
    core::mem::swap(entries, &mut scratch);
  }
  drop(scratch);
  drop(scratch_budget);
  Ok(())
}

/// The value of byte `digit` of `entry`'s offset, the lowest byte first.
#[inline]
fn offset_byte(entry: &PackEntryMeta, digit: usize) -> usize {
  entry
    .offset
    .to_le_bytes()
    .get(digit)
    .map_or(0, |byte| usize::from(*byte))
}

/// One pass of [`sort_by_offset`]: deals `from` into `to`, as long, by offset byte `digit`, entries
/// of one value kept in their order.
async fn deal_by_byte(
  from: &[PackEntryMeta],
  to: &mut [PackEntryMeta],
  digit: usize,
  pace: &mut ShardTurnPace,
) {
  let mut next = pile_starts(from, digit, pace).await;
  for chunk in from.chunks(SORT_PACE_STRIDE) {
    deal_chunk(chunk, to, digit, &mut next);
    if pace.should_yield() {
      pace.yield_turn().await;
    }
  }
}

/// Where each value of offset byte `digit` begins once `from` is dealt by it.
async fn pile_starts(
  from: &[PackEntryMeta],
  digit: usize,
  pace: &mut ShardTurnPace,
) -> [usize; BYTE_VALUES] {
  let mut piles = [0_usize; BYTE_VALUES];
  for chunk in from.chunks(SORT_PACE_STRIDE) {
    for entry in chunk {
      if let Some(count) = piles.get_mut(offset_byte(entry, digit)) {
        *count = count.saturating_add(1);
      }
    }
    if pace.should_yield() {
      pace.yield_turn().await;
    }
  }
  let mut start = 0_usize;
  for pile in &mut piles {
    let count = core::mem::replace(pile, start);
    start = start.saturating_add(count);
  }
  piles
}

/// Deals `chunk` onto its piles in `to`, whose next free places `next` keeps.
fn deal_chunk(
  chunk: &[PackEntryMeta],
  to: &mut [PackEntryMeta],
  digit: usize,
  next: &mut [usize; BYTE_VALUES],
) {
  for entry in chunk {
    if let Some(slot) = next.get_mut(offset_byte(entry, digit))
      && let Some(place) = to.get_mut(*slot)
    {
      *place = *entry;
      *slot = slot.saturating_add(1);
    }
  }
}

/// Records one [`PACK_ORDER_TABLE_HITS`] cache-hit increment on the active shard.
pub(crate) fn record_table_hit() {
  let _ = crate::state::with_state_counted(|state| state.count(PACK_ORDER_TABLE_HITS, 1));
}

/// Queries `PACK_ORDER_CACHE` for `key`, running `visit` on a cache hit without cloning the table
/// or incrementing [`PACK_ORDER_TABLE_HITS`].
pub(crate) fn with_cached_table_uncounted<R>(
  key: PackTableKey,
  visit: impl FnOnce(&PackOrderTable) -> R,
) -> Option<R> {
  with_cache(|cache| cache.touch(key).map(|table| visit(table))).flatten()
}

/// Makes room for `adding` bytes of `key`'s table within [`derived_pack_table_cache_cap`],
/// evicting other repositories' tables least recently used: `None` where the table alone is past it.
fn make_table_room(key: PackTableKey, adding: u64) -> Option<()> {
  let (own, cached) = with_cache(|cache| {
    let own = cache.touch(key).map_or(0, |table| table.charged_bytes());
    (own, cache.total_bytes())
  })?;
  let admittable = crate::state::with_state(|state| state.store.admittable())?;
  let cap = derived_pack_table_cache_cap(admittable.saturating_add(cached)).get();
  if own.checked_add(adding)? > cap {
    return None;
  }
  let over = cached.saturating_add(adding).saturating_sub(cap);
  with_cache(|cache| cache.evict_at_least(Some(key), over))?;
  Some(())
}

/// Charges and allocates a segment for each of `packed`'s packs `key`'s resident table lacks,
/// OUTSIDE any `ShardState` borrow.
pub(crate) fn reserve_build(key: PackTableKey, packed: &PackedRepository) -> Option<TableBuild> {
  let (from, source_end, resident) = with_cached_table_uncounted(key, |table| {
    let packs: BTreeSet<ContentId> = table
      .segments
      .iter()
      .map(|segment| segment.source.pack)
      .collect();
    (table.objects, table.source_end, packs)
  })
  .unwrap_or_default();
  let rows = usize::try_from(packed.objects.checked_sub(from)?).ok()?;
  let lacking = || {
    packed
      .packs
      .iter()
      .filter(|pack| !resident.contains(&pack.pack_id))
      .map(|pack| {
        let declared = usize::try_from(pack.entry_count).unwrap_or(usize::MAX);
        (pack, declared.min(rows))
      })
  };
  let adding = lacking().try_fold(0_u64, |sum, (pack, rows)| {
    sum.checked_add(segment_bytes(rows, if pack.thin { rows } else { 0 })?)
  })?;
  make_table_room(key, adding)?;
  let mut segments = Vec::new();
  let mut by_pack = BTreeMap::new();
  for (pack, rows) in lacking() {
    by_pack.insert(pack.pack_id, segments.len());
    segments.push(PackSegment::reserve(key, pack, rows)?);
  }
  Some(TableBuild {
    key,
    positions: from..packed.objects,
    source_end,
    segments,
    by_pack,
    latest: 0,
    read: 0,
  })
}

/// Puts `built` after what its repository's table held when the build was reserved. Another clone
/// that grew the table as far meanwhile leaves it as it is; `None` where the table was evicted or
/// ends elsewhere, so `built` fits nothing.
pub(crate) fn grow_table(built: BuiltSegments) -> Option<()> {
  with_cache(|cache| {
    let key = built.key;
    if cache.touch(key).is_none() {
      cache.tables.push_back(PackOrderTable::empty(key));
    }
    let table = cache.touch(key)?;
    if table.objects == built.positions.start {
      table.append(built);
      return Some(());
    }
    let grown = table.objects >= built.positions.end;
    if table.segments.is_empty() {
      cache.tables.pop_back();
    }
    grown.then_some(())
  })
  .flatten()
}

/// Marks `key`'s cached [`PackOrderTable`] as holding a delta the rewrite cannot carry, so later
/// filtered clones skip directly to `loose()` ([`PackOrderTable::has_ref_delta`]).
pub(crate) fn mark_has_ref_delta(key: PackTableKey) {
  let _ = with_cache(|cache| {
    if let Some(table) = cache.touch(key) {
      table.has_ref_delta = true;
    }
  });
}

/// Linear two-pointer merge marking every delta entry in `table` whose offset appears in strictly
/// ascending `verified_offsets` as `delta_verified = true`.
fn mark_table_deltas_verified(table: &mut PackOrderTable, verified_offsets: &[u64]) {
  let mut off_idx = 0_usize;
  let entries = table
    .segments
    .iter_mut()
    .flat_map(|segment| segment.entries.iter_mut());
  for entry in entries {
    while let Some(&target) = verified_offsets.get(off_idx)
      && target < entry.offset
    {
      off_idx = off_idx.saturating_add(1);
    }
    let Some(&target) = verified_offsets.get(off_idx) else {
      return;
    };
    if target == entry.offset && !entry.delta_verified {
      entry.delta_verified = true;
      table.unverified_delta_count = table.unverified_delta_count.saturating_sub(1);
    }
  }
}

/// Marks strictly ascending source offsets `verified_offsets` as verified delta headers on `key`'s
/// cached [`PackOrderTable`] so repeat clones skip redundant header checks.
pub(crate) fn mark_deltas_verified(key: PackTableKey, verified_offsets: &[u64]) {
  if verified_offsets.is_empty() {
    return;
  }
  let _ = with_cache(|cache| {
    if let Some(table) = cache.touch(key) {
      mark_table_deltas_verified(table, verified_offsets);
    }
  });
}

/// Drops `key`'s cached [`PackOrderTable`], whose packs are no longer its repository's
/// ([`PackOrderTable::agrees_with`]).
pub(crate) fn forget_table(key: PackTableKey) {
  let _ = with_cache(|cache| cache.tables.retain(|table| table.key != key));
}

/// Total `ShardBudget` bytes reclaimable by evicting idle [`PackOrderTable`] entries other than
/// `keep` on the current shard thread.
pub(crate) fn evictable_bytes(keep: Option<PackTableKey>) -> u64 {
  with_cache(|cache| cache.evictable_bytes(keep)).unwrap_or(0)
}

/// Evicts least-recently-used cached [`PackOrderTable`] entries but `keep` to reclaim at least
/// `needed_bytes` back to `ShardBudget` under live memory pressure, returning the bytes freed.
pub(crate) fn evict_for_pressure(keep: Option<PackTableKey>, needed_bytes: u64) -> u64 {
  with_cache(|cache| cache.evict_at_least(keep, needed_bytes)).unwrap_or(0)
}

/// Acquires `bytes` from `ShardBudget`, evicting idle LRU [`PackOrderTable`] entries other than
/// `keep` only when live headroom plus evictable tables can satisfy `bytes`.
pub(crate) fn acquire_budget_preserving(
  keep: Option<PackTableKey>,
  bytes: u64,
) -> Option<ShardBudgetGuard> {
  loop {
    let free = match ShardBudgetGuard::acquire(ParallelReadBudget::Shard, bytes) {
      Ok(guard) => return Some(guard),
      Err(ParallelReadError::OverBudget { available, .. }) => available,
      Err(_) => return None,
    };
    let evictable = evictable_bytes(keep);
    if evictable == 0 || free.saturating_add(evictable) < bytes {
      return None;
    }
    let deficit = bytes.saturating_sub(free).max(1);
    if evict_for_pressure(keep, deficit) == 0 {
      return None;
    }
  }
}

/// Evicts every cached [`PackOrderTable`] entry on the current shard thread and returns total
/// released bytes.
#[cfg(test)]
pub(crate) fn evict_all() -> u64 {
  evict_for_pressure(None, u64::MAX)
}

/// Current live `ShardBudget` bytes held by `PACK_ORDER_CACHE` on this shard thread.
#[cfg(test)]
pub(crate) fn cached_bytes() -> u64 {
  with_cache(|cache| cache.total_bytes()).unwrap_or(0)
}
