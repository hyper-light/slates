//! 13-core `BulkPool` parallel slice assembly for filtered single-pack Git partial clones
//! (§4.17.2, Wave 13.2B `W13.2-A2`).
//!
//! **Why this exists.** Cold `git clone --filter=blob:none` and `--filter=blob:limit=<N>` over a
//! clean single-pack repository previously walked `OrderScan` + serial `StoreOwner` `loose()` on a
//! single core (`196.4 ms` on `git/git`, `1.67x` Apache). With a cached `ShardBudget`-charged
//! [`super::pack_table::PackOrderTable`], this module:
//! 1. Filters offset-sorted entries by `wanted` bitset in `< 1 ms`.
//! 2. Verifies **before** fixpoint that every kept `OFS_DELTA` has its full transitive base chain
//!    inside `wanted` (and no excluded base / forward reference / external `REF_DELTA`); otherwise
//!    falls back cleanly to serial `loose()`.
//! 3. Runs a monotone `OFS_DELTA` output-offset fixpoint (`<= 10` passes; 2 passes in practice)
//!    giving exact output offsets, rewritten varint lengths, and exact total `Content-Length`.
//! 4. Partitions kept entries into derived `2–4 MiB` slices and fans out verified
//!    `slates_store::verify::read_and_verify_extent` (keyed BLAKE3) + `crc32fast::hash` +
//!    `OFS_DELTA` header rewrite + contiguous payload copy across all parked `BulkPool` helpers.
//! 5. Streams completed slices in deterministic order through hardware-accelerated
//!    `Hasher::pack_checksum` and in-place Git sideband-64k framing with exact `Content-Length`.

use std::collections::{BTreeMap, VecDeque};

use slates_db::catalog::RepositoryId;
use slates_git::Admission;
use slates_git::entry::{self, Header, PACK_HEADER_LEN, Representation};
use slates_git::object_name::{Hasher, ObjectFormat};
use slates_git::store::{Positions, entry_crc32, write_pack_header};
use slates_machine::{Derived, derived};
use slates_store::owner::{OwnerError, StoreHandle};
use slates_store::staging::Identity;
use slates_store::store::{PIECE_BYTES, StoreError};
use slates_store::texts::Place;
use slates_store::verify::{
  ExtentAuth, ExtentCopy, ExtentRead, ImmutableLogReader, VerifiedExtent, VerifiedReadPlan,
  read_and_verify_extent,
};
use slates_vcs::ContentId;

use crate::vcs_http::git::upload::{DirectPackSlabError, DirectPackSlabStep};
use crate::vcs_store::parallel_read::{
  BatchCancelHandle, FdPermitBatch, HelperCancelGuard, InFlightBatchGuard, ParallelReadBudget,
  ShardBudgetGuard, reclaim_settled_cancellations,
};

use super::pack_table::{
  NO_BASE_POSITION, PackEntryMeta, PackOrderTable, PackTableKey, ShardTurnPace,
  evict_for_pressure_except, insert_or_keep, mark_deltas_verified, mark_has_ref_delta,
  record_table_hit, with_cached_table_uncounted,
};
use super::{
  DirectStepError, MAX_PLAN_SEGMENT_BYTES, ParkedReader, RESIDENT_REFUSED, ReadyWireSlab,
  WHOLE_REPO_FILTERED_CLONES, acquire_direct_budget, acquire_reader_fd_permit, direct_fd_ceiling,
  extent_header_slack, frame_extent_in_place, framed_range_wire_len, map_store_err_to_slab, to_u64,
};

/// Counter: partial-clone output slices assembled in parallel via verified extent reads and
/// `OFS_DELTA` header rewrite (W13.2-A2 non-vacuity). Format: a counter name.
pub(crate) const PARTIAL_PARALLEL_SLICES: &str = "vcs.git.upload.partial_parallel_slices";

/// Format: bit shift per 7-bit varint group in Git `OBJ_OFS_DELTA` offset encoding
/// (`gitformat-pack.adoc` 257-262).
const OFS_GROUP_BITS: u32 = 7;

/// Format: maximum encoded byte length of a 64-bit `OFS_DELTA` relative offset, bounding monotone
/// fixpoint iterations (`MAX_PACK_OBJECT_HEADER` = 10 bytes, `git/pack.h` 126).
const MAX_OFS_VARINT_BYTES: usize = 10;

/// Format: bit shift extracting the 3-bit Git object type from a pack entry's first byte
/// (`gitformat-pack.adoc` 55).
const FIRST_TYPE_SHIFT: u32 = 4;

/// Format: 3-bit mask isolating the Git object type in a pack entry's first byte.
const FIRST_TYPE_MASK: u8 = 0x07;

/// Single-pack partial-clone seed captured during `ShardPacks::begin` so `Upload<L>` can plan and
/// verify Wave 1 of [`PartialPackParallel`] before latching `Content-Length`.
#[derive(Clone, Debug)]
pub(crate) struct PartialPackSeed {
  /// Single packfile content id.
  pub(crate) pack_id: ContentId,
  /// Byte length of the source packfile.
  pub(crate) pack_len: u64,
  /// Entry count declared in the source packfile header.
  pub(crate) entry_count: u64,
  /// Repository object hash format (SHA-1 or SHA-256).
  pub(crate) format: ObjectFormat,
  /// Wanted repository object positions for this filtered clone.
  pub(crate) wanted: Positions,
  /// Whether negotiation took the `whole_repo_filtered` fast path (for counter parity).
  pub(crate) whole_repo_filtered: bool,
}

/// One kept pack entry with verified source coordinates and converged fixpoint output geometry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PlannedPartialEntry {
  /// Source byte offset in the single packfile.
  pub(crate) src_offset: u64,
  /// Source raw entry byte length (header + compressed payload).
  pub(crate) src_raw_len: u32,
  /// Source base entry offset for `OFS_DELTA` entries (`0` for whole entries).
  pub(crate) src_base_offset: u64,
  /// Converged output byte offset in the emitted partial packfile.
  pub(crate) out_offset: u64,
  /// Converged output raw entry byte length after `OFS_DELTA` varint rewrite.
  pub(crate) dst_raw_len: u32,
  /// Converged positive relative distance (`out_offset - dst_base_offset`), or `0` for whole.
  pub(crate) dst_ofs_dist: u64,
  /// Git pack object kind number (`Kind::pack_number()`).
  pub(crate) kind: u8,
  /// Whether this entry's on-disk header has already been verified as a canonical `OFS_DELTA`
  /// (always `true` for whole entries; fits in existing struct padding for zero extra RAM).
  pub(crate) delta_verified: bool,
  /// Expected CRC32 over the source raw entry bytes.
  pub(crate) crc32: u32,
}

impl PlannedPartialEntry {
  /// Whether this entry is an `OFS_DELTA` requiring relative-offset header rewrite.
  #[inline]
  pub(crate) const fn is_ofs_delta(self) -> bool {
    self.dst_ofs_dist > 0
  }
}

/// Converged offset-sorted partial-pack assembly plan computed purely in RAM before any disk I/O.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PartialPackPlan {
  /// Kept entries in strictly ascending source and output offset order.
  pub(crate) entries: Vec<PlannedPartialEntry>,
  /// Exact emitted object count for the 12-byte Git packfile header.
  pub(crate) object_count: u32,
  /// Exact total raw byte length of the emitted partial packfile (header + entries + trailer).
  pub(crate) output_pack_len: u64,
}

/// Contiguous slice of [`PartialPackPlan::entries`] assigned to one `BulkPool` helper worker.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PartialSliceSpan {
  /// Deterministic `0..total_slices` index.
  pub(crate) slice_idx: usize,
  /// Start index in `PartialPackPlan::entries`.
  pub(crate) entry_start: usize,
  /// Exclusive end index in `PartialPackPlan::entries`.
  pub(crate) entry_end: usize,
  /// Output pack byte start covered by this slice (`0` for slice 0).
  pub(crate) out_start: u64,
  /// Output pack byte end covered by this slice (`output_pack_len` for the final slice).
  pub(crate) out_end: u64,
  /// Upper bound on coalesced source-pack bytes spanned by this slice (`<= MAX_PLAN_SEGMENT_BYTES`).
  pub(crate) src_bytes: u64,
  /// Whether this slice writes the 12-byte Git pack header at `out_start == 0`.
  pub(crate) include_header: bool,
  /// Whether this slice reserves the trailing pack checksum bytes at `out_end == output_pack_len`.
  pub(crate) include_trailer: bool,
}

/// Computes exact canonical byte length of a Git `OBJ_OFS_DELTA` relative negative offset
/// (`dist >= 1`), matching `slates_git::entry::write_offset` bit-for-bit:
/// `1..=127 -> 1`, `128..=16_511 -> 2`, `16_512..=2_113_663 -> 3`, up to 10 bytes.
pub(crate) fn ofs_varint_len(dist: u64) -> Option<usize> {
  if dist == 0 {
    return None;
  }
  let mut len = 1_usize;
  let mut rest = dist.checked_shr(OFS_GROUP_BITS).unwrap_or(0);
  while rest != 0 {
    rest = rest.saturating_sub(1);
    len = len.saturating_add(1);
    rest = rest.checked_shr(OFS_GROUP_BITS).unwrap_or(0);
  }
  Some(len)
}

/// Dense or sparse position-to-kept-index lookup table used during pre-fixpoint chain validation.
enum KeptIndexLookup {
  Dense(Vec<u32>),
  Sparse(BTreeMap<u32, u32>),
}

impl KeptIndexLookup {
  fn new(max_position: u32, entry_count: usize) -> Option<Self> {
    let dense_len = usize::try_from(max_position).ok()?.checked_add(1)?;
    let dense_cap = entry_count
      .saturating_mul(crate::bulk_pool::INBOX_SLOTS)
      .max(
        PIECE_BYTES
          .checked_div(core::mem::size_of::<u32>())
          .unwrap_or(1),
      );
    if dense_len <= dense_cap {
      let mut table = Vec::new();
      table.try_reserve_exact(dense_len).ok()?;
      table.resize(dense_len, NO_BASE_POSITION);
      Some(Self::Dense(table))
    } else {
      Some(Self::Sparse(BTreeMap::new()))
    }
  }

  fn insert(&mut self, position: u32, kept_idx: u32) {
    match self {
      Self::Dense(table) => {
        if let Ok(idx) = usize::try_from(position)
          && let Some(slot) = table.get_mut(idx)
        {
          *slot = kept_idx;
        }
      }
      Self::Sparse(map) => {
        map.insert(position, kept_idx);
      }
    }
  }

  fn get(&self, position: u32) -> Option<u32> {
    match self {
      Self::Dense(table) => {
        let idx = usize::try_from(position).ok()?;
        let found = *table.get(idx)?;
        (found != NO_BASE_POSITION).then_some(found)
      }
      Self::Sparse(map) => map.get(&position).copied(),
    }
  }
}

/// Pre-validated kept delta links extracted before the monotone fixpoint begins.
struct PreFixpointState {
  kept: Vec<PackEntryMeta>,
  base_kept_idx: Vec<u32>,
  src_varint_len: Vec<u8>,
}

/// Validates one kept entry's delta link (`base_idx < idx`, `base.offset < entry.offset`,
/// `raw_len > ofs_varint_len(src_dist)`), returning `(base_kept_idx, src_varint_len)`.
fn validate_single_kept_delta(
  kept: &[PackEntryMeta],
  lookup: &KeptIndexLookup,
  idx: usize,
  entry: &PackEntryMeta,
) -> Option<(u32, u8)> {
  if !entry.is_delta() {
    return Some((NO_BASE_POSITION, 0));
  }
  let base_idx_u32 = lookup.get(entry.base_position)?;
  let base_idx = usize::try_from(base_idx_u32).ok()?;
  if base_idx >= idx {
    return None;
  }
  let base_entry = kept.get(base_idx)?;
  let src_dist = entry.offset.checked_sub(base_entry.offset)?;
  let varint_u8 = u8::try_from(ofs_varint_len(src_dist)?).ok()?;
  if u64::from(entry.raw_len) <= u64::from(varint_u8) {
    return None;
  }
  Some((base_idx_u32, varint_u8))
}

/// Filters `entries` by `wanted` and verifies before fixpoint that every kept delta's transitive
/// base chain lies strictly earlier in `kept` (necessary and sufficient over strictly ascending
/// offsets). Returns `None` whenever any base is excluded, forward-referenced, or missing.
fn collect_closed_kept_entries(
  entries: &[PackEntryMeta],
  max_position: u32,
  wanted: &Positions,
) -> Option<PreFixpointState> {
  let target_count = usize::try_from(wanted.len()).ok()?;
  if target_count == 0 || u32::try_from(target_count).is_err() {
    return None;
  }
  let mut lookup = KeptIndexLookup::new(max_position, entries.len())?;
  let mut kept = Vec::new();
  kept.try_reserve_exact(target_count).ok()?;
  for &entry in entries {
    if wanted.contains(u64::from(entry.position)) {
      let kept_idx = u32::try_from(kept.len()).ok()?;
      if kept_idx == NO_BASE_POSITION {
        return None;
      }
      lookup.insert(entry.position, kept_idx);
      kept.push(entry);
    }
  }
  if kept.len() != target_count {
    return None;
  }
  validate_closed_delta_chains(kept, &lookup)
}

/// Validates every kept delta has `base_idx < i` in `kept`, `base.offset < entry.offset`, and
/// `raw_len > ofs_varint_len(src_dist)` without copying `kept`.
fn validate_closed_delta_chains(
  kept: Vec<PackEntryMeta>,
  lookup: &KeptIndexLookup,
) -> Option<PreFixpointState> {
  let mut base_kept_idx = Vec::new();
  base_kept_idx.try_reserve_exact(kept.len()).ok()?;
  let mut src_varint_len = Vec::new();
  src_varint_len.try_reserve_exact(kept.len()).ok()?;
  for (idx, entry) in kept.iter().enumerate() {
    let (base_u32, varint_u8) = validate_single_kept_delta(&kept, lookup, idx, entry)?;
    base_kept_idx.push(base_u32);
    src_varint_len.push(varint_u8);
  }
  Some(PreFixpointState {
    kept,
    base_kept_idx,
    src_varint_len,
  })
}

/// Recomputes one `OFS_DELTA` entry's rewritten raw length from current `cursor` and base output
/// offset; returns `None` on arithmetic overflow or invalid distance.
fn recompute_delta_entry_len(
  state: &PreFixpointState,
  out_at: &[u64],
  idx: usize,
  cursor: u64,
  base_u32: u32,
) -> Option<u32> {
  let base_idx = usize::try_from(base_u32).ok()?;
  let base_out = *out_at.get(base_idx)?;
  let dst_dist = cursor.checked_sub(base_out)?;
  let dst_varint = u64::try_from(ofs_varint_len(dst_dist)?).ok()?;
  let src_varint = u64::from(*state.src_varint_len.get(idx)?);
  let entry = state.kept.get(idx)?;
  let next_len_u64 = u64::from(entry.raw_len)
    .checked_sub(src_varint)?
    .checked_add(dst_varint)?;
  u32::try_from(next_len_u64).ok()
}

/// Advances one entry in a forward monotone fixpoint pass, returning `(next_cursor, changed)`.
fn step_fixpoint_entry(
  state: &PreFixpointState,
  out_at: &mut [u64],
  out_len: &mut [u32],
  idx: usize,
  cursor: u64,
) -> Option<(u64, bool)> {
  let slot_at = out_at.get_mut(idx)?;
  *slot_at = cursor;
  let base_u32 = *state.base_kept_idx.get(idx)?;
  let mut changed = false;
  if base_u32 != NO_BASE_POSITION {
    let next_len = recompute_delta_entry_len(state, out_at, idx, cursor, base_u32)?;
    let slot_len = out_len.get_mut(idx)?;
    if *slot_len != next_len {
      *slot_len = next_len;
      changed = true;
    }
  }
  let len_now = *out_len.get(idx)?;
  Some((cursor.checked_add(u64::from(len_now))?, changed))
}

/// Runs one forward monotone pass updating `out_at` and `out_len` for all kept entries; returns
/// `(end_offset, changed)` or `None` on overflow/invalid length.
fn run_fixpoint_pass(
  state: &PreFixpointState,
  out_at: &mut [u64],
  out_len: &mut [u32],
) -> Option<(u64, bool)> {
  let mut cursor = PACK_HEADER_LEN;
  let mut changed = false;
  for idx in 0..state.kept.len() {
    let (next_cursor, entry_changed) = step_fixpoint_entry(state, out_at, out_len, idx, cursor)?;
    cursor = next_cursor;
    changed |= entry_changed;
  }
  Some((cursor, changed))
}

/// Builds one converged [`PlannedPartialEntry`] from fixpoint output arrays.
fn build_planned_entry(
  state: &PreFixpointState,
  out_at: &[u64],
  out_len: &[u32],
  idx: usize,
  entry: &PackEntryMeta,
) -> Option<PlannedPartialEntry> {
  let out_offset = *out_at.get(idx)?;
  let dst_raw_len = *out_len.get(idx)?;
  let base_u32 = *state.base_kept_idx.get(idx)?;
  let (src_base_offset, dst_ofs_dist) = if base_u32 == NO_BASE_POSITION {
    (0_u64, 0_u64)
  } else {
    let base_idx = usize::try_from(base_u32).ok()?;
    let src_base = state.kept.get(base_idx)?.offset;
    let dst_base = *out_at.get(base_idx)?;
    (src_base, out_offset.checked_sub(dst_base)?)
  };
  Some(PlannedPartialEntry {
    src_offset: entry.offset,
    src_raw_len: entry.raw_len,
    src_base_offset,
    out_offset,
    dst_raw_len,
    dst_ofs_dist,
    kind: entry.kind,
    delta_verified: entry.delta_verified,
    crc32: entry.crc32,
  })
}

/// Allocates initial fixpoint offset (`PACK_HEADER_LEN`) and raw-length arrays from `state`.
fn init_fixpoint_arrays(state: &PreFixpointState) -> Option<(Vec<u64>, Vec<u32>)> {
  let count = state.kept.len();
  let mut out_at = Vec::new();
  out_at.try_reserve_exact(count).ok()?;
  out_at.resize(count, PACK_HEADER_LEN);
  let mut out_len = Vec::new();
  out_len.try_reserve_exact(count).ok()?;
  for entry in &state.kept {
    out_len.push(entry.raw_len);
  }
  Some((out_at, out_len))
}

/// Computes `(object_count, output_pack_len)` from kept entry count, converged payload end, and
/// pack hash format.
fn plan_output_geometry(
  entry_count: usize,
  payload_end: u64,
  format: ObjectFormat,
) -> Option<(u32, u64)> {
  let trailer_len = u64::try_from(format.raw_len()).ok()?;
  let output_pack_len = payload_end.checked_add(trailer_len)?;
  let object_count = u32::try_from(entry_count).ok()?;
  Some((object_count, output_pack_len))
}

/// Runs monotone `OFS_DELTA` fixpoint passes until convergence (`<= 10` passes), returning the
/// converged payload end offset.
fn converge_fixpoint(
  state: &PreFixpointState,
  out_at: &mut [u64],
  out_len: &mut [u32],
) -> Option<u64> {
  for _ in 0..MAX_OFS_VARINT_BYTES {
    let (end_off, changed) = run_fixpoint_pass(state, out_at, out_len)?;
    if !changed {
      return Some(end_off);
    }
  }
  None
}

/// Filters `entries` by `wanted`, enforces closed `OFS_DELTA` base chains before fixpoint, and
/// converges exact output offsets and total pack length in `<= 10` monotone passes.
pub(crate) fn filter_and_plan_entries(
  entries: &[PackEntryMeta],
  max_position: u32,
  has_ref_delta: bool,
  wanted: &Positions,
  format: ObjectFormat,
) -> Option<PartialPackPlan> {
  if has_ref_delta {
    return None;
  }
  let state = collect_closed_kept_entries(entries, max_position, wanted)?;
  let (mut out_at, mut out_len) = init_fixpoint_arrays(&state)?;
  let payload_end = converge_fixpoint(&state, &mut out_at, &mut out_len)?;
  let (object_count, output_pack_len) =
    plan_output_geometry(state.kept.len(), payload_end, format)?;
  build_planned_entries(&state, &out_at, &out_len, object_count, output_pack_len)
}

/// Materializes [`PartialPackPlan`] from converged fixpoint arrays.
fn build_planned_entries(
  state: &PreFixpointState,
  out_at: &[u64],
  out_len: &[u32],
  object_count: u32,
  output_pack_len: u64,
) -> Option<PartialPackPlan> {
  let mut planned = Vec::new();
  planned.try_reserve_exact(state.kept.len()).ok()?;
  for (idx, entry) in state.kept.iter().enumerate() {
    planned.push(build_planned_entry(state, out_at, out_len, idx, entry)?);
  }
  Some(PartialPackPlan {
    entries: planned,
    object_count,
    output_pack_len,
  })
}

/// Outcome of scanning one cooperative A-783 slice of a cached [`PackOrderTable`].
enum CollectSliceStep {
  /// Reached `next_idx`; yield on the shard before resuming.
  More(usize),
  /// Finished scanning the cached table cleanly.
  Done,
  /// Table refused (`has_ref_delta`, evicted, or position overflow).
  Abort,
}

/// Scans one A-783 quantum-bounded slice of `table.entries()[start..]` into `kept` and `lookup`.
fn collect_cached_kept_slice(
  table: &PackOrderTable,
  start: usize,
  wanted: &Positions,
  kept: &mut Vec<PackEntryMeta>,
  lookup: &mut KeptIndexLookup,
  pace: &ShardTurnPace,
) -> CollectSliceStep {
  if table.has_ref_delta() {
    return CollectSliceStep::Abort;
  }
  let entries = table.entries();
  let mut scanned = 0_usize;
  let mut idx = start;
  while let Some(&entry) = entries.get(idx) {
    if wanted.contains(u64::from(entry.position)) {
      let Ok(kept_idx) = u32::try_from(kept.len()) else {
        return CollectSliceStep::Abort;
      };
      if kept_idx == NO_BASE_POSITION {
        return CollectSliceStep::Abort;
      }
      lookup.insert(entry.position, kept_idx);
      kept.push(entry);
    }
    idx = idx.saturating_add(1);
    scanned = scanned.saturating_add(1);
    if pace.should_yield_at_stride(scanned) {
      return CollectSliceStep::More(idx);
    }
  }
  CollectSliceStep::Done
}

/// Cooperatively filters `key`'s cached [`PackOrderTable`] by `wanted`, dropping the cache
/// `RefCell` borrow before every A-783 shard yield.
async fn collect_closed_kept_cooperative(
  key: PackTableKey,
  wanted: &Positions,
  pace: &mut ShardTurnPace,
) -> Option<PreFixpointState> {
  let target_count = usize::try_from(wanted.len()).ok()?;
  if target_count == 0 || u32::try_from(target_count).is_err() {
    return None;
  }
  let (max_position, entry_count, has_ref) = with_cached_table_uncounted(key, |t| {
    (t.max_position(), t.entries().len(), t.has_ref_delta())
  })?;
  if has_ref {
    return None;
  }
  let mut lookup = KeptIndexLookup::new(max_position, entry_count)?;
  let mut kept = Vec::new();
  kept.try_reserve_exact(target_count).ok()?;
  let mut cursor = 0_usize;
  loop {
    let step = with_cached_table_uncounted(key, |table| {
      collect_cached_kept_slice(table, cursor, wanted, &mut kept, &mut lookup, pace)
    })
    .unwrap_or(CollectSliceStep::Abort);
    match step {
      CollectSliceStep::Done => break,
      CollectSliceStep::More(next) => {
        cursor = next;
        pace.yield_turn().await;
      }
      CollectSliceStep::Abort => return None,
    }
  }
  if kept.len() != target_count {
    return None;
  }
  validate_closed_delta_chains_cooperative(kept, &lookup, pace).await
}

/// Cooperatively validates closed delta chains in A-783 slices without cloning `kept`.
async fn validate_closed_delta_chains_cooperative(
  kept: Vec<PackEntryMeta>,
  lookup: &KeptIndexLookup,
  pace: &mut ShardTurnPace,
) -> Option<PreFixpointState> {
  let mut base_kept_idx = Vec::new();
  base_kept_idx.try_reserve_exact(kept.len()).ok()?;
  let mut src_varint_len = Vec::new();
  src_varint_len.try_reserve_exact(kept.len()).ok()?;
  for (idx, entry) in kept.iter().enumerate() {
    let (base_u32, varint_u8) = validate_single_kept_delta(&kept, lookup, idx, entry)?;
    base_kept_idx.push(base_u32);
    src_varint_len.push(varint_u8);
    if pace.should_yield_at_stride(idx.saturating_add(1)) {
      pace.yield_turn().await;
    }
  }
  Some(PreFixpointState {
    kept,
    base_kept_idx,
    src_varint_len,
  })
}

/// Cooperatively runs one monotone fixpoint pass in A-783 slices.
async fn run_fixpoint_pass_cooperative(
  state: &PreFixpointState,
  out_at: &mut [u64],
  out_len: &mut [u32],
  pace: &mut ShardTurnPace,
) -> Option<(u64, bool)> {
  let mut cursor = PACK_HEADER_LEN;
  let mut changed = false;
  for idx in 0..state.kept.len() {
    let (next_cursor, entry_changed) = step_fixpoint_entry(state, out_at, out_len, idx, cursor)?;
    cursor = next_cursor;
    changed |= entry_changed;
    if pace.should_yield_at_stride(idx.saturating_add(1)) {
      pace.yield_turn().await;
    }
  }
  Some((cursor, changed))
}

/// Cooperatively builds [`PartialPackPlan`] from converged fixpoint arrays in A-783 slices.
async fn build_planned_entries_cooperative(
  state: &PreFixpointState,
  out_at: &[u64],
  out_len: &[u32],
  (object_count, output_pack_len): (u32, u64),
  pace: &mut ShardTurnPace,
) -> Option<PartialPackPlan> {
  let mut planned = Vec::new();
  planned.try_reserve_exact(state.kept.len()).ok()?;
  for (idx, entry) in state.kept.iter().enumerate() {
    planned.push(build_planned_entry(state, out_at, out_len, idx, entry)?);
    if pace.should_yield_at_stride(idx.saturating_add(1)) {
      pace.yield_turn().await;
    }
  }
  Some(PartialPackPlan {
    entries: planned,
    object_count,
    output_pack_len,
  })
}

/// Runs monotone `OFS_DELTA` fixpoint passes cooperatively until convergence (`<= 10` passes),
/// returning the converged payload end offset.
async fn converge_fixpoint_cooperative(
  state: &PreFixpointState,
  out_at: &mut [u64],
  out_len: &mut [u32],
  pace: &mut ShardTurnPace,
) -> Option<u64> {
  for _ in 0..MAX_OFS_VARINT_BYTES {
    let (end_off, changed) = run_fixpoint_pass_cooperative(state, out_at, out_len, pace).await?;
    if !changed {
      return Some(end_off);
    }
  }
  None
}

/// Cooperatively filters `key`'s cached [`PackOrderTable`], validates closed delta chains,
/// converges the monotone `OFS_DELTA` fixpoint, and materializes [`PartialPackPlan`].
async fn filter_and_plan_cached_cooperative(
  key: PackTableKey,
  wanted: &Positions,
  format: ObjectFormat,
  pace: &mut ShardTurnPace,
) -> Option<PartialPackPlan> {
  let state = collect_closed_kept_cooperative(key, wanted, pace).await?;
  let (mut out_at, mut out_len) = init_fixpoint_arrays(&state)?;
  let payload_end = converge_fixpoint_cooperative(&state, &mut out_at, &mut out_len, pace).await?;
  let geometry = plan_output_geometry(state.kept.len(), payload_end, format)?;
  build_planned_entries_cooperative(&state, &out_at, &out_len, geometry, pace).await
}

/// Derived target byte size per parallel partial-clone slice (`2–4 MiB` on Apple silicon for
/// multi-MiB clones, subdividing down to `PIECE_BYTES` for smaller clones so all active `BulkPool`
/// helpers participate; R3).
pub(crate) fn derived_partial_slice_bytes(total_out_bytes: u64, workers: usize) -> Derived<usize> {
  derived!(
    {
      let piece = PIECE_BYTES.max(1);
      let floor_slice = slates_mem::large::floor()
        .saturating_mul(crate::bulk_pool::INBOX_SLOTS)
        .max(piece);
      let ceil_slice = floor_slice
        .saturating_mul(crate::bulk_pool::INBOX_SLOTS)
        .max(floor_slice);
      if workers <= 1 || total_out_bytes == 0 {
        ceil_slice
      } else {
        let total_usize = usize::try_from(total_out_bytes).unwrap_or(usize::MAX);
        let per_worker = total_usize
          .div_ceil(workers)
          .div_ceil(piece)
          .saturating_mul(piece)
          .max(piece);
        per_worker.min(ceil_slice)
      }
    },
    "min(ceil_to(ceil(total_out_bytes / workers), PIECE_BYTES), large::floor * INBOX_SLOTS^2)",
    [
      "slates_mem::large::floor",
      "bulk_pool::INBOX_SLOTS",
      "slates_store::store::PIECE_BYTES",
      "bulk_pool::worker_count",
    ]
  )
}

/// Incremental `PIECE_BYTES`-gap-bridged source-byte accumulator bounding one slice's coalesced
/// `Place` sum strictly `<= MAX_PLAN_SEGMENT_BYTES`.
#[derive(Default)]
struct SliceSrcAccum {
  has_range: bool,
  cur_end: u64,
  src_bytes: u64,
}

impl SliceSrcAccum {
  /// Returns what `self.src_bytes` would become if `entry` were appended to the current slice.
  fn preview_with(&self, entry: &PlannedPartialEntry) -> u64 {
    let start = entry.src_offset;
    let end = start.saturating_add(u64::from(entry.src_raw_len));
    let gap_bridge = to_u64(PIECE_BYTES);
    if self.has_range && start <= self.cur_end.saturating_add(gap_bridge) {
      let added = end.saturating_sub(self.cur_end);
      self.src_bytes.saturating_add(added)
    } else {
      self.src_bytes.saturating_add(u64::from(entry.src_raw_len))
    }
  }

  /// Appends `entry` into this slice's coalesced source-byte accumulator.
  fn push(&mut self, entry: &PlannedPartialEntry) {
    let start = entry.src_offset;
    let end = start.saturating_add(u64::from(entry.src_raw_len));
    let gap_bridge = to_u64(PIECE_BYTES);
    if self.has_range && start <= self.cur_end.saturating_add(gap_bridge) {
      let added = end.saturating_sub(self.cur_end);
      self.src_bytes = self.src_bytes.saturating_add(added);
      self.cur_end = self.cur_end.max(end);
    } else {
      self.has_range = true;
      self.cur_end = end;
      self.src_bytes = self.src_bytes.saturating_add(u64::from(entry.src_raw_len));
    }
  }
}

/// Constructs one finalized [`PartialSliceSpan`] covering `entry_start..entry_end`.
fn build_slice_span(
  plan: &PartialPackPlan,
  slice_idx: usize,
  (entry_start, entry_end): (usize, usize),
  src_bytes: u64,
) -> PartialSliceSpan {
  let include_header = slice_idx == 0;
  let include_trailer = entry_end == plan.entries.len();
  let out_start = if include_header {
    0_u64
  } else {
    plan
      .entries
      .get(entry_start)
      .map_or(0_u64, |first| first.out_offset)
  };
  let out_end = if include_trailer {
    plan.output_pack_len
  } else {
    plan
      .entries
      .get(entry_end.saturating_sub(1))
      .map_or(0_u64, |last| {
        last.out_offset.saturating_add(u64::from(last.dst_raw_len))
      })
  };
  PartialSliceSpan {
    slice_idx,
    entry_start,
    entry_end,
    out_start,
    out_end,
    src_bytes,
    include_header,
    include_trailer,
  }
}

/// Partitions `plan.entries` into contiguous output slices of approximately `target_slice_bytes`
/// while keeping every slice's coalesced source span strictly `<= MAX_PLAN_SEGMENT_BYTES`.
pub(crate) fn partition_partial_slices(
  plan: &PartialPackPlan,
  target_slice_bytes: usize,
) -> Vec<PartialSliceSpan> {
  if plan.entries.is_empty() {
    return Vec::new();
  }
  let target = to_u64(target_slice_bytes.max(1));
  let mut slices = Vec::new();
  let mut entry_start = 0_usize;
  let mut accum = PACK_HEADER_LEN;
  let mut src_acc = SliceSrcAccum::default();
  for (idx, entry) in plan.entries.iter().enumerate() {
    if idx > entry_start && src_acc.preview_with(entry) > MAX_PLAN_SEGMENT_BYTES {
      slices.push(build_slice_span(
        plan,
        slices.len(),
        (entry_start, idx),
        src_acc.src_bytes,
      ));
      entry_start = idx;
      accum = 0;
      src_acc = SliceSrcAccum::default();
    }
    src_acc.push(entry);
    accum = accum.saturating_add(u64::from(entry.dst_raw_len));
    let is_last = idx.saturating_add(1) == plan.entries.len();
    if accum >= target || is_last {
      let next_start = idx.saturating_add(1);
      slices.push(build_slice_span(
        plan,
        slices.len(),
        (entry_start, next_start),
        src_acc.src_bytes,
      ));
      entry_start = next_start;
      accum = 0;
      src_acc = SliceSrcAccum::default();
    }
  }
  slices
}

/// Merges a slice's offset-sorted entries into coalesced `[start, end)` source pack ranges,
/// bridging gaps `< PIECE_BYTES` (avoiding duplicate block verification) while skipping holes
/// `>= PIECE_BYTES` (excluded blobs).
pub(crate) fn merge_slice_src_ranges(
  entries: &[PlannedPartialEntry],
  max_range_bytes: u64,
) -> Vec<(u64, u64)> {
  let gap_bridge = to_u64(PIECE_BYTES);
  let range_cap = max_range_bytes.max(gap_bridge);
  let mut ranges: Vec<(u64, u64)> = Vec::new();
  for entry in entries {
    let start = entry.src_offset;
    let end = start.saturating_add(u64::from(entry.src_raw_len));
    if let Some(last) = ranges.last_mut()
      && start <= last.1.saturating_add(gap_bridge)
      && end.saturating_sub(last.0) <= range_cap
    {
      last.1 = last.1.max(end);
    } else {
      ranges.push((start, end));
    }
  }
  ranges
}

/// Clips one `VerifiedExtent` to the `PIECE_BYTES`-aligned sub-extent covering
/// `[req_start, req_end)` inside the payload (matching `validate_extent_auth_alignment` exactly).
pub(crate) fn clip_verified_extent(
  extent: &VerifiedExtent,
  req_start: u64,
  req_end: u64,
) -> Option<VerifiedExtent> {
  let ext_start = extent.log_offset.checked_sub(extent.payload_offset)?;
  let ext_end = ext_start.checked_add(to_u64(extent.read_len))?;
  let ov_start = req_start.max(ext_start);
  let ov_end = req_end.min(ext_end);
  if ov_start >= ov_end {
    return None;
  }
  match &extent.auth {
    ExtentAuth::SinglePiece { identity } => Some(VerifiedExtent {
      payload_offset: extent.payload_offset,
      payload_len: extent.payload_len,
      log_offset: extent.log_offset,
      read_len: extent.read_len,
      auth: ExtentAuth::SinglePiece {
        identity: *identity,
      },
      copies: vec![ExtentCopy {
        span_index: 0,
        extent_offset: 0,
        flat_offset: 0,
        len: extent.read_len,
      }],
    }),
    ExtentAuth::KeyedBlocks {
      first_block,
      digests,
    } => {
      let piece = to_u64(PIECE_BYTES).max(1);
      let aligned_start = ov_start.checked_div(piece)?.checked_mul(piece)?;
      let aligned_end = ov_end.div_ceil(piece).checked_mul(piece)?.min(ext_end);
      if aligned_start < ext_start || aligned_end <= aligned_start {
        return None;
      }
      let skip_blocks =
        usize::try_from(aligned_start.checked_sub(ext_start)?.checked_div(piece)?).ok()?;
      let read_len = usize::try_from(aligned_end.checked_sub(aligned_start)?).ok()?;
      let take_blocks = read_len.div_ceil(PIECE_BYTES);
      let sub_digests = digests
        .get(skip_blocks..skip_blocks.checked_add(take_blocks)?)?
        .to_vec();
      let new_first_block = first_block.checked_add(to_u64(skip_blocks))?;
      let new_log_offset = extent.payload_offset.checked_add(aligned_start)?;
      Some(VerifiedExtent {
        payload_offset: extent.payload_offset,
        payload_len: extent.payload_len,
        log_offset: new_log_offset,
        read_len,
        auth: ExtentAuth::KeyedBlocks {
          first_block: new_first_block,
          digests: sub_digests,
        },
        copies: vec![ExtentCopy {
          span_index: 0,
          extent_offset: 0,
          flat_offset: 0,
          len: read_len,
        }],
      })
    }
  }
}

/// Payload-relative half-open byte span `[start, end)` of one [`VerifiedExtent`].
#[inline]
fn extent_payload_span(extent: &VerifiedExtent) -> Option<(u64, u64)> {
  let start = extent.log_offset.checked_sub(extent.payload_offset)?;
  let end = start.checked_add(to_u64(extent.read_len))?;
  Some((start, end))
}

/// Appends `clipped` onto `out`, skipping or trimming any leading blocks already covered by
/// `out.last()`.
fn push_deduped_clipped(out: &mut Vec<VerifiedExtent>, mut clipped: VerifiedExtent) -> Option<()> {
  if let Some(prev) = out.last() {
    let (_, prev_end) = extent_payload_span(prev)?;
    let (clip_start, clip_end) = extent_payload_span(&clipped)?;
    if clip_end <= prev_end {
      return Some(());
    }
    if clip_start < prev_end {
      clipped = clip_verified_extent(&clipped, prev_end, clip_end)?;
    }
  }
  out.push(clipped);
  Some(())
}

/// Advances `ext_idx` past sorted `wave_extents` ending at or before `eff_start` and clips every
/// overlapping extent for `[eff_start, req_end)`, accumulating visited extent count into `steps`.
fn clip_sorted_range(
  wave_extents: &[VerifiedExtent],
  ext_idx: &mut usize,
  (eff_start, req_end): (u64, u64),
  out: &mut Vec<VerifiedExtent>,
  steps: &mut usize,
) -> Option<()> {
  while let Some(extent) = wave_extents.get(*ext_idx) {
    let (_, ext_end) = extent_payload_span(extent)?;
    if ext_end > eff_start {
      break;
    }
    *ext_idx = ext_idx.saturating_add(1);
    *steps = steps.saturating_add(1);
  }
  let mut scan = *ext_idx;
  while let Some(extent) = wave_extents.get(scan) {
    let (ext_start, ext_end) = extent_payload_span(extent)?;
    if ext_start >= req_end {
      break;
    }
    *steps = steps.saturating_add(1);
    if let Some(clipped) = clip_verified_extent(extent, eff_start, req_end) {
      push_deduped_clipped(out, clipped)?;
    }
    scan = scan.saturating_add(1);
    if ext_end <= req_end {
      *ext_idx = scan;
    }
  }
  Some(())
}

/// Single-pass `O(N + M)` sorted two-pointer merge returning `(clipped_extents, visited_steps)`.
fn clip_extents_for_ranges_counted(
  wave_extents: &[VerifiedExtent],
  ranges: &[(u64, u64)],
) -> Option<(Vec<VerifiedExtent>, usize)> {
  let mut out: Vec<VerifiedExtent> = Vec::new();
  let mut ext_idx = 0_usize;
  let mut steps = 0_usize;
  for &(req_start, req_end) in ranges {
    if req_start >= req_end {
      continue;
    }
    let prev_end = match out.last() {
      Some(prev) => extent_payload_span(prev)?.1,
      None => 0_u64,
    };
    let eff_start = req_start.max(prev_end);
    if eff_start < req_end {
      clip_sorted_range(
        wave_extents,
        &mut ext_idx,
        (eff_start, req_end),
        &mut out,
        &mut steps,
      )?;
    }
  }
  Some((out, steps))
}

/// Collects clipped, deduplicated, strictly ascending `VerifiedExtent`s covering all ascending
/// `ranges` from ascending `wave_extents` in a single `O(N + M)` merge pass.
pub(crate) fn clip_extents_for_ranges(
  wave_extents: &[VerifiedExtent],
  ranges: &[(u64, u64)],
) -> Option<Vec<VerifiedExtent>> {
  clip_extents_for_ranges_counted(wave_extents, ranges).map(|(out, _)| out)
}

/// Computes worst-case worker scratch bytes (`max_extent_read_len + max_boundary_entry_len`) for
/// one slice so `ShardBudget` is pre-charged before worker allocations.
fn measure_slice_scratch_bytes(entries: &[PlannedPartialEntry], extents: &[VerifiedExtent]) -> u64 {
  let max_ext = extents.iter().map(|ext| ext.read_len).max().unwrap_or(0);
  let mut max_boundary = 0_u64;
  let mut ext_idx = 0_usize;
  for entry in entries {
    let start = entry.src_offset;
    let end = start.saturating_add(u64::from(entry.src_raw_len));
    while let Some(ext) = extents.get(ext_idx) {
      let ext_end = ext
        .log_offset
        .saturating_sub(ext.payload_offset)
        .saturating_add(to_u64(ext.read_len));
      if ext_end > start {
        break;
      }
      ext_idx = ext_idx.saturating_add(1);
    }
    if let Some(ext) = extents.get(ext_idx) {
      let ext_end = ext
        .log_offset
        .saturating_sub(ext.payload_offset)
        .saturating_add(to_u64(ext.read_len));
      if end > ext_end {
        max_boundary = max_boundary.max(u64::from(entry.src_raw_len));
      }
    }
  }
  to_u64(max_ext).saturating_add(max_boundary)
}

/// Typed refusal returned by one slice worker distinguishing pre-emit `REF_DELTA` fallback from
/// cryptographic / CRC32 corruption or cancellation.
#[derive(Debug)]
pub(crate) enum SliceAssembleError {
  /// Encountered an internal `REF_DELTA` or non-canonical varint length -> fall back to `loose()`.
  RefDeltaOrLengthDrift,
  /// Keyed BLAKE3, CRC32, entry header, or bounds corruption.
  Corrupt,
  /// Transient store I/O, OOM, or helper cancellation.
  Unavailable,
}

/// Streaming cursor over a slice's ascending verified extents reusing one `cur_buf` allocation.
struct ExtentWindowReader<'a, R: ExtentRead> {
  reader: &'a R,
  seal: &'a [u8; slates_store::log::SEAL_BYTES],
  durable_end: u64,
  extents: &'a [VerifiedExtent],
  next_idx: usize,
  cur_start: u64,
  cur_end: u64,
  cur_buf: Vec<u8>,
  boundary_buf: Vec<u8>,
}

impl<'a, R: ExtentRead> ExtentWindowReader<'a, R> {
  fn new(
    reader: &'a R,
    seal: &'a [u8; slates_store::log::SEAL_BYTES],
    durable_end: u64,
    extents: &'a [VerifiedExtent],
  ) -> Self {
    Self {
      reader,
      seal,
      durable_end,
      extents,
      next_idx: 0,
      cur_start: 0,
      cur_end: 0,
      cur_buf: Vec::new(),
      boundary_buf: Vec::new(),
    }
  }

  /// Advances `cur_buf` to the next extent and verifies every `PIECE_BYTES` block via keyed BLAKE3.
  fn load_next_extent(
    &mut self,
    is_cancelled: &impl Fn() -> bool,
  ) -> Result<(), SliceAssembleError> {
    if is_cancelled() {
      return Err(SliceAssembleError::Unavailable);
    }
    let extent = self
      .extents
      .get(self.next_idx)
      .ok_or(SliceAssembleError::Corrupt)?;
    self.next_idx = self.next_idx.saturating_add(1);
    let raw_start = extent
      .log_offset
      .checked_sub(extent.payload_offset)
      .ok_or(SliceAssembleError::Corrupt)?;
    let raw_end = raw_start
      .checked_add(to_u64(extent.read_len))
      .ok_or(SliceAssembleError::Corrupt)?;
    self.cur_buf.clear();
    self
      .cur_buf
      .try_reserve(extent.read_len)
      .map_err(|_| SliceAssembleError::Unavailable)?;
    self.cur_buf.resize(extent.read_len, 0);
    read_and_verify_extent(
      self.reader,
      self.seal,
      self.durable_end,
      extent,
      &mut self.cur_buf,
      None,
    )
    .map_err(|err| match map_store_err_to_slab(err) {
      DirectPackSlabError::Corrupt => SliceAssembleError::Corrupt,
      DirectPackSlabError::Unavailable => SliceAssembleError::Unavailable,
    })?;
    self.cur_start = raw_start;
    self.cur_end = raw_end;
    Ok(())
  }

  /// Returns exact verified raw entry bytes for `[start, start + len)` without copying on the
  /// common intra-extent path, assembling across boundaries in `boundary_buf` only when needed.
  fn read_entry(
    &mut self,
    start: u64,
    len: usize,
    is_cancelled: &impl Fn() -> bool,
  ) -> Result<&[u8], SliceAssembleError> {
    let end = start
      .checked_add(to_u64(len))
      .ok_or(SliceAssembleError::Corrupt)?;
    while self.cur_end <= start {
      self.load_next_extent(is_cancelled)?;
    }
    if start < self.cur_start {
      return Err(SliceAssembleError::Corrupt);
    }
    if end <= self.cur_end {
      let rel = usize::try_from(start.saturating_sub(self.cur_start))
        .map_err(|_| SliceAssembleError::Corrupt)?;
      return self
        .cur_buf
        .get(rel..rel.saturating_add(len))
        .ok_or(SliceAssembleError::Corrupt);
    }
    self.assemble_spanning_entry(start, len, is_cancelled)
  }

  fn assemble_spanning_entry(
    &mut self,
    start: u64,
    len: usize,
    is_cancelled: &impl Fn() -> bool,
  ) -> Result<&[u8], SliceAssembleError> {
    self.boundary_buf.clear();
    self
      .boundary_buf
      .try_reserve(len)
      .map_err(|_| SliceAssembleError::Unavailable)?;
    let mut cursor = start;
    let mut left = len;
    while left > 0 {
      if cursor >= self.cur_end {
        self.load_next_extent(is_cancelled)?;
      }
      if cursor < self.cur_start {
        return Err(SliceAssembleError::Corrupt);
      }
      let rel = usize::try_from(cursor.saturating_sub(self.cur_start))
        .map_err(|_| SliceAssembleError::Corrupt)?;
      let avail = self.cur_buf.len().saturating_sub(rel);
      let take = left.min(avail);
      let chunk = self
        .cur_buf
        .get(rel..rel.saturating_add(take))
        .ok_or(SliceAssembleError::Corrupt)?;
      self.boundary_buf.extend_from_slice(chunk);
      cursor = cursor.saturating_add(to_u64(take));
      left = left.saturating_sub(take);
    }
    Ok(self.boundary_buf.as_slice())
  }
}

/// Verifies `entry_bytes` CRC32 and emits either a verbatim whole entry or a rewritten `OFS_DELTA`
/// entry straight into `out`.
pub(crate) fn verify_and_emit_entry(
  entry: PlannedPartialEntry,
  entry_bytes: &[u8],
  format: ObjectFormat,
  out: &mut Vec<u8>,
) -> Result<(), SliceAssembleError> {
  if entry_crc32(entry_bytes) != entry.crc32 {
    return Err(SliceAssembleError::Corrupt);
  }
  if !entry.is_ofs_delta() {
    let &first = entry_bytes.first().ok_or(SliceAssembleError::Corrupt)?;
    let kind_code = first.checked_shr(FIRST_TYPE_SHIFT).unwrap_or(0) & FIRST_TYPE_MASK;
    if kind_code != entry.kind
      || entry_bytes.len() != usize::try_from(entry.dst_raw_len).unwrap_or(0)
    {
      return Err(SliceAssembleError::Corrupt);
    }
    out.extend_from_slice(entry_bytes);
    return Ok(());
  }
  rewrite_ofs_delta_entry(entry, entry_bytes, format, out)
}

/// Verifies one delta entry's on-disk header bytes against its planned `OFS_DELTA` coordinates:
/// - Rejects `REF_DELTA` (type 7) or non-canonical varint header lengths with
///   [`SliceAssembleError::RefDeltaOrLengthDrift`] (triggering pre-emit fallback to `loose()`).
/// - Rejects `Whole` entries, wrong `OFS_DELTA` base offset, or unparseable headers with
///   [`SliceAssembleError::Corrupt`].
pub(crate) fn verify_delta_entry_header(
  entry: PlannedPartialEntry,
  header_bytes: &[u8],
  format: ObjectFormat,
) -> Result<(Header, usize), SliceAssembleError> {
  let mut unlimited = Admission::new(u64::MAX);
  let (header, src_hdr_len) = entry::read(header_bytes, entry.src_offset, format, &mut unlimited)
    .map_err(|_| SliceAssembleError::Corrupt)?
    .ok_or(SliceAssembleError::Corrupt)?;
  match header.representation {
    Representation::OfsDelta { base } => {
      if base != entry.src_base_offset {
        return Err(SliceAssembleError::Corrupt);
      }
    }
    Representation::RefDelta { .. } => {
      return Err(SliceAssembleError::RefDeltaOrLengthDrift);
    }
    Representation::Whole(_) => {
      return Err(SliceAssembleError::Corrupt);
    }
  }
  let canonical_len =
    entry::written_len(header, entry.src_offset).map_err(|_| SliceAssembleError::Corrupt)?;
  let src_hdr_u64 = to_u64(src_hdr_len);
  if src_hdr_u64 != canonical_len || src_hdr_u64 > u64::from(entry.src_raw_len) {
    return Err(SliceAssembleError::RefDeltaOrLengthDrift);
  }
  Ok((header, src_hdr_len))
}

/// Parses an `OFS_DELTA` header, rejects `REF_DELTA` or header-length drift cleanly for pre-emit
/// fallback, writes the rewritten `OFS_DELTA` header, and copies the compressed payload verbatim.
fn rewrite_ofs_delta_entry(
  entry: PlannedPartialEntry,
  entry_bytes: &[u8],
  format: ObjectFormat,
  out: &mut Vec<u8>,
) -> Result<(), SliceAssembleError> {
  let (header, src_hdr_len) = verify_delta_entry_header(entry, entry_bytes, format)?;
  let dst_base = entry
    .out_offset
    .checked_sub(entry.dst_ofs_dist)
    .ok_or(SliceAssembleError::Corrupt)?;
  let rewritten = Header {
    representation: Representation::OfsDelta { base: dst_base },
    size: header.size,
  };
  let before = out.len();
  entry::write(rewritten, entry.out_offset, out).map_err(|_| SliceAssembleError::Corrupt)?;
  let payload = entry_bytes
    .get(src_hdr_len..)
    .ok_or(SliceAssembleError::Corrupt)?;
  out.extend_from_slice(payload);
  let written = out.len().saturating_sub(before);
  let expected = usize::try_from(entry.dst_raw_len).map_err(|_| SliceAssembleError::Corrupt)?;
  if written != expected {
    return Err(SliceAssembleError::RefDeltaOrLengthDrift);
  }
  Ok(())
}

/// Pure testable slice assembler over any [`ExtentRead`] (production `ImmutableLogReader` or
/// in-memory `SimFile` oracle), returning raw assembled bytes for `span` (including the 12-byte
/// pack header on slice 0, excluding the final pack checksum trailer written on the shard).
pub(crate) fn assemble_slice_raw_from_extents<R: ExtentRead>(
  reader: &R,
  (seal, durable_end): (&[u8; slates_store::log::SEAL_BYTES], u64),
  extents: &[VerifiedExtent],
  entries: &[PlannedPartialEntry],
  (span, object_count, format): (PartialSliceSpan, u32, ObjectFormat),
  is_cancelled: &impl Fn() -> bool,
) -> Result<Vec<u8>, SliceAssembleError> {
  let trailer_len = if span.include_trailer {
    u64::try_from(format.raw_len()).map_err(|_| SliceAssembleError::Corrupt)?
  } else {
    0_u64
  };
  let raw_data_len = usize::try_from(
    span
      .out_end
      .checked_sub(span.out_start)
      .and_then(|v| v.checked_sub(trailer_len))
      .ok_or(SliceAssembleError::Corrupt)?,
  )
  .map_err(|_| SliceAssembleError::Corrupt)?;
  let mut out = Vec::new();
  out
    .try_reserve_exact(raw_data_len)
    .map_err(|_| SliceAssembleError::Unavailable)?;
  if span.include_header {
    write_pack_header(object_count, &mut out);
  }
  let mut cursor = ExtentWindowReader::new(reader, seal, durable_end, extents);
  for &entry in entries {
    if is_cancelled() {
      return Err(SliceAssembleError::Unavailable);
    }
    let raw_len = usize::try_from(entry.src_raw_len).map_err(|_| SliceAssembleError::Corrupt)?;
    let bytes = cursor.read_entry(entry.src_offset, raw_len, is_cancelled)?;
    verify_and_emit_entry(entry, bytes, format, &mut out)?;
  }
  if out.len() != raw_data_len {
    return Err(SliceAssembleError::Corrupt);
  }
  Ok(out)
}

/// Assembles one slice directly into a pre-sized right-aligned wire slab ready for zero-copy
/// `Hasher::pack_checksum` + `frame_extent_in_place` on the shard thread.
fn assemble_slice_into_wire_slab<R: ExtentRead>(
  reader: &R,
  (seal, durable_end): (&[u8; slates_store::log::SEAL_BYTES], u64),
  extents: &[VerifiedExtent],
  entries: &[PlannedPartialEntry],
  spec: &PartialSliceWireSpec,
  is_cancelled: &impl Fn() -> bool,
) -> Result<AssembledSliceWire, SliceAssembleError> {
  let slice_raw_len = usize::try_from(
    spec
      .span
      .out_end
      .checked_sub(spec.span.out_start)
      .ok_or(SliceAssembleError::Corrupt)?,
  )
  .map_err(|_| SliceAssembleError::Corrupt)?;
  let extent_wire_len = framed_range_wire_len(
    (spec.span.out_start, spec.span.out_end, spec.output_pack_len),
    spec.band_packet_cap,
  )
  .ok_or(SliceAssembleError::Corrupt)?;
  let header_slack = extent_header_slack(
    (spec.span.out_start, spec.span.out_end),
    spec.band_packet_cap,
  )
  .map_err(|_| SliceAssembleError::Corrupt)?;
  let head_len = spec.head.len();
  let total_wire = head_len
    .checked_add(extent_wire_len)
    .ok_or(SliceAssembleError::Corrupt)?;
  let raw_pos = head_len
    .checked_add(header_slack)
    .ok_or(SliceAssembleError::Corrupt)?;
  let mut wire = Vec::new();
  wire
    .try_reserve_exact(total_wire)
    .map_err(|_| SliceAssembleError::Unavailable)?;
  wire.extend_from_slice(&spec.head);
  wire.resize(raw_pos, 0);
  if spec.span.include_header {
    write_pack_header(spec.object_count, &mut wire);
  }
  let mut cursor = ExtentWindowReader::new(reader, seal, durable_end, extents);
  for &entry in entries {
    if is_cancelled() {
      return Err(SliceAssembleError::Unavailable);
    }
    let raw_len = usize::try_from(entry.src_raw_len).map_err(|_| SliceAssembleError::Corrupt)?;
    let bytes = cursor.read_entry(entry.src_offset, raw_len, is_cancelled)?;
    verify_and_emit_entry(entry, bytes, spec.format, &mut wire)?;
  }
  let trailer_len = if spec.span.include_trailer {
    spec.format.raw_len()
  } else {
    0
  };
  let raw_data_len = wire
    .len()
    .checked_sub(raw_pos)
    .ok_or(SliceAssembleError::Corrupt)?;
  if raw_data_len.checked_add(trailer_len) != Some(slice_raw_len) {
    return Err(SliceAssembleError::Corrupt);
  }
  if wire.len() > total_wire {
    return Err(SliceAssembleError::Corrupt);
  }
  wire.resize(total_wire, 0);
  Ok(AssembledSliceWire {
    wire,
    head_len,
    raw_pos,
    raw_data_len,
    slice_raw_len,
  })
}

/// Wire layout parameters carried into one [`PartialSliceTask`].
struct PartialSliceWireSpec {
  span: PartialSliceSpan,
  object_count: u32,
  output_pack_len: u64,
  format: ObjectFormat,
  band_packet_cap: Option<core::num::NonZeroUsize>,
  head: Vec<u8>,
}

/// Unframed wire slab returned from one `BulkPool` slice worker ready for ordered checksum +
/// in-place sideband framing on the shard thread.
struct AssembledSliceWire {
  wire: Vec<u8>,
  head_len: usize,
  raw_pos: usize,
  raw_data_len: usize,
  slice_raw_len: usize,
}

/// One `BulkPool` worker task assembling a contiguous slice of kept partial-clone entries.
///
/// Field drop order is load-bearing: `parked_reader` closes its OS FD and releases its `FdPermit`
/// strictly before `cancel` decrements `in_flight`.
struct PartialSliceTask {
  wave_pos: usize,
  entries: Vec<PlannedPartialEntry>,
  extents: Vec<VerifiedExtent>,
  spec: PartialSliceWireSpec,
  seal: [u8; slates_store::log::SEAL_BYTES],
  durable_end: u64,
  return_reader: bool,
  parked_reader: ParkedReader,
  cancel: HelperCancelGuard,
}

/// Result returned from one [`PartialSliceTask`] to the shard coordinator.
///
/// Field drop order is load-bearing: `returned_reader` and `output` drop before `_cancel`.
struct PartialSliceResult {
  wave_pos: usize,
  returned_reader: Option<ParkedReader>,
  output: Result<AssembledSliceWire, SliceAssembleError>,
  _cancel: HelperCancelGuard,
}

/// `BulkPool` worker entrypoint for [`PartialSliceTask`].
fn run_partial_slice_task(task: PartialSliceTask) -> PartialSliceResult {
  let wave_pos = task.wave_pos;
  let cancel_ref = &task.cancel;
  let output = assemble_slice_into_wire_slab(
    &task.parked_reader.reader,
    (&task.seal, task.durable_end),
    &task.extents,
    &task.entries,
    &task.spec,
    &|| cancel_ref.is_cancelled(),
  );
  let PartialSliceTask {
    entries,
    extents,
    spec,
    return_reader,
    parked_reader,
    cancel,
    ..
  } = task;
  drop(entries);
  drop(extents);
  drop(spec);
  let returned_reader = if return_reader {
    Some(parked_reader)
  } else {
    drop(parked_reader);
    None
  };
  match output {
    Ok(assembled) if !cancel.is_cancelled() => PartialSliceResult {
      wave_pos,
      returned_reader,
      output: Ok(assembled),
      _cancel: cancel,
    },
    Ok(assembled) => {
      drop(assembled);
      PartialSliceResult {
        wave_pos,
        returned_reader,
        output: Err(SliceAssembleError::Unavailable),
        _cancel: cancel,
      }
    }
    Err(err) => PartialSliceResult {
      wave_pos,
      returned_reader,
      output: Err(err),
      _cancel: cancel,
    },
  }
}

/// Coalesces `[src_offset, src_offset + min(src_raw_len, longest_header))` spans for unverified
/// Wave 2+ delta entries, bridging gaps `<= PIECE_BYTES` up to one `PIECE_BYTES` extent so header
/// verification reads only the blocks carrying delta headers.
fn merge_delta_header_ranges(
  deltas: &[PlannedPartialEntry],
  format: ObjectFormat,
) -> Vec<(u64, u64)> {
  let max_hdr = to_u64(entry::longest_header(format));
  let gap_bridge = to_u64(PIECE_BYTES);
  let mut ranges: Vec<(u64, u64)> = Vec::new();
  for entry in deltas {
    let hdr_len = u64::from(entry.src_raw_len).min(max_hdr).max(1);
    let start = entry.src_offset;
    let end = start.saturating_add(hdr_len);
    if let Some(last) = ranges.last_mut()
      && start <= last.1.saturating_add(gap_bridge)
      && end.saturating_sub(last.0) <= gap_bridge
    {
      last.1 = last.1.max(end);
    } else {
      ranges.push((start, end));
    }
  }
  ranges
}

/// Splits `deltas` into contiguous batches whose coalesced header `Place` bytes stay strictly
/// `<= MAX_PLAN_SEGMENT_BYTES`.
fn split_delta_verify_batches(
  deltas: &[PlannedPartialEntry],
  format: ObjectFormat,
) -> Vec<&[PlannedPartialEntry]> {
  if deltas.is_empty() {
    return Vec::new();
  }
  let max_hdr = to_u64(entry::longest_header(format));
  let gap_bridge = to_u64(PIECE_BYTES);
  let mut batches = Vec::new();
  let mut batch_start = 0_usize;
  let mut cur_bytes = 0_u64;
  let mut prev_end = 0_u64;
  for (idx, entry) in deltas.iter().enumerate() {
    let hdr_len = u64::from(entry.src_raw_len).min(max_hdr).max(1);
    let end = entry.src_offset.saturating_add(hdr_len);
    let added = if idx > batch_start && entry.src_offset <= prev_end.saturating_add(gap_bridge) {
      end.saturating_sub(prev_end)
    } else {
      hdr_len
    };
    if idx > batch_start && cur_bytes.saturating_add(added) > MAX_PLAN_SEGMENT_BYTES {
      if let Some(slice) = deltas.get(batch_start..idx) {
        batches.push(slice);
      }
      batch_start = idx;
      cur_bytes = hdr_len;
      prev_end = end;
    } else {
      cur_bytes = cur_bytes.saturating_add(added);
      prev_end = prev_end.max(end);
    }
  }
  if let Some(tail) = deltas.get(batch_start..)
    && !tail.is_empty()
  {
    batches.push(tail);
  }
  batches
}

/// Verifies every delta header in `deltas` against `extents` via keyed BLAKE3 extent reads.
fn verify_delta_chunk_from_extents<R: ExtentRead>(
  reader: &R,
  (seal, durable_end): (&[u8; slates_store::log::SEAL_BYTES], u64),
  extents: &[VerifiedExtent],
  deltas: &[PlannedPartialEntry],
  format: ObjectFormat,
  is_cancelled: &impl Fn() -> bool,
) -> Result<(), SliceAssembleError> {
  let max_hdr = entry::longest_header(format);
  let mut cursor = ExtentWindowReader::new(reader, seal, durable_end, extents);
  for &entry in deltas {
    if is_cancelled() {
      return Err(SliceAssembleError::Unavailable);
    }
    let raw_len = usize::try_from(entry.src_raw_len).map_err(|_| SliceAssembleError::Corrupt)?;
    let read_len = raw_len.min(max_hdr).max(1);
    let hdr_bytes = cursor.read_entry(entry.src_offset, read_len, is_cancelled)?;
    let _ = verify_delta_entry_header(entry, hdr_bytes, format)?;
  }
  Ok(())
}

/// One `BulkPool` helper task verifying on-disk delta headers for a Wave 2+ chunk before
/// `Content-Length` is latched.
///
/// Field drop order is load-bearing: `parked_reader` drops before `cancel` decrements `in_flight`.
struct DeltaVerifyTask {
  deltas: Vec<PlannedPartialEntry>,
  extents: Vec<VerifiedExtent>,
  format: ObjectFormat,
  seal: [u8; slates_store::log::SEAL_BYTES],
  durable_end: u64,
  return_reader: bool,
  parked_reader: ParkedReader,
  cancel: HelperCancelGuard,
}

/// Result returned from one [`DeltaVerifyTask`] to the shard coordinator.
///
/// Field drop order is load-bearing: `returned_reader` drops before `_cancel`.
struct DeltaVerifyResult {
  returned_reader: Option<ParkedReader>,
  outcome: Result<(), SliceAssembleError>,
  _cancel: HelperCancelGuard,
}

/// `BulkPool` worker entrypoint for [`DeltaVerifyTask`].
fn run_delta_verify_task(task: DeltaVerifyTask) -> DeltaVerifyResult {
  let cancel_ref = &task.cancel;
  let outcome = verify_delta_chunk_from_extents(
    &task.parked_reader.reader,
    (&task.seal, task.durable_end),
    &task.extents,
    &task.deltas,
    task.format,
    &|| cancel_ref.is_cancelled(),
  );
  let DeltaVerifyTask {
    deltas,
    extents,
    return_reader,
    parked_reader,
    cancel,
    ..
  } = task;
  drop(deltas);
  drop(extents);
  let returned_reader = if return_reader {
    Some(parked_reader)
  } else {
    drop(parked_reader);
    None
  };
  let final_outcome = match outcome {
    Ok(()) if !cancel.is_cancelled() => Ok(()),
    Ok(()) => Err(SliceAssembleError::Unavailable),
    Err(err) => Err(err),
  };
  DeltaVerifyResult {
    returned_reader,
    outcome: final_outcome,
    _cancel: cancel,
  }
}

/// Bounded `plan_verified_spans` RPC honoring `read_patience_ns()` and `TEST_UNANSWERED`, mapping
/// pre-emit `StoreError::Sizing` refusals to [`DirectStepError::FallbackPreEmit`].
async fn plan_partial_wave_spans(
  disk: &StoreHandle,
  places: Vec<Place>,
  max_bytes: u64,
  max_extent_bytes: usize,
  emitted_any: bool,
) -> Result<VerifiedReadPlan, DirectStepError> {
  let query = async {
    #[cfg(test)]
    if crate::vcs_store::read_through::TEST_UNANSWERED.with(core::cell::Cell::get) {
      core::future::pending::<()>().await;
    }
    disk
      .plan_verified_spans(places, max_bytes, max_extent_bytes)
      .await
  };
  match slates_rt::futures::within(crate::vcs_store::read_through::read_patience_ns(), query).await
  {
    Ok(Some(Ok(plan))) => Ok(plan),
    Ok(Some(Err(OwnerError::Store(StoreError::Log(slates_store::log::LogError::Corrupt(_)))))) => {
      let _ = crate::state::with_state_counted(|state| state.count(RESIDENT_REFUSED, 1));
      Err(DirectStepError::Terminal(DirectPackSlabError::Corrupt))
    }
    Ok(Some(Err(OwnerError::Store(StoreError::Sizing(_))))) if !emitted_any => {
      Err(DirectStepError::FallbackPreEmit)
    }
    Ok(Some(Err(_))) | Err(_) => {
      let _ = crate::state::with_state_counted(|state| state.count(RESIDENT_REFUSED, 1));
      Err(DirectStepError::Terminal(DirectPackSlabError::Unavailable))
    }
    Ok(None) => {
      let _ = crate::state::with_state(|state| {
        state.count(crate::vcs_store::read_through::UNANSWERED, 1)
      });
      let _ = crate::state::with_state_counted(|state| state.count(RESIDENT_REFUSED, 1));
      Err(DirectStepError::Terminal(DirectPackSlabError::Unavailable))
    }
  }
}

/// Coalesced source-pack `Place` batch and per-slice `[start, end)` ranges for one parallel wave.
struct WavePlaces {
  per_slice_ranges: Vec<Vec<(u64, u64)>>,
  places: Vec<Place>,
  total_bytes: u64,
}

/// Builds the coalesced `Place` vector and per-slice source ranges for one wave of slices,
/// refusing any wave whose summed source bytes exceed [`MAX_PLAN_SEGMENT_BYTES`] (`< u32::MAX`).
fn build_wave_places(
  plan: &PartialPackPlan,
  wave_slices: &[PartialSliceSpan],
  identity: Identity,
  max_extent_bytes: usize,
) -> Option<WavePlaces> {
  let max_range = to_u64(max_extent_bytes);
  let mut per_slice_ranges = Vec::with_capacity(wave_slices.len());
  let mut places = Vec::new();
  let mut total_bytes = 0_u64;
  for span in wave_slices {
    let entries = plan.entries.get(span.entry_start..span.entry_end)?;
    let ranges = merge_slice_src_ranges(entries, max_range);
    for &(start, end) in &ranges {
      let len = end.checked_sub(start)?;
      total_bytes = total_bytes.checked_add(len)?;
      if total_bytes > MAX_PLAN_SEGMENT_BYTES {
        return None;
      }
      places.push(Place {
        payload: identity,
        offset: start,
        len,
      });
    }
    per_slice_ranges.push(ranges);
  }
  Some(WavePlaces {
    per_slice_ranges,
    places,
    total_bytes,
  })
}

/// Computes exact `(total_peak_bytes, per_slice_wire_bytes)` for all slices in one wave before
/// cloning FDs or dispatching workers.
fn measure_partial_wave_budget(
  plan: &PartialPackPlan,
  wave_slices: &[PartialSliceSpan],
  per_slice_extents: &[Vec<VerifiedExtent>],
  (pending_head_len, band_packet_cap): (usize, Option<core::num::NonZeroUsize>),
) -> Result<(u64, Vec<u64>), DirectStepError> {
  let mut total_peak = 0_u64;
  let mut per_slice_wire = Vec::with_capacity(wave_slices.len());
  for (wave_pos, span) in wave_slices.iter().enumerate() {
    let head_len = if wave_pos == 0 { pending_head_len } else { 0 };
    let framed = framed_range_wire_len(
      (span.out_start, span.out_end, plan.output_pack_len),
      band_packet_cap,
    )
    .ok_or(DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
    let wire_bytes = to_u64(
      head_len
        .checked_add(framed)
        .ok_or(DirectStepError::Terminal(DirectPackSlabError::Corrupt))?,
    );
    let entries = plan
      .entries
      .get(span.entry_start..span.entry_end)
      .ok_or(DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
    let extents = per_slice_extents
      .get(wave_pos)
      .ok_or(DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
    let scratch = measure_slice_scratch_bytes(entries, extents);
    let slice_peak = wire_bytes
      .checked_add(scratch)
      .ok_or(DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
    total_peak = total_peak
      .checked_add(slice_peak)
      .ok_or(DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
    per_slice_wire.push(wire_bytes);
  }
  Ok((total_peak, per_slice_wire))
}

/// Collects all still-unverified delta entries belonging to Wave 2+ `remaining_slices`.
fn collect_unverified_remaining_deltas(
  plan: &PartialPackPlan,
  remaining_slices: &VecDeque<PartialSliceSpan>,
) -> Vec<PlannedPartialEntry> {
  let mut out = Vec::new();
  for span in remaining_slices {
    let Some(entries) = plan.entries.get(span.entry_start..span.entry_end) else {
      continue;
    };
    for &entry in entries {
      if entry.is_ofs_delta() && !entry.delta_verified {
        out.push(entry);
      }
    }
  }
  out
}

/// Builds `Place` list and total byte length for one delta-header verification batch.
fn build_delta_verify_places(
  deltas: &[PlannedPartialEntry],
  identity: Identity,
  format: ObjectFormat,
) -> Option<(Vec<Place>, u64)> {
  let ranges = merge_delta_header_ranges(deltas, format);
  let mut places = Vec::with_capacity(ranges.len());
  let mut total_bytes = 0_u64;
  for (start, end) in ranges {
    let len = end.checked_sub(start)?;
    total_bytes = total_bytes.checked_add(len)?;
    if total_bytes > MAX_PLAN_SEGMENT_BYTES {
      return None;
    }
    places.push(Place {
      payload: identity,
      offset: start,
      len,
    });
  }
  Some((places, total_bytes))
}

/// One balanced worker chunk of unverified delta entries paired with its clipped verified extents.
struct DeltaVerifyChunk {
  deltas: Vec<PlannedPartialEntry>,
  extents: Vec<VerifiedExtent>,
}

/// Partitioned worker chunks and pre-charged scratch byte ceiling for one delta-verify batch.
struct DeltaVerifyBatchPlan {
  chunks: Vec<DeltaVerifyChunk>,
  total_scratch: u64,
}

/// Splits `deltas` across `task_count` balanced chunks, clipping `wave_extents` for each chunk
/// and computing total worst-case scratch bytes.
fn partition_delta_verify_chunks(
  deltas: &[PlannedPartialEntry],
  wave_extents: &[VerifiedExtent],
  task_count: usize,
  format: ObjectFormat,
) -> Option<DeltaVerifyBatchPlan> {
  let per_task = deltas.len().div_ceil(task_count.max(1)).max(1);
  let max_hdr = to_u64(entry::longest_header(format));
  let mut chunks = Vec::with_capacity(task_count);
  let mut total_scratch = 0_u64;
  for slice in deltas.chunks(per_task) {
    let ranges = merge_delta_header_ranges(slice, format);
    let clipped = clip_extents_for_ranges(wave_extents, &ranges)?;
    let max_ext = clipped.iter().map(|ext| ext.read_len).max().unwrap_or(0);
    let scratch = to_u64(max_ext).saturating_add(max_hdr);
    total_scratch = total_scratch.checked_add(scratch)?;
    chunks.push(DeltaVerifyChunk {
      deltas: slice.to_vec(),
      extents: clipped,
    });
  }
  Some(DeltaVerifyBatchPlan {
    chunks,
    total_scratch,
  })
}

/// 13-core parallel verified partial-clone streamer coordinating `BulkPool` slice assembly,
/// deterministic `Hasher::pack_checksum`, and exact `Content-Length` in-place sideband framing.
///
/// Field drop order is load-bearing: `ready_slabs`, `remaining_slices`, `plan`, and `reader` drop
/// strictly before `plan_budget`, and `Drop` drains settled cancelled batches.
pub(crate) struct PartialPackParallel {
  disk: StoreHandle,
  table_key: PackTableKey,
  identity: Identity,
  format: ObjectFormat,
  whole_repo_filtered: bool,
  band_packet_cap: Option<core::num::NonZeroUsize>,
  pending_head: Vec<u8>,
  max_extent_bytes: usize,
  plan: PartialPackPlan,
  remaining_slices: VecDeque<PartialSliceSpan>,
  hasher: Option<Hasher>,
  reader: Option<ParkedReader>,
  ready_slabs: VecDeque<ReadyWireSlab>,
  plan_budget: ShardBudgetGuard,
  emitted_any: bool,
}

impl Drop for PartialPackParallel {
  fn drop(&mut self) {
    self.ready_slabs.clear();
    self.remaining_slices.clear();
    self.plan.entries.clear();
    self.plan.entries.shrink_to_fit();
    self.reader = None;
    self.plan_budget = ShardBudgetGuard::empty();
    reclaim_settled_cancellations();
  }
}

impl PartialPackParallel {
  /// Exact total raw byte length of the emitted partial packfile (`Content-Length` source).
  #[inline]
  pub(crate) const fn output_pack_len(&self) -> u64 {
    self.plan.output_pack_len
  }

  /// Whether any assembled or pending slices remain to emit.
  #[inline]
  fn has_more(&self) -> bool {
    !self.ready_slabs.is_empty() || !self.remaining_slices.is_empty()
  }

  /// Plans, verifies, checksums, and frames Wave 1 AND verifies every unverified Wave 2+ delta
  /// header before HTTP headers commit (`Content-Length` latch).
  ///
  /// Returns `Ok(())` only once Wave 1 is ready in `self.ready_slabs` AND every delta entry across
  /// all remaining waves is proven to be a canonical `OFS_DELTA` (never `REF_DELTA` or
  /// non-canonical header length); otherwise drops Wave 1 slabs and returns `Err(FallbackPreEmit)`
  /// or `Err(Terminal(_))`.
  pub(super) async fn prepare_first_wave(&mut self) -> Result<(), DirectStepError> {
    self.execute_next_wave().await?;
    if let Err(err) = self.verify_remaining_delta_headers().await {
      self.ready_slabs.clear();
      return Err(err);
    }
    Ok(())
  }

  /// Verifies all unverified Wave 2+ delta entry headers via keyed BLAKE3 extent reads before
  /// `Content-Length` latches, caching verified offsets on [`PackOrderTable`] so repeat clones
  /// pay zero verification overhead.
  async fn verify_remaining_delta_headers(&mut self) -> Result<(), DirectStepError> {
    if self.remaining_slices.is_empty()
      || with_cached_table_uncounted(self.table_key, PackOrderTable::all_deltas_verified)
        .unwrap_or(false)
    {
      return Ok(());
    }
    let unverified = collect_unverified_remaining_deltas(&self.plan, &self.remaining_slices);
    if unverified.is_empty() {
      return Ok(());
    }
    for batch in split_delta_verify_batches(&unverified, self.format) {
      self.verify_delta_batch(batch).await?;
    }
    let verified_offsets: Vec<u64> = unverified.iter().map(|entry| entry.src_offset).collect();
    mark_deltas_verified(self.table_key, &verified_offsets);
    Ok(())
  }

  /// Plans and runs one `<= MAX_PLAN_SEGMENT_BYTES` parallel `BulkPool` delta-header verification
  /// batch, reusing and preserving `self.reader` across waves.
  async fn verify_delta_batch(
    &mut self,
    deltas: &[PlannedPartialEntry],
  ) -> Result<(), DirectStepError> {
    let (places, total_bytes) = build_delta_verify_places(deltas, self.identity, self.format)
      .ok_or(DirectStepError::FallbackPreEmit)?;
    let verified_plan =
      plan_partial_wave_spans(&self.disk, places, total_bytes, PIECE_BYTES, false).await?;
    if verified_plan.extents.is_empty() || !verified_plan.inline.is_empty() {
      return Err(DirectStepError::FallbackPreEmit);
    }
    let workers = crate::bulk_pool::worker_count().max(1);
    let admittable = crate::state::with_state(|state| state.store.budget.admittable()).unwrap_or(0);
    let per_worker_est = to_u64(PIECE_BYTES)
      .saturating_add(to_u64(entry::longest_header(self.format)))
      .saturating_mul(to_u64(crate::bulk_pool::INBOX_SLOTS))
      .max(1);
    let budget_workers = usize::try_from(admittable.checked_div(per_worker_est).unwrap_or(1))
      .unwrap_or(workers)
      .max(1);
    let desired_tasks = workers.min(budget_workers).min(deltas.len()).max(1);
    let fd_ceiling = direct_fd_ceiling(crate::bulk_pool::worker_count());
    let mut permits = FdPermitBatch::try_acquire_up_to(desired_tasks.saturating_sub(1), fd_ceiling);
    let task_count = permits.count().saturating_add(1).min(desired_tasks).max(1);
    let batch_plan =
      partition_delta_verify_chunks(deltas, &verified_plan.extents, task_count, self.format)
        .ok_or(DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
    let verify_budget = acquire_direct_budget(batch_plan.total_scratch, false).await?;
    let base_reader = self
      .take_or_adopt_reader(verified_plan.reader, crate::bulk_pool::worker_count())
      .await?;
    let (cancel_handle, cancel_guards) = match BatchCancelHandle::claim(batch_plan.chunks.len()) {
      Ok(claimed) => claimed,
      Err(_) => {
        self.reader = Some(base_reader);
        return Err(DirectStepError::FallbackPreEmit);
      }
    };
    let in_flight = InFlightBatchGuard::new(verify_budget, cancel_handle);
    let tasks = self.build_delta_verify_tasks(
      batch_plan.chunks,
      (verified_plan.seal, verified_plan.durable_end),
      base_reader,
      (&mut permits, cancel_guards),
    )?;
    let results = crate::bulk_pool::run_batch(tasks, run_delta_verify_task).await;
    self.finish_delta_verify_batch(results, in_flight)
  }

  /// Builds owned [`DeltaVerifyTask`]s reusing `base_reader` for task 0 (and returning it to
  /// `self.reader`) and cloning bounded descriptors for tasks `1..N`.
  fn build_delta_verify_tasks(
    &mut self,
    chunks: Vec<DeltaVerifyChunk>,
    (seal, durable_end): ([u8; slates_store::log::SEAL_BYTES], u64),
    base_reader: ParkedReader,
    (permits, mut cancel_guards): (&mut FdPermitBatch, Vec<HelperCancelGuard>),
  ) -> Result<Vec<DeltaVerifyTask>, DirectStepError> {
    let mut tasks = Vec::with_capacity(chunks.len());
    let mut iter = chunks.into_iter();
    let Some(first) = iter.next() else {
      self.reader = Some(base_reader);
      return Ok(tasks);
    };
    let first_cancel = cancel_guards
      .pop()
      .ok_or(DirectStepError::FallbackPreEmit)?;
    for chunk in iter {
      let Some(permit) = permits.take_one() else {
        return Err(DirectStepError::FallbackPreEmit);
      };
      let reader = base_reader
        .reader
        .try_clone()
        .map_err(|_| DirectStepError::FallbackPreEmit)?;
      let cancel = cancel_guards
        .pop()
        .ok_or(DirectStepError::FallbackPreEmit)?;
      tasks.push(DeltaVerifyTask {
        deltas: chunk.deltas,
        extents: chunk.extents,
        format: self.format,
        seal,
        durable_end,
        return_reader: false,
        parked_reader: ParkedReader {
          reader,
          _fd_permit: permit,
        },
        cancel,
      });
    }
    tasks.insert(
      0,
      DeltaVerifyTask {
        deltas: first.deltas,
        extents: first.extents,
        format: self.format,
        seal,
        durable_end,
        return_reader: true,
        parked_reader: base_reader,
        cancel: first_cancel,
      },
    );
    Ok(tasks)
  }

  /// Collects [`DeltaVerifyResult`]s, restores `self.reader`, disarms `in_flight`, and maps any
  /// detected `REF_DELTA` or non-canonical header to pre-emit fallback while marking `table_key`.
  fn finish_delta_verify_batch(
    &mut self,
    results: Vec<DeltaVerifyResult>,
    in_flight: InFlightBatchGuard,
  ) -> Result<(), DirectStepError> {
    let mut first_err: Option<SliceAssembleError> = None;
    for res in results {
      let DeltaVerifyResult {
        returned_reader,
        outcome,
        _cancel,
      } = res;
      if let Some(parked) = returned_reader {
        self.reader = Some(parked);
      }
      if let Err(err) = outcome {
        first_err.get_or_insert(err);
      }
      drop(_cancel);
    }
    let Ok(Some(verify_budget)) = in_flight.disarm() else {
      return Err(DirectStepError::FallbackPreEmit);
    };
    drop(verify_budget);
    match first_err {
      None => Ok(()),
      Some(err) => Err(self.map_slice_error(err)),
    }
  }

  /// Pops the next pre-framed wire slab carrying its live `ShardBudgetGuard`, executing the next
  /// parallel wave when `ready_slabs` empties.
  pub(super) async fn next_slab(&mut self) -> Result<DirectPackSlabStep, DirectStepError> {
    if self.ready_slabs.is_empty() && !self.remaining_slices.is_empty() {
      self.execute_next_wave().await?;
    }
    let Some(slab) = self.ready_slabs.pop_front() else {
      return Ok(DirectPackSlabStep {
        bytes: Vec::new(),
        more: false,
        _budget: None,
      });
    };
    if !self.emitted_any {
      self.emitted_any = true;
      if self.whole_repo_filtered {
        let _ =
          crate::state::with_state_counted(|state| state.count(WHOLE_REPO_FILTERED_CLONES, 1));
      }
    }
    let more = self.has_more();
    let ReadyWireSlab { wire, budget } = slab;
    Ok(DirectPackSlabStep {
      bytes: wire,
      more,
      _budget: Some(budget),
    })
  }

  /// Pops up to `workers.max(1)` slices bounded by half live shard budget AND strictly below
  /// [`MAX_PLAN_SEGMENT_BYTES`] (`< u32::MAX`) source-extent bytes for the next wave.
  fn pop_wave_slices(&mut self) -> Vec<PartialSliceSpan> {
    let workers = crate::bulk_pool::worker_count().max(1);
    let admittable = crate::state::with_state(|state| state.store.budget.admittable()).unwrap_or(0);
    let budget_cap = super::derived_wave_budget_cap(admittable).get();
    let mut wave = Vec::with_capacity(workers.min(self.remaining_slices.len()));
    let mut approx_peak = to_u64(self.pending_head.len());
    let mut wave_src_bytes = 0_u64;
    while wave.len() < workers {
      let Some(front) = self.remaining_slices.front() else {
        break;
      };
      let raw_span = front.out_end.saturating_sub(front.out_start);
      let slice_est = raw_span
        .saturating_mul(to_u64(crate::bulk_pool::INBOX_SLOTS))
        .max(to_u64(PIECE_BYTES));
      let next_peak = approx_peak.saturating_add(slice_est);
      let next_src = wave_src_bytes.saturating_add(front.src_bytes);
      if !wave.is_empty() && (next_peak > budget_cap || next_src > MAX_PLAN_SEGMENT_BYTES) {
        break;
      }
      if let Some(span) = self.remaining_slices.pop_front() {
        approx_peak = next_peak;
        wave_src_bytes = next_src;
        wave.push(span);
      }
    }
    wave
  }

  /// Executes one wave of partial-clone slices across `BulkPool` helpers, degrading smoothly under
  /// FD permit saturation by pushing excess slices back onto `self.remaining_slices`.
  async fn execute_next_wave(&mut self) -> Result<(), DirectStepError> {
    let mut wave_slices = self.pop_wave_slices();
    if wave_slices.is_empty() {
      return Ok(());
    }
    let workers = crate::bulk_pool::worker_count();
    let fd_ceiling = direct_fd_ceiling(workers);
    let mut permits =
      FdPermitBatch::try_acquire_up_to(wave_slices.len().saturating_sub(1), fd_ceiling);
    let max_parallel = permits
      .count()
      .saturating_add(1)
      .min(wave_slices.len())
      .max(1);
    if wave_slices.len() > max_parallel {
      let tail = wave_slices.split_off(max_parallel);
      for span in tail.into_iter().rev() {
        self.remaining_slices.push_front(span);
      }
    }
    let wave_places = build_wave_places(
      &self.plan,
      &wave_slices,
      self.identity,
      self.max_extent_bytes,
    )
    .ok_or_else(|| self.fallback_or_unavailable())?;
    let verified_plan = plan_partial_wave_spans(
      &self.disk,
      wave_places.places,
      wave_places.total_bytes,
      self.max_extent_bytes,
      self.emitted_any,
    )
    .await?;
    if verified_plan.extents.is_empty() || !verified_plan.inline.is_empty() {
      drop(permits);
      return Err(self.fallback_or_unavailable());
    }
    self
      .execute_disk_wave(
        wave_slices,
        &wave_places.per_slice_ranges,
        verified_plan,
        &mut permits,
      )
      .await
  }

  /// Returns `FallbackPreEmit` before emitting any wire bytes, or `Unavailable` mid-stream.
  fn fallback_or_unavailable(&self) -> DirectStepError {
    if !self.emitted_any {
      DirectStepError::FallbackPreEmit
    } else {
      DirectStepError::Terminal(DirectPackSlabError::Unavailable)
    }
  }

  /// Runs a parallel `BulkPool` wave over landed `VerifiedExtent`s, pre-charging peak RAM and
  /// using bounded cloned-FD permits before spawning helpers.
  async fn execute_disk_wave(
    &mut self,
    wave_slices: Vec<PartialSliceSpan>,
    per_slice_ranges: &[Vec<(u64, u64)>],
    verified_plan: VerifiedReadPlan,
    permits: &mut FdPermitBatch,
  ) -> Result<(), DirectStepError> {
    let mut per_slice_extents = Vec::with_capacity(wave_slices.len());
    for ranges in per_slice_ranges {
      let clipped = clip_extents_for_ranges(&verified_plan.extents, ranges)
        .ok_or(DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
      per_slice_extents.push(clipped);
    }
    let (total_peak, per_slice_wire) = measure_partial_wave_budget(
      &self.plan,
      &wave_slices,
      &per_slice_extents,
      (self.pending_head.len(), self.band_packet_cap),
    )?;
    let wave_budget = acquire_direct_budget(total_peak, self.emitted_any).await?;
    let workers = crate::bulk_pool::worker_count();
    let base_reader = self
      .take_or_adopt_reader(verified_plan.reader, workers)
      .await?;
    let (cancel_handle, cancel_guards) = match BatchCancelHandle::claim(wave_slices.len()) {
      Ok(claimed) => claimed,
      Err(_) => {
        self.reader = Some(base_reader);
        return Err(self.fallback_or_unavailable());
      }
    };
    let in_flight = InFlightBatchGuard::new(wave_budget, cancel_handle);
    let tasks = self.build_partial_tasks(
      &wave_slices,
      per_slice_extents,
      (verified_plan.seal, verified_plan.durable_end),
      base_reader,
      (permits, cancel_guards),
    )?;
    let results = crate::bulk_pool::run_batch(tasks, run_partial_slice_task).await;
    self.finish_disk_wave(results, in_flight, &wave_slices, &per_slice_wire)
  }

  /// Reuses `self.reader` if parked, or parks `plan_reader` behind a bounded `FdPermit`.
  async fn take_or_adopt_reader(
    &mut self,
    plan_reader: Option<ImmutableLogReader>,
    workers: usize,
  ) -> Result<ParkedReader, DirectStepError> {
    if let Some(parked) = self.reader.take() {
      return Ok(parked);
    }
    let raw = plan_reader.ok_or(DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
    let permit = acquire_reader_fd_permit(workers, self.emitted_any).await?;
    Ok(ParkedReader {
      reader: raw,
      _fd_permit: permit,
    })
  }

  /// Builds owned `PartialSliceTask`s for one wave, sharing `base_reader` for slice 0 and cloning
  /// bounded descriptors for slices `1..N` (falling back to 1-slice wave if permits saturate).
  fn build_partial_tasks(
    &mut self,
    wave_slices: &[PartialSliceSpan],
    per_slice_extents: Vec<Vec<VerifiedExtent>>,
    (seal, durable_end): ([u8; slates_store::log::SEAL_BYTES], u64),
    base_reader: ParkedReader,
    (permits, mut cancel_guards): (&mut FdPermitBatch, Vec<HelperCancelGuard>),
  ) -> Result<Vec<PartialSliceTask>, DirectStepError> {
    let keep_reader = !self.remaining_slices.is_empty();
    let mut tasks = Vec::with_capacity(wave_slices.len());
    let mut extents_iter = per_slice_extents.into_iter().enumerate();
    let Some((_, first_extents)) = extents_iter.next() else {
      self.reader = Some(base_reader);
      return Ok(tasks);
    };
    let first_cancel = cancel_guards
      .pop()
      .ok_or(DirectStepError::Terminal(DirectPackSlabError::Unavailable))?;
    for (wave_pos, extents) in extents_iter {
      let span = *wave_slices
        .get(wave_pos)
        .ok_or(DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
      let Some(permit) = permits.take_one() else {
        return Err(self.fallback_or_unavailable());
      };
      let reader = base_reader
        .reader
        .try_clone()
        .map_err(|_| self.fallback_or_unavailable())?;
      let cancel = cancel_guards
        .pop()
        .ok_or(DirectStepError::Terminal(DirectPackSlabError::Unavailable))?;
      let entries = self
        .plan
        .entries
        .get(span.entry_start..span.entry_end)
        .ok_or(DirectStepError::Terminal(DirectPackSlabError::Corrupt))?
        .to_vec();
      tasks.push(PartialSliceTask {
        wave_pos,
        entries,
        extents,
        spec: PartialSliceWireSpec {
          span,
          object_count: self.plan.object_count,
          output_pack_len: self.plan.output_pack_len,
          format: self.format,
          band_packet_cap: self.band_packet_cap,
          head: Vec::new(),
        },
        seal,
        durable_end,
        return_reader: false,
        parked_reader: ParkedReader {
          reader,
          _fd_permit: permit,
        },
        cancel,
      });
    }
    let first_span = *wave_slices
      .first()
      .ok_or(DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
    let first_entries = self
      .plan
      .entries
      .get(first_span.entry_start..first_span.entry_end)
      .ok_or(DirectStepError::Terminal(DirectPackSlabError::Corrupt))?
      .to_vec();
    tasks.insert(
      0,
      PartialSliceTask {
        wave_pos: 0,
        entries: first_entries,
        extents: first_extents,
        spec: PartialSliceWireSpec {
          span: first_span,
          object_count: self.plan.object_count,
          output_pack_len: self.plan.output_pack_len,
          format: self.format,
          band_packet_cap: self.band_packet_cap,
          head: core::mem::take(&mut self.pending_head),
        },
        seal,
        durable_end,
        return_reader: keep_reader,
        parked_reader: base_reader,
        cancel: first_cancel,
      },
    );
    Ok(tasks)
  }

  /// Marks all newly-verified `OFS_DELTA` entries from `wave_slices` on the cached
  /// [`PackOrderTable`] so repeat clones skip redundant header checks.
  fn record_wave_verified_deltas(&self, wave_slices: &[PartialSliceSpan]) {
    let mut verified_offsets = Vec::new();
    for span in wave_slices {
      let Some(entries) = self.plan.entries.get(span.entry_start..span.entry_end) else {
        continue;
      };
      for entry in entries {
        if entry.is_ofs_delta() && !entry.delta_verified {
          verified_offsets.push(entry.src_offset);
        }
      }
    }
    mark_deltas_verified(self.table_key, &verified_offsets);
  }

  /// Drops `plan.entries` and releases `plan_budget` once the final wave has been assembled.
  fn release_plan_if_done(&mut self) {
    if self.remaining_slices.is_empty() {
      self.plan.entries = Vec::new();
      self.remaining_slices = VecDeque::new();
      self.plan_budget = ShardBudgetGuard::empty();
    }
  }

  /// Collects completed slice slabs in exact deterministic `0..N` order, updates the sequential
  /// `Hasher::pack_checksum`, appends the final trailer on the last slice, frames each slab in
  /// place, releases scratch budget, and increments [`PARTIAL_PARALLEL_SLICES`].
  fn finish_disk_wave(
    &mut self,
    results: Vec<PartialSliceResult>,
    in_flight: InFlightBatchGuard,
    wave_slices: &[PartialSliceSpan],
    per_slice_wire: &[u64],
  ) -> Result<(), DirectStepError> {
    let mut slots: Vec<Option<AssembledSliceWire>> = (0..wave_slices.len()).map(|_| None).collect();
    let mut first_err: Option<SliceAssembleError> = None;
    for res in results {
      let PartialSliceResult {
        wave_pos,
        returned_reader,
        output,
        _cancel,
      } = res;
      if let Some(parked) = returned_reader {
        self.reader = Some(parked);
      }
      match output {
        Ok(assembled) => {
          if let Some(slot) = slots.get_mut(wave_pos) {
            *slot = Some(assembled);
          }
        }
        Err(err) => {
          first_err.get_or_insert(err);
        }
      }
      drop(_cancel);
    }
    let Ok(Some(mut wave_budget)) = in_flight.disarm() else {
      drop(slots);
      return Err(DirectStepError::Terminal(DirectPackSlabError::Unavailable));
    };
    if let Some(err) = first_err {
      drop(slots);
      drop(wave_budget);
      return Err(self.map_slice_error(err));
    }
    self.checksum_and_queue_wave(slots, wave_slices, per_slice_wire, &mut wave_budget)?;
    drop(wave_budget);
    self.record_wave_verified_deltas(wave_slices);
    self.release_plan_if_done();
    let count = to_u64(wave_slices.len());
    let _ = crate::state::with_state_counted(|state| state.count(PARTIAL_PARALLEL_SLICES, count));
    Ok(())
  }

  /// Maps a worker [`SliceAssembleError`] into `FallbackPreEmit` or a terminal refusal, marking
  /// `has_ref_delta` on the cached `PackOrderTable` when a `REF_DELTA` or length drift is found.
  fn map_slice_error(&self, err: SliceAssembleError) -> DirectStepError {
    match err {
      SliceAssembleError::RefDeltaOrLengthDrift => {
        mark_has_ref_delta(self.table_key);
        self.fallback_or_unavailable()
      }
      SliceAssembleError::Corrupt => {
        let _ = crate::state::with_state_counted(|state| state.count(RESIDENT_REFUSED, 1));
        DirectStepError::Terminal(DirectPackSlabError::Corrupt)
      }
      SliceAssembleError::Unavailable => {
        let _ = crate::state::with_state_counted(|state| state.count(RESIDENT_REFUSED, 1));
        DirectStepError::Terminal(DirectPackSlabError::Unavailable)
      }
    }
  }

  /// Feeds each assembled slice through `self.hasher` in order, writes the pack checksum trailer
  /// on the final slice, executes zero-copy `frame_extent_in_place`, and pushes `ReadyWireSlab`s.
  fn checksum_and_queue_wave(
    &mut self,
    slots: Vec<Option<AssembledSliceWire>>,
    wave_slices: &[PartialSliceSpan],
    per_slice_wire: &[u64],
    wave_budget: &mut ShardBudgetGuard,
  ) -> Result<(), DirectStepError> {
    for ((slot, &span), &wire_charge) in slots
      .into_iter()
      .zip(wave_slices.iter())
      .zip(per_slice_wire.iter())
    {
      let mut assembled = slot.ok_or(DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
      let data_end = assembled
        .raw_pos
        .checked_add(assembled.raw_data_len)
        .ok_or(DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
      let raw_slice = assembled
        .wire
        .get(assembled.raw_pos..data_end)
        .ok_or(DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
      let hasher = self
        .hasher
        .as_mut()
        .ok_or(DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
      hasher.update(raw_slice);
      if span.include_trailer {
        let finished = self
          .hasher
          .take()
          .ok_or(DirectStepError::Terminal(DirectPackSlabError::Corrupt))?
          .finish()
          .map_err(|_| DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
        let trailer = finished.as_bytes();
        let trailer_end = data_end
          .checked_add(trailer.len())
          .ok_or(DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
        let dst = assembled
          .wire
          .get_mut(data_end..trailer_end)
          .ok_or(DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
        dst.copy_from_slice(trailer);
      }
      frame_extent_in_place(
        &mut assembled.wire,
        assembled.head_len,
        (
          span.out_start,
          assembled.slice_raw_len,
          self.plan.output_pack_len,
        ),
        self.band_packet_cap,
      )
      .map_err(|_| DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
      let slab_budget = wave_budget.split(wire_charge);
      self.ready_slabs.push_back(ReadyWireSlab {
        wire: assembled.wire,
        budget: slab_budget,
      });
    }
    Ok(())
  }
}

/// Acquires `bytes` from `ShardBudget` while preserving `keep`'s cached [`PackOrderTable`].
fn acquire_plan_budget_preserving(keep: PackTableKey, bytes: u64) -> Option<ShardBudgetGuard> {
  if let Ok(guard) = ShardBudgetGuard::acquire(ParallelReadBudget::Shard, bytes) {
    return Some(guard);
  }
  if evict_for_pressure_except(keep, bytes) > 0 {
    return ShardBudgetGuard::acquire(ParallelReadBudget::Shard, bytes).ok();
  }
  None
}

/// Reconciles `budget` (holding `charged` bytes) to exact `actual_bytes` without releasing `keep`.
fn reconcile_plan_budget(
  keep: PackTableKey,
  mut budget: ShardBudgetGuard,
  charged: u64,
  actual_bytes: u64,
) -> Option<ShardBudgetGuard> {
  if actual_bytes <= charged {
    budget.release_part(charged.saturating_sub(actual_bytes));
    return Some(budget);
  }
  let delta = actual_bytes.saturating_sub(charged);
  let extra = acquire_plan_budget_preserving(keep, delta)?;
  drop(extra);
  drop(budget);
  ShardBudgetGuard::acquire(ParallelReadBudget::Shard, actual_bytes).ok()
}

/// Exact heap byte capacity held by `plan.entries` and `remaining_slices`.
fn measure_plan_heap_bytes(
  plan: &PartialPackPlan,
  remaining_slices: &VecDeque<PartialSliceSpan>,
) -> Option<u64> {
  let entries_bytes = plan
    .entries
    .capacity()
    .checked_mul(core::mem::size_of::<PlannedPartialEntry>())?;
  let slices_bytes = remaining_slices
    .capacity()
    .checked_mul(core::mem::size_of::<PartialSliceSpan>())?;
  u64::try_from(entries_bytes.checked_add(slices_bytes)?).ok()
}

/// Cooperatively resolves or lazily builds the cached [`PackOrderTable`] across A-783 slices and
/// computes [`PartialPackPlan`] without cloning the cached table or holding the shard across
/// quanta.
pub(crate) async fn plan_partial_pack_from_table<F>(
  repository: RepositoryId,
  seed: &PartialPackSeed,
  lend_repo: F,
) -> Option<(PackTableKey, PartialPackPlan, ShardBudgetGuard, u64)>
where
  F: FnMut(&mut dyn FnMut(&slates_git::store::Repository, &slates_vcs::ContentStore)),
{
  let owner = crate::state::current_owner()?;
  let key = PackTableKey {
    owner,
    repository,
    pack: seed.pack_id,
    pack_len: seed.pack_len,
    entry_count: seed.entry_count,
  };
  let mut pace = ShardTurnPace::start();
  let was_cached = with_cached_table_uncounted(key, |t| !t.has_ref_delta());
  if let Some(usable) = was_cached {
    record_table_hit();
    if !usable {
      return None;
    }
  } else {
    let reserved = super::pack_table::try_reserve_for_build(key)?;
    let built = reserved
      .populate_cooperative(seed.format, &mut pace, lend_repo)
      .await?;
    insert_or_keep(built)?;
  }
  let target_count = usize::try_from(seed.wanted.len()).ok()?;
  let est_bytes =
    u64::try_from(target_count.checked_mul(core::mem::size_of::<PlannedPartialEntry>())?).ok()?;
  let plan_budget = acquire_plan_budget_preserving(key, est_bytes)?;
  let plan = filter_and_plan_cached_cooperative(key, &seed.wanted, seed.format, &mut pace).await?;
  Some((key, plan, plan_budget, est_bytes))
}

/// Attempts to build and verify Wave 1 (and all unverified Wave 2+ delta headers) of
/// [`PartialPackParallel`] for `seed`, returning `Ok(Some(stream))` only once every delta header
/// in the plan is verified and Wave 1 is ready for streaming, `Ok(None)` for seamless pre-emit
/// fallback to serial `loose()`, or `Err(DirectPackSlabError)` on a corrupt pack block / CRC32.
pub(crate) async fn try_start_partial_pack_parallel<F>(
  repository: RepositoryId,
  seed: &PartialPackSeed,
  wire_spec: (&[u8], Option<core::num::NonZeroUsize>),
  lend_repo: F,
) -> Result<Option<Box<PartialPackParallel>>, DirectPackSlabError>
where
  F: FnMut(&mut dyn FnMut(&slates_git::store::Repository, &slates_vcs::ContentStore)),
{
  reclaim_settled_cancellations();
  let Some((disk, identity)) = crate::state::with_state(|state| {
    let disk = state.vcs_disk.clone()?;
    let content = state.vcs_stores.content()?;
    let identity = content.object_identity(&seed.pack_id);
    Some((disk, identity.0))
  })
  .flatten() else {
    return Ok(None);
  };
  let Some((table_key, mut plan, plan_budget, charged)) =
    plan_partial_pack_from_table(repository, seed, lend_repo).await
  else {
    return Ok(None);
  };
  let workers = crate::bulk_pool::worker_count();
  let slice_target = derived_partial_slice_bytes(plan.output_pack_len, workers).get();
  let mut slices = partition_partial_slices(&plan, slice_target);
  if slices.is_empty() {
    return Ok(None);
  }
  plan.entries.shrink_to_fit();
  slices.shrink_to_fit();
  let remaining_slices: VecDeque<PartialSliceSpan> = slices.into();
  let Some(actual_plan_bytes) = measure_plan_heap_bytes(&plan, &remaining_slices) else {
    return Ok(None);
  };
  let Some(plan_budget) = reconcile_plan_budget(table_key, plan_budget, charged, actual_plan_bytes)
  else {
    return Ok(None);
  };
  let max_extent_bytes =
    crate::vcs_store::parallel_read::derived_extent_bytes(plan.output_pack_len, workers, None)
      .map(|d| d.get())
      .unwrap_or(PIECE_BYTES);
  let (head, band_packet_cap) = wire_spec;
  let mut stream = Box::new(PartialPackParallel {
    disk,
    table_key,
    identity,
    format: seed.format,
    whole_repo_filtered: seed.whole_repo_filtered,
    band_packet_cap,
    pending_head: head.to_vec(),
    max_extent_bytes,
    plan,
    remaining_slices,
    hasher: Some(Hasher::pack_checksum(seed.format)),
    reader: None,
    ready_slabs: VecDeque::new(),
    plan_budget,
    emitted_any: false,
  });
  match stream.prepare_first_wave().await {
    Ok(()) => Ok(Some(stream)),
    Err(DirectStepError::FallbackPreEmit) => Ok(None),
    Err(DirectStepError::Terminal(err)) => Err(err),
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::vcs_http::Exchange as HttpExchange;
  use crate::vcs_http::git::upload::StoreLender;
  use crate::vcs_http::git::{GitServices, Start, UploadServices};
  use crate::vcs_store::upload::{ShardStores, pack_table};
  use slates_git::http::{Service, Version};
  use slates_git::object_name::{Kind, ObjectId, name_of};
  use slates_git::pktline::{self, Packet};

  /// Uncompressed stored zlib stream (RFC 1950) for deterministic test pack generation.
  fn test_zlib_stored(bytes: &[u8]) -> Vec<u8> {
    const BLOCK_MAX: usize = 65_535;
    const ADLER_MOD: u32 = 65_521;
    let mut out = vec![0x78, 0x01];
    let mut offset = 0_usize;
    loop {
      let take = bytes.len().saturating_sub(offset).min(BLOCK_MAX);
      let final_bit = u8::from(offset + take == bytes.len());
      let len = u16::try_from(take).unwrap();
      out.push(final_bit);
      out.extend_from_slice(&len.to_le_bytes());
      out.extend_from_slice(&(!len).to_le_bytes());
      out.extend_from_slice(&bytes[offset..offset + take]);
      offset += take;
      if final_bit == 1 {
        break;
      }
    }
    let (mut low, mut high) = (1_u32, 0_u32);
    for &b in bytes {
      low = (low + u32::from(b)) % ADLER_MOD;
      high = (high + low) % ADLER_MOD;
    }
    out.extend_from_slice(&((high << 16) | low).to_be_bytes());
    out
  }

  /// Minimal Git delta stream copying `copy_len` bytes from offset 0 of `base` and appending `tail`.
  fn test_append_delta(base_len: usize, copy_len: usize, tail: &[u8]) -> Vec<u8> {
    fn put_varint(mut v: usize, out: &mut Vec<u8>) {
      loop {
        let mut byte = u8::try_from(v & 0x7f).unwrap();
        v >>= 7;
        if v != 0 {
          byte |= 0x80;
        }
        out.push(byte);
        if v == 0 {
          break;
        }
      }
    }
    let mut delta = Vec::new();
    put_varint(base_len, &mut delta);
    put_varint(copy_len + tail.len(), &mut delta);
    if copy_len > 0 {
      let mut cmd = 0x80_u8;
      let mut size_bytes = Vec::new();
      if copy_len & 0xff != 0 {
        cmd |= 0x10;
        size_bytes.push(u8::try_from(copy_len & 0xff).unwrap());
      }
      if (copy_len >> 8) & 0xff != 0 {
        cmd |= 0x20;
        size_bytes.push(u8::try_from((copy_len >> 8) & 0xff).unwrap());
      }
      if (copy_len >> 16) & 0xff != 0 {
        cmd |= 0x40;
        size_bytes.push(u8::try_from((copy_len >> 16) & 0xff).unwrap());
      }
      delta.push(cmd);
      delta.extend_from_slice(&size_bytes);
    }
    for chunk in tail.chunks(127) {
      delta.push(u8::try_from(chunk.len()).unwrap());
      delta.extend_from_slice(chunk);
    }
    delta
  }

  /// In-memory `ExtentRead` backed by `SEAL_PREAMBLE_BYTES` zero preamble + pack bytes for pure
  /// slice-assembly oracle testing matching `LOG_FILE` bounds validation.
  struct MemReader(Vec<u8>);

  impl MemReader {
    fn from_pack(pack: &[u8]) -> (Self, u64) {
      let preamble = slates_store::log::SEAL_PREAMBLE_BYTES;
      let mut buf = vec![0_u8; preamble];
      buf.extend_from_slice(pack);
      let durable_end = to_u64(buf.len());
      (Self(buf), durable_end)
    }
  }

  impl ExtentRead for MemReader {
    fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> Result<(), StoreError> {
      let start = usize::try_from(offset).map_err(|_| StoreError::BadRow)?;
      let end = start.checked_add(buf.len()).ok_or(StoreError::BadRow)?;
      let src = self.0.get(start..end).ok_or(StoreError::BadRow)?;
      buf.copy_from_slice(src);
      Ok(())
    }
  }

  /// Builds a valid single-piece `VerifiedExtent` covering `pack` (`<= PIECE_BYTES`) at
  /// `payload_offset = SEAL_PREAMBLE_BYTES` (multi-block `ExtentAuth::KeyedBlocks` is exercised
  /// by the live daemon test).
  fn make_verified_extents(pack: &[u8]) -> Vec<VerifiedExtent> {
    assert!(pack.len() <= PIECE_BYTES);
    let base_off = to_u64(slates_store::log::SEAL_PREAMBLE_BYTES);
    let payload_len = to_u64(pack.len());
    let id = *blake3::hash(pack).as_bytes();
    vec![VerifiedExtent {
      payload_offset: base_off,
      payload_len,
      log_offset: base_off,
      read_len: pack.len(),
      auth: ExtentAuth::SinglePiece { identity: id },
      copies: vec![ExtentCopy {
        span_index: 0,
        extent_offset: 0,
        flat_offset: 0,
        len: pack.len(),
      }],
    }]
  }

  /// Spec for one synthetic pack entry in the varint-boundary oracle fixture.
  enum EntrySpec<'a> {
    Whole(Kind, &'a [u8]),
    OfsDelta {
      base_idx: usize,
      kind: Kind,
      delta: &'a [u8],
      obj_len: u64,
    },
    RefDelta {
      base_idx: usize,
      base_id: ObjectId,
      kind: Kind,
      delta: &'a [u8],
      obj_len: u64,
    },
  }

  /// Builds a valid SHA-1 packfile and its exact offset-sorted [`PackEntryMeta`] table.
  fn build_pack_and_meta(specs: &[EntrySpec<'_>]) -> (Vec<u8>, Vec<PackEntryMeta>) {
    let mut pack = Vec::new();
    write_pack_header(u32::try_from(specs.len()).unwrap(), &mut pack);
    let mut metas: Vec<PackEntryMeta> = Vec::with_capacity(specs.len());
    for (idx, spec) in specs.iter().enumerate() {
      let offset = to_u64(pack.len());
      let mut raw = Vec::new();
      let (kind, obj_len, base_position) = match *spec {
        EntrySpec::Whole(kind, bytes) => {
          let hdr = Header {
            representation: Representation::Whole(kind),
            size: to_u64(bytes.len()),
          };
          entry::write(hdr, offset, &mut raw).unwrap();
          raw.extend_from_slice(&test_zlib_stored(bytes));
          (kind, to_u64(bytes.len()), NO_BASE_POSITION)
        }
        EntrySpec::OfsDelta {
          base_idx,
          kind,
          delta,
          obj_len,
        } => {
          let base_off = metas[base_idx].offset;
          let hdr = Header {
            representation: Representation::OfsDelta { base: base_off },
            size: to_u64(delta.len()),
          };
          entry::write(hdr, offset, &mut raw).unwrap();
          raw.extend_from_slice(&test_zlib_stored(delta));
          (kind, obj_len, u32::try_from(base_idx).unwrap())
        }
        EntrySpec::RefDelta {
          base_idx,
          base_id,
          kind,
          delta,
          obj_len,
        } => {
          let hdr = Header {
            representation: Representation::RefDelta { base: base_id },
            size: to_u64(delta.len()),
          };
          entry::write(hdr, offset, &mut raw).unwrap();
          raw.extend_from_slice(&test_zlib_stored(delta));
          (kind, obj_len, u32::try_from(base_idx).unwrap())
        }
      };
      let crc32 = entry_crc32(&raw);
      let raw_len = u32::try_from(raw.len()).unwrap();
      pack.extend_from_slice(&raw);
      metas.push(PackEntryMeta {
        offset,
        raw_len,
        obj_len,
        position: u32::try_from(idx).unwrap(),
        base_position,
        kind: kind.pack_number(),
        delta_verified: base_position == NO_BASE_POSITION,
        crc32,
      });
    }
    let mut hasher = Hasher::pack_checksum(ObjectFormat::Sha1);
    hasher.update(&pack);
    let checksum = hasher.finish().unwrap();
    pack.extend_from_slice(checksum.as_bytes());
    (pack, metas)
  }

  /// Verifies exact `ofs_varint_len` against `slates_git::entry::write` across varint boundaries
  /// (`127 -> 128`, `16_511 -> 16_512`, `2_113_663 -> 2_113_664`).
  fn assert_ofs_varint_boundaries() {
    for &(dist, expected_len) in &[
      (1_u64, 1_usize),
      (127, 1),
      (128, 2),
      (16_511, 2),
      (16_512, 3),
      (2_113_663, 3),
      (2_113_664, 4),
    ] {
      assert_eq!(ofs_varint_len(dist), Some(expected_len), "dist={dist}");
      let at = PACK_HEADER_LEN + dist;
      let hdr = Header {
        representation: Representation::OfsDelta {
          base: PACK_HEADER_LEN,
        },
        size: 1,
      };
      let mut encoded = Vec::new();
      entry::write(hdr, at, &mut encoded).unwrap();
      // 1-byte type+size (size=1 fits in low 4 bits) + `expected_len` offset varint bytes.
      assert_eq!(encoded.len(), 1 + expected_len, "entry::write dist={dist}");
    }
    assert_eq!(ofs_varint_len(0), None);
  }

  /// Fixture pack and inputs for varint-shrinking, multi-slice assembly, and refusal tests.
  struct VarintOracleFixture {
    pack: Vec<u8>,
    metas: Vec<PackEntryMeta>,
    base_bytes: Vec<u8>,
    pad1_bytes: [u8; 220],
    delta1_bytes: Vec<u8>,
    obj1_len: u64,
  }

  /// Builds a 6-entry pack whose `OFS_DELTA` distances sit strictly above 128 and 16,512 before
  /// filtering out the two padding blobs.
  fn build_varint_oracle_fixture() -> VarintOracleFixture {
    let base_bytes = b"base-tree-payload-0123456789".to_vec();
    let pad1_bytes = [0x41_u8; 220];
    let delta1_bytes = test_append_delta(base_bytes.len(), base_bytes.len(), b"-v1");
    let obj1_len = to_u64(base_bytes.len() + 3);
    let pad2_bytes = vec![0x42_u8; 17_000];
    let delta2_bytes = test_append_delta(base_bytes.len() + 3, base_bytes.len() + 3, b"-v2");
    let obj2_len = to_u64(base_bytes.len() + 6);
    let delta3_bytes = test_append_delta(base_bytes.len(), base_bytes.len(), b"-v3");
    let obj3_len = to_u64(base_bytes.len() + 3);

    let (pack, metas) = build_pack_and_meta(&[
      EntrySpec::Whole(Kind::Blob, &base_bytes),
      EntrySpec::Whole(Kind::Blob, &pad1_bytes),
      EntrySpec::OfsDelta {
        base_idx: 0,
        kind: Kind::Blob,
        delta: &delta1_bytes,
        obj_len: obj1_len,
      },
      EntrySpec::Whole(Kind::Blob, &pad2_bytes),
      EntrySpec::OfsDelta {
        base_idx: 2,
        kind: Kind::Blob,
        delta: &delta2_bytes,
        obj_len: obj2_len,
      },
      EntrySpec::OfsDelta {
        base_idx: 0,
        kind: Kind::Blob,
        delta: &delta3_bytes,
        obj_len: obj3_len,
      },
    ]);

    assert!(metas[2].offset - metas[0].offset >= 128);
    assert!(metas[4].offset - metas[2].offset >= 16_512);
    assert!(metas[5].offset - metas[0].offset >= 16_512);

    VarintOracleFixture {
      pack,
      metas,
      base_bytes,
      pad1_bytes,
      delta1_bytes,
      obj1_len,
    }
  }

  /// Plans keeping `(0, 2, 4, 5)` from `metas` and asserts cascading varint shrinkage across
  /// `128 -> 127` and `16_512 -> 16_511`.
  fn plan_and_assert_varint_shrink(metas: &[PackEntryMeta]) -> PartialPackPlan {
    let mut wanted = Positions::new();
    for pos in [0_u64, 2, 4, 5] {
      wanted.insert(pos);
    }
    let plan = filter_and_plan_entries(metas, 5, false, &wanted, ObjectFormat::Sha1)
      .expect("closed OFS_DELTA chain plans cleanly");
    assert_eq!(plan.object_count, 4);
    assert!(
      plan.entries[1].dst_ofs_dist <= 127,
      "delta1 must shrink across 128->127 boundary: {}",
      plan.entries[1].dst_ofs_dist
    );
    assert!(
      plan.entries[2].dst_ofs_dist <= 127
        && plan.entries[2].dst_raw_len + 2 == plan.entries[2].src_raw_len,
      "delta2 must shrink 3-byte varint -> 1-byte varint (-2 bytes)"
    );
    assert!(
      plan.entries[3].dst_ofs_dist <= 127
        && plan.entries[3].dst_raw_len + 2 == plan.entries[3].src_raw_len,
      "delta3 must shrink 3-byte varint -> 1-byte varint (-2 bytes)"
    );
    plan
  }

  /// Assembles `plan` across `>= 3` slices and verifies `slates_git::unpack::read_whole` unpacks
  /// all 4 objects with exact predicted pack length.
  fn assert_multi_slice_assembly_unpacks(
    pack: &[u8],
    plan: &PartialPackPlan,
    seal: &[u8; slates_store::log::SEAL_BYTES],
  ) {
    let slices = partition_partial_slices(plan, 32);
    assert!(slices.len() >= 3, "must exercise multi-slice assembly");
    let (reader, durable_end) = MemReader::from_pack(pack);
    let extents = make_verified_extents(pack);
    let mut assembled = Vec::new();
    let mut hasher = Hasher::pack_checksum(ObjectFormat::Sha1);
    for span in &slices {
      let entries = &plan.entries[span.entry_start..span.entry_end];
      let ranges = merge_slice_src_ranges(entries, to_u64(PIECE_BYTES));
      let clipped = clip_extents_for_ranges(&extents, &ranges).expect("clip extents");
      let raw = assemble_slice_raw_from_extents(
        &reader,
        (seal, durable_end),
        &clipped,
        entries,
        (*span, plan.object_count, ObjectFormat::Sha1),
        &|| false,
      )
      .expect("slice assembles cleanly");
      hasher.update(&raw);
      assembled.extend_from_slice(&raw);
    }
    let checksum = hasher.finish().unwrap();
    assembled.extend_from_slice(checksum.as_bytes());
    assert_eq!(
      to_u64(assembled.len()),
      plan.output_pack_len,
      "exact output pack length matches fixpoint prediction"
    );
    let unpacked = slates_git::unpack::read_whole(
      &assembled,
      ObjectFormat::Sha1,
      &slates_git::unpack::NoIndex,
      &mut Admission::new(u64::MAX),
    )
    .expect("assembled partial pack unpacks with valid checksum and OFS_DELTA offsets");
    assert_eq!(unpacked.objects.len(), 4);
  }

  /// Asserts excluded-base pre-fixpoint rejection and internal `REF_DELTA` pre-emit fallback.
  fn assert_excluded_base_and_ref_delta_fallback(
    fixture: &VarintOracleFixture,
    seal: &[u8; slates_store::log::SEAL_BYTES],
  ) {
    let mut broken_wanted = Positions::new();
    broken_wanted.insert(0);
    broken_wanted.insert(4);
    assert!(
      filter_and_plan_entries(&fixture.metas, 5, false, &broken_wanted, ObjectFormat::Sha1)
        .is_none(),
      "excluded delta base must fall back cleanly to loose() BEFORE fixpoint"
    );

    let base_id = name_of(ObjectFormat::Sha1, Kind::Blob, &fixture.base_bytes).unwrap();
    let (ref_pack, ref_metas) = build_pack_and_meta(&[
      EntrySpec::Whole(Kind::Blob, &fixture.base_bytes),
      EntrySpec::Whole(Kind::Blob, &fixture.pad1_bytes),
      EntrySpec::RefDelta {
        base_idx: 0,
        base_id,
        kind: Kind::Blob,
        delta: &fixture.delta1_bytes,
        obj_len: fixture.obj1_len,
      },
    ]);
    let mut ref_wanted = Positions::new();
    ref_wanted.insert(0);
    ref_wanted.insert(2);
    let ref_plan = filter_and_plan_entries(&ref_metas, 2, false, &ref_wanted, ObjectFormat::Sha1)
      .expect("ref-delta entry passes metadata stage before wave-1 header check");
    let ref_slices = partition_partial_slices(&ref_plan, PIECE_BYTES);
    let (ref_reader, ref_durable_end) = MemReader::from_pack(&ref_pack);
    let ref_extents = make_verified_extents(&ref_pack);
    let ref_err = assemble_slice_raw_from_extents(
      &ref_reader,
      (seal, ref_durable_end),
      &ref_extents,
      &ref_plan.entries,
      (ref_slices[0], ref_plan.object_count, ObjectFormat::Sha1),
      &|| false,
    );
    assert!(
      matches!(ref_err, Err(SliceAssembleError::RefDeltaOrLengthDrift)),
      "internal REF_DELTA must return RefDeltaOrLengthDrift for pre-emit loose() fallback"
    );
    assert!(
      filter_and_plan_entries(&ref_metas, 2, true, &ref_wanted, ObjectFormat::Sha1).is_none(),
      "has_ref_delta=true skips immediately before fixpoint"
    );
  }

  /// Asserts a 1-bit CRC32 mismatch produces typed [`SliceAssembleError::Corrupt`].
  fn assert_corrupt_crc32_refused(pack: &[u8], first_entry: PlannedPartialEntry) {
    let mut bad_entry = first_entry;
    bad_entry.crc32 ^= 1;
    let raw0_start = usize::try_from(bad_entry.src_offset).unwrap();
    let raw0_end = raw0_start + usize::try_from(bad_entry.src_raw_len).unwrap();
    assert!(
      matches!(
        verify_and_emit_entry(
          bad_entry,
          &pack[raw0_start..raw0_end],
          ObjectFormat::Sha1,
          &mut Vec::new()
        ),
        Err(SliceAssembleError::Corrupt)
      ),
      "1-bit CRC32 mismatch must return typed SliceAssembleError::Corrupt"
    );
  }

  /// Verifies cascading `128 -> 127` and `16_512 -> 16_511` `OFS_DELTA` shrinking across multiple
  /// slices, excluded-base pre-fixpoint rejection, `REF_DELTA` pre-emit fallback, and corrupt
  /// CRC32 refusal.
  fn assert_pure_varint_and_refusal_oracles() {
    assert_ofs_varint_boundaries();
    let seal = [0x5a_u8; slates_store::log::SEAL_BYTES];
    let fixture = build_varint_oracle_fixture();
    let plan = plan_and_assert_varint_shrink(&fixture.metas);
    assert_multi_slice_assembly_unpacks(&fixture.pack, &plan, &seal);
    assert_excluded_base_and_ref_delta_fallback(&fixture, &seal);
    assert_corrupt_crc32_refused(&fixture.pack, plan.entries[0]);
  }

  /// Builds a protocol v2 `fetch` request with `filter blob:none` and optional `ofs-delta`.
  fn v2_filtered_fetch_req(want: ObjectId, ofs_delta: bool) -> Vec<u8> {
    let mut req = Vec::new();
    pktline::write(Packet::Data(b"command=fetch\n"), &mut req).unwrap();
    pktline::write(Packet::Data(b"agent=git/2.50.1\n"), &mut req).unwrap();
    pktline::write(Packet::Data(b"object-format=sha1\n"), &mut req).unwrap();
    pktline::write(Packet::Delim, &mut req).unwrap();
    if ofs_delta {
      pktline::write(Packet::Data(b"ofs-delta\n"), &mut req).unwrap();
    }
    pktline::write(Packet::Data(b"filter blob:none\n"), &mut req).unwrap();
    pktline::write(Packet::Data(format!("want {want}\n").as_bytes()), &mut req).unwrap();
    pktline::write(Packet::Data(b"done\n"), &mut req).unwrap();
    pktline::write(Packet::Flush, &mut req).unwrap();
    req
  }

  /// Extracts raw pack bytes from a v2 sideband reply (`packfile\n` + band-1 packets).
  fn extract_pack_from_v2_wire(wire: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut cursor = wire;
    let mut in_pack = false;
    while cursor.len() >= 4 {
      let len_str = std::str::from_utf8(&cursor[..4]).unwrap();
      let len = usize::from_str_radix(len_str, 16).unwrap();
      if len == 0 {
        cursor = &cursor[4..];
        if in_pack {
          break;
        }
        continue;
      }
      if len <= 2 {
        cursor = &cursor[4..];
        continue;
      }
      let body = &cursor[4..len];
      cursor = &cursor[len..];
      if !in_pack {
        if body == b"packfile\n" {
          in_pack = true;
        }
        continue;
      }
      if body.first() == Some(&1) {
        out.extend_from_slice(&body[1..]);
      }
    }
    out
  }

  /// Captured observations from one live cold/warm/serial filtered-clone check.
  struct LivePartialCheck {
    fixed_len_1: Option<u64>,
    wire_1: Vec<u8>,
    fixed_len_2: Option<u64>,
    wire_2: Vec<u8>,
    wire_serial: Vec<u8>,
    slices_after_1: u64,
    slices_after_2: u64,
    table_hits_after_1: u64,
    table_hits_after_2: u64,
    filtered_clones: u64,
    cached_during: u64,
    cached_after_evict: u64,
    budget_before: u64,
    budget_after_evict: u64,
  }

  /// Drives one `UploadServices` exchange through request end and drains its full reply wire.
  async fn drive_upload_exchange_reply(
    services: &mut UploadServices<ShardStores>,
    start: &Start<'_>,
    req: &[u8],
  ) -> (Option<u64>, Vec<u8>) {
    let mut ex = services.start(start).unwrap();
    ex.run_body_bytes(req).await.unwrap();
    ex.run_body_end().await.unwrap();
    let fixed_len = HttpExchange::fixed_reply_len(&ex);
    let mut wire = Vec::new();
    while ex.run_reply(&mut wire).await.unwrap() {
      slates_rt::futures::yield_now().await;
    }
    drop(ex);
    (fixed_len, wire)
  }

  /// Asserts exact `Content-Length` latch and byte-identical cold/warm wire replies.
  fn assert_live_partial_wire_framing(check: &LivePartialCheck) {
    assert_eq!(
      check.fixed_len_1,
      Some(to_u64(check.wire_1.len())),
      "Clone #1 must latch exact Content-Length matching streamed wire bytes"
    );
    assert_eq!(
      check.fixed_len_2,
      Some(to_u64(check.wire_2.len())),
      "Clone #2 must latch exact Content-Length matching streamed wire bytes"
    );
    assert_eq!(
      check.wire_1, check.wire_2,
      "Clone #1 (cold build) and Clone #2 (cached PackOrderTable) must be byte-identical"
    );
  }

  /// Asserts parallel slice, `PackOrderTable` cache hit, and filtered-clone non-vacuity counters.
  fn assert_live_partial_counters(check: &LivePartialCheck) {
    assert!(
      check.slices_after_1 > 0 && check.slices_after_2 > check.slices_after_1,
      "both partial clones must assemble slices through PartialPackParallel: {} -> {}",
      check.slices_after_1,
      check.slices_after_2
    );
    assert_eq!(
      check.table_hits_after_1, 0,
      "Clone #1 builds PackOrderTable on miss"
    );
    assert_eq!(
      check.table_hits_after_2, 1,
      "Clone #2 must hit cached PackOrderTable (PACK_ORDER_TABLE_HITS == 1)"
    );
    assert!(
      check.filtered_clones >= 2,
      "WHOLE_REPO_FILTERED_CLONES preserved on PartialPackParallel: {}",
      check.filtered_clones
    );
  }

  /// Asserts `PackOrderTable` charges `ShardBudget` while resident and leaks 0 bytes on eviction.
  fn assert_live_partial_budget(check: &LivePartialCheck) {
    assert!(
      check.cached_during > 0,
      "PackOrderTable must be charged to ShardBudget while resident"
    );
    assert_eq!(check.cached_after_evict, 0);
    assert_eq!(
      check.budget_after_evict, check.budget_before,
      "evicting PackOrderTable must leak 0 ShardBudget bytes"
    );
  }

  /// Asserts the parallel partial pack unpacks identically to the serial `loose()` oracle.
  fn assert_live_partial_pack_matches_serial(check: &LivePartialCheck) {
    let pack_parallel = extract_pack_from_v2_wire(&check.wire_1);
    let pack_serial = extract_pack_from_v2_wire(&check.wire_serial);
    let unpacked_parallel = slates_git::unpack::read_whole(
      &pack_parallel,
      ObjectFormat::Sha1,
      &slates_git::unpack::NoIndex,
      &mut Admission::new(u64::MAX),
    )
    .expect("PartialPackParallel packfile valid");
    let unpacked_serial = slates_git::unpack::read_whole(
      &pack_serial,
      ObjectFormat::Sha1,
      &slates_git::unpack::NoIndex,
      &mut Admission::new(u64::MAX),
    )
    .expect("serial oracle packfile valid");
    assert_eq!(
      unpacked_parallel.objects.len(),
      2,
      "filter blob:none emits commit + tree only (0 blobs)"
    );
    assert_eq!(
      unpacked_parallel.objects.len(),
      unpacked_serial.objects.len(),
      "parallel partial clone matches serial oracle object count"
    );
    let ids_parallel: Vec<ObjectId> = unpacked_parallel.objects.iter().map(|o| o.id).collect();
    let ids_serial: Vec<ObjectId> = unpacked_serial.objects.iter().map(|o| o.id).collect();
    assert_eq!(
      ids_parallel, ids_serial,
      "parallel partial clone matches serial oracle object IDs exactly"
    );
  }

  /// W13.2-A2 Deliverables 1 & 2:
  /// 1) Pure varint-boundary oracle (`127->128`, `16_511->16_512`), multi-slice `OFS_DELTA`
  ///    rewrite, excluded-base (`blob:limit`) pre-fixpoint fallback, internal `REF_DELTA`
  ///    pre-emit fallback, and 1-bit CRC32 corruption refusal.
  /// 2) Live `Daemon` cold `Away` pack `git clone --filter=blob:none`:
  ///    - Clone #1 lazily builds `ShardBudget`-charged `PackOrderTable`, runs parallel slice
  ///      assembly (`PARTIAL_PARALLEL_SLICES > 0`, `WHOLE_REPO_FILTERED_CLONES == 1`), latches
  ///      exact `Content-Length` (`fixed_reply_len() == Some(wire.len())`), and matches the
  ///      serial `loose()` oracle object-for-object.
  ///    - Clone #2 hits cached `PackOrderTable` (`PACK_ORDER_TABLE_HITS == 1`) and emits
  ///      byte-identical packfile.
  ///    - `pack_table::evict_all()` reclaims 100% of cached `ShardBudget` (0-byte leak).
  #[test]
  fn partial_parallel_slice_oracle_matches_serial_and_varint_boundaries() {
    assert_pure_varint_and_refusal_oracles();

    // Seed a live cold `Away` pack daemon with commits, trees, and 24 × 100 KiB blobs (~2.4 MiB)
    // so `filter blob:none` omits all blobs and tests live `PackOrderTable` + `PartialPackParallel`.
    let (_store_dir, daemon, repo_id, commit_id, _full_pack, _win_ids) =
      crate::vcs_store::upload::w12d_tests::setup_away_pack_daemon("w13-2-a2-partial", 24, 100_000);
    let req_parallel = v2_filtered_fetch_req(commit_id, true);
    let req_serial = v2_filtered_fetch_req(commit_id, false);

    let check = crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let _ = pack_table::evict_all();
        let budget_before = crate::state::with_state(|s| s.store.budget.committed()).unwrap();
        let record = crate::state::with_state(|s| {
          s.db
            .partition()
            .repositories()
            .repository(repo_id)
            .cloned()
            .expect("repo")
        })
        .unwrap();
        let owner = crate::git_push::tests::owner();
        let start = Start {
          repository: &record,
          principal: &owner,
          service: Service::UploadPack,
          version: Version::V2,
          advertise: false,
          allow_fixed_reply: true,
        };
        let mut services = UploadServices::new(ShardStores, 256 << 10, 5_000_000_000);

        let (fixed_len_1, wire_1) =
          drive_upload_exchange_reply(&mut services, &start, &req_parallel).await;
        let (slices_after_1, table_hits_after_1, cached_during) = crate::state::with_state(|s| {
          let c = |k: &str| s.refusals.get(k).copied().unwrap_or(0);
          (
            c(PARTIAL_PARALLEL_SLICES),
            c(pack_table::PACK_ORDER_TABLE_HITS),
            pack_table::cached_bytes(),
          )
        })
        .unwrap();

        let (fixed_len_2, wire_2) =
          drive_upload_exchange_reply(&mut services, &start, &req_parallel).await;
        let (slices_after_2, table_hits_after_2, filtered_clones) = crate::state::with_state(|s| {
          let c = |k: &str| s.refusals.get(k).copied().unwrap_or(0);
          (
            c(PARTIAL_PARALLEL_SLICES),
            c(pack_table::PACK_ORDER_TABLE_HITS),
            c(WHOLE_REPO_FILTERED_CLONES),
          )
        })
        .unwrap();

        let _ = pack_table::evict_all();
        let cached_after_evict = pack_table::cached_bytes();
        let budget_after_evict = crate::state::with_state(|s| s.store.budget.committed()).unwrap();
        let (_, wire_serial) =
          drive_upload_exchange_reply(&mut services, &start, &req_serial).await;

        LivePartialCheck {
          fixed_len_1,
          wire_1,
          fixed_len_2,
          wire_2,
          wire_serial,
          slices_after_1,
          slices_after_2,
          table_hits_after_1,
          table_hits_after_2,
          filtered_clones,
          cached_during,
          cached_after_evict,
          budget_before,
          budget_after_evict,
        }
      },
      std::time::Duration::from_nanos(crate::daemon::OBSERVE_BUDGET_NS.saturating_mul(2)),
    );
    daemon.stop();

    assert_live_partial_wire_framing(&check);
    assert_live_partial_counters(&check);
    assert_live_partial_budget(&check);
    assert_live_partial_pack_matches_serial(&check);
  }

  /// Final-tree delta encoding variant for multi-wave late-delta regression tests.
  #[derive(Clone, Copy, Debug, PartialEq, Eq)]
  enum DeltaLinkVariant {
    CanonicalOfs,
    InPackRef,
    NonCanonicalSizeOfs,
  }

  /// Encodes an `OFS_DELTA` header with a valid non-canonical trailing-zero size varint (1 byte
  /// longer than `entry::written_len`, accepted by Git's `entry::read`).
  fn write_non_canonical_ofs_delta_header(
    base_offset: u64,
    at: u64,
    delta_len: u64,
    out: &mut Vec<u8>,
  ) {
    let mut canonical = Vec::new();
    let hdr = Header {
      representation: Representation::OfsDelta { base: base_offset },
      size: delta_len,
    };
    entry::write(hdr, at, &mut canonical).unwrap();
    let size_end = canonical
      .iter()
      .position(|&b| b & 0x80 == 0)
      .expect("size varint terminator")
      + 1;
    out.extend_from_slice(&canonical[..size_end]);
    if let Some(last) = out.last_mut() {
      *last |= 0x80;
    }
    out.push(0x00);
    out.extend_from_slice(&canonical[size_end..]);
  }

  /// Builds a multi-wave single-pack history (`trees` whole trees of `tree_bytes` + 1 final delta
  /// tree against tree 0 + commits + 1 excluded blob) exercising late-wave delta verification.
  fn build_multi_wave_tree_history(
    trees: usize,
    tree_bytes: usize,
    variant: DeltaLinkVariant,
  ) -> (Vec<u8>, ObjectId, usize) {
    let blob = b"shared-blob-for-multi-wave-partial-test\n".to_vec();
    let blob_id = name_of(ObjectFormat::Sha1, Kind::Blob, &blob).unwrap();
    let make_row = |name: &str| {
      let mut row = b"100644 ".to_vec();
      row.extend_from_slice(name.as_bytes());
      row.push(0);
      row.extend_from_slice(blob_id.as_bytes());
      row
    };
    let pad = "p".repeat(80);
    let per_row = make_row(&format!("t0000-0000000-{pad}")).len();
    let rows = tree_bytes.div_ceil(per_row);
    let mut tree_objs: Vec<Vec<u8>> = (0..trees)
      .map(|t| {
        let mut bytes = Vec::with_capacity(rows * per_row);
        for r in 0..rows {
          bytes.extend_from_slice(&make_row(&format!("t{t:04}-{r:07}-{pad}")));
        }
        bytes
      })
      .collect();
    let tail = make_row("zz-late-delta");
    let base_tree = tree_objs[0].clone();
    let mut last_tree = base_tree.clone();
    last_tree.extend_from_slice(&tail);
    tree_objs.push(last_tree);

    let mut commits: Vec<Vec<u8>> = Vec::with_capacity(tree_objs.len());
    let mut parent: Option<ObjectId> = None;
    for tree in &tree_objs {
      let tree_id = name_of(ObjectFormat::Sha1, Kind::Tree, tree).unwrap();
      let parent_line = parent.map_or(String::new(), |p| format!("parent {p}\n"));
      let commit = format!(
        "tree {tree_id}\n{parent_line}author A <a@b> 1700000000 +0000\ncommitter A <a@b> 1700000000 +0000\n\nc\n"
      )
      .into_bytes();
      parent = Some(name_of(ObjectFormat::Sha1, Kind::Commit, &commit).unwrap());
      commits.push(commit);
    }

    let total_entries = commits.len() + tree_objs.len() + 1;
    let mut pack = Vec::new();
    write_pack_header(u32::try_from(total_entries).unwrap(), &mut pack);
    for commit in commits.iter().rev() {
      let at = to_u64(pack.len());
      let hdr = Header {
        representation: Representation::Whole(Kind::Commit),
        size: to_u64(commit.len()),
      };
      entry::write(hdr, at, &mut pack).unwrap();
      pack.extend_from_slice(&test_zlib_stored(commit));
    }
    let mut first_tree_offset = 0_u64;
    for (idx, tree) in tree_objs[..trees].iter().enumerate() {
      let at = to_u64(pack.len());
      if idx == 0 {
        first_tree_offset = at;
      }
      let hdr = Header {
        representation: Representation::Whole(Kind::Tree),
        size: to_u64(tree.len()),
      };
      entry::write(hdr, at, &mut pack).unwrap();
      pack.extend_from_slice(&test_zlib_stored(tree));
    }
    let delta = test_append_delta(base_tree.len(), base_tree.len(), &tail);
    let delta_at = to_u64(pack.len());
    match variant {
      DeltaLinkVariant::CanonicalOfs => {
        let hdr = Header {
          representation: Representation::OfsDelta {
            base: first_tree_offset,
          },
          size: to_u64(delta.len()),
        };
        entry::write(hdr, delta_at, &mut pack).unwrap();
      }
      DeltaLinkVariant::InPackRef => {
        let hdr = Header {
          representation: Representation::RefDelta {
            base: name_of(ObjectFormat::Sha1, Kind::Tree, &base_tree).unwrap(),
          },
          size: to_u64(delta.len()),
        };
        entry::write(hdr, delta_at, &mut pack).unwrap();
      }
      DeltaLinkVariant::NonCanonicalSizeOfs => {
        write_non_canonical_ofs_delta_header(
          first_tree_offset,
          delta_at,
          to_u64(delta.len()),
          &mut pack,
        );
      }
    }
    pack.extend_from_slice(&test_zlib_stored(&delta));
    let blob_at = to_u64(pack.len());
    let blob_hdr = Header {
      representation: Representation::Whole(Kind::Blob),
      size: to_u64(blob.len()),
    };
    entry::write(blob_hdr, blob_at, &mut pack).unwrap();
    pack.extend_from_slice(&test_zlib_stored(&blob));

    let mut hasher = Hasher::pack_checksum(ObjectFormat::Sha1);
    hasher.update(&pack);
    let sum = hasher.finish().unwrap();
    pack.extend_from_slice(sum.as_bytes());
    let kept_objects = commits.len() + tree_objs.len();
    (pack, parent.unwrap(), kept_objects)
  }

  /// Pushes `pack` onto a fresh stored daemon and returns `(store, daemon, repository)`.
  fn push_raw_pack_on_daemon(
    name: &str,
    pack: &[u8],
    tip: ObjectId,
  ) -> (
    crate::test_store::TestStore,
    crate::Daemon,
    slates_db::catalog::RepositoryId,
  ) {
    let (store, daemon) = crate::test_store::audit_daemon_stored();
    let repository = crate::git_push::tests::git_repository_on(&daemon, name);
    let mut request = Vec::new();
    let zero = "0".repeat(40);
    let line = format!("{zero} {tip} refs/heads/main\0report-status ofs-delta\n");
    pktline::write(Packet::Data(line.as_bytes()), &mut request).unwrap();
    pktline::write(Packet::Flush, &mut request).unwrap();
    request.extend_from_slice(pack);
    let _ = crate::git_push::tests::pushed_on(&daemon, repository, &request);
    (store, daemon, repository)
  }

  /// Outcome of one live `UploadServices` + `HttpExchange::reply_into` filtered clone.
  #[derive(Debug)]
  struct CloneRun {
    fixed_len: Option<u64>,
    sent: usize,
    ok: bool,
    slices: u64,
    table_hits: u64,
    unpacked_objects: Option<usize>,
  }

  /// Drains `HttpExchange::reply_into` into `wire`, returning `true` if the stream finished cleanly.
  async fn drain_exchange_reply_into<E: HttpExchange>(ex: &mut E) -> (bool, Vec<u8>) {
    let mut wire = Vec::new();
    let mut scratch = Vec::new();
    loop {
      match HttpExchange::reply_into(
        ex,
        &mut scratch,
        crate::vcs_http::ClientGone::never(),
        |chunk| wire.extend_from_slice(chunk),
      )
      .await
      {
        Ok(true) => slates_rt::futures::yield_now().await,
        Ok(false) => return (true, wire),
        Err(_) => return (false, wire),
      }
    }
  }

  /// Executes one live `UploadServices` filtered clone over `HttpExchange::reply_into`.
  async fn run_filtered_clone_once(
    repository: slates_db::catalog::RepositoryId,
    request: &[u8],
  ) -> CloneRun {
    let record = crate::state::with_state(|s| {
      s.db
        .partition()
        .repositories()
        .repository(repository)
        .cloned()
        .expect("repo")
    })
    .unwrap();
    let owner = crate::git_push::tests::owner();
    let start = Start {
      repository: &record,
      principal: &owner,
      service: Service::UploadPack,
      version: Version::V2,
      advertise: false,
      allow_fixed_reply: true,
    };
    let get_cnt =
      |k: &str| crate::state::with_state(|s| s.refusals.get(k).copied().unwrap_or(0)).unwrap();
    let slices_before = get_cnt(PARTIAL_PARALLEL_SLICES);
    let hits_before = get_cnt(pack_table::PACK_ORDER_TABLE_HITS);
    let mut services = UploadServices::new(ShardStores, 256 << 10, 5_000_000_000);
    let mut ex = services.start(&start).unwrap();
    ex.run_body_bytes(request).await.unwrap();
    let ended = ex.run_body_end().await;
    let fixed_len = HttpExchange::fixed_reply_len(&ex);
    let (ok, wire) = if ended.is_ok() {
      drain_exchange_reply_into(&mut ex).await
    } else {
      (false, Vec::new())
    };
    drop(ex);
    let complete = ok && fixed_len.is_none_or(|len| len == to_u64(wire.len()));
    let unpacked_objects = complete.then(|| {
      let pack = extract_pack_from_v2_wire(&wire);
      slates_git::unpack::read_whole(
        &pack,
        ObjectFormat::Sha1,
        &slates_git::unpack::NoIndex,
        &mut Admission::new(u64::MAX),
      )
      .map(|u| u.objects.len())
      .unwrap_or(0)
    });
    CloneRun {
      fixed_len,
      sent: wire.len(),
      ok,
      slices: get_cnt(PARTIAL_PARALLEL_SLICES) - slices_before,
      table_hits: get_cnt(pack_table::PACK_ORDER_TABLE_HITS) - hits_before,
      unpacked_objects,
    }
  }

  /// Verifies live `plan_budget` charge and 0-byte leak on stream drop for `repository`.
  async fn verify_plan_budget_live_and_release(
    repository: slates_db::catalog::RepositoryId,
  ) -> (bool, u64) {
    let info = ShardStores
      .lend_objects(repository, |served, _| {
        slates_git::store::single_pack_partial_info(served.repository)
      })
      .flatten()
      .expect("single pack");
    let mut wanted = Positions::new();
    for pos in 0..info.entry_count.saturating_sub(1) {
      wanted.insert(pos);
    }
    let seed = PartialPackSeed {
      pack_id: info.pack_id,
      pack_len: info.pack_len,
      entry_count: info.entry_count,
      format: info.format,
      wanted,
      whole_repo_filtered: true,
    };
    let unreserved = || {
      crate::state::with_state(|s| {
        s.store
          .budget
          .admittable()
          .saturating_add(s.store.budget.retained())
      })
      .unwrap()
    };
    let before = unreserved();
    let stream = try_start_partial_pack_parallel(
      repository,
      &seed,
      (b"000dpackfile\n", core::num::NonZeroUsize::new(65_515)),
      |visit| {
        let _ = ShardStores.lend_objects(repository, |served, _| {
          visit(served.repository, served.store);
        });
      },
    )
    .await
    .unwrap()
    .expect("canonical OFS pack starts parallel stream");
    let expected_plan_bytes =
      measure_plan_heap_bytes(&stream.plan, &stream.remaining_slices).unwrap();
    let during = unreserved();
    let charged = expected_plan_bytes > 0 && before.saturating_sub(during) >= expected_plan_bytes;
    drop(stream);
    let after = unreserved();
    (charged, before.saturating_sub(after))
  }

  /// Asserts canonical multi-wave `OFS_DELTA` clone invariants (`Content-Length`, slices, hits).
  fn assert_canonical_clone_run(name: &str, idx: usize, run: &CloneRun) {
    assert_eq!(
      run.fixed_len,
      Some(to_u64(run.sent)),
      "{name} clone #{}: canonical multi-wave OFS_DELTA must latch exact Content-Length",
      idx + 1
    );
    assert!(
      run.slices > 1,
      "{name} clone #{}: control must execute multi-wave parallel slices: {run:?}",
      idx + 1
    );
    if !idx.is_multiple_of(2) {
      assert!(
        run.table_hits >= 1,
        "{name} clone #{}: warm clone must hit cached PackOrderTable",
        idx + 1
      );
    }
  }

  /// Asserts one clone run matches expected `200 OK`, object count, and pre-emit fallback /
  /// `Content-Length` latch contract for `variant`.
  fn assert_clone_run_contract(
    name: &str,
    idx: usize,
    run: &CloneRun,
    variant: DeltaLinkVariant,
    expected_objects: usize,
  ) {
    assert!(
      run.ok,
      "{name} clone #{}: must complete 200 OK: {run:?}",
      idx + 1
    );
    assert_eq!(
      run.unpacked_objects,
      Some(expected_objects),
      "{name} clone #{}: must unpack all {expected_objects} objects: {run:?}",
      idx + 1
    );
    if variant == DeltaLinkVariant::CanonicalOfs {
      assert_canonical_clone_run(name, idx, run);
    } else {
      assert!(
        run.fixed_len.is_none(),
        "{name} clone #{}: late-wave REF_DELTA/non-canonical header must fall back BEFORE latching Content-Length: {run:?}",
        idx + 1
      );
    }
  }

  /// Pins shard admittable to `keep_budget`, runs cold -> warm -> evict -> cold -> warm clones,
  /// and asserts exact `200 OK`, `Content-Length`, object completeness, and `plan_budget` hygiene.
  fn assert_four_clone_cycle(name: &str, variant: DeltaLinkVariant, keep_budget: u64) {
    let (pack, tip, expected_objects) = build_multi_wave_tree_history(24, 256 << 10, variant);
    let (_store, daemon, repository) = push_raw_pack_on_daemon(name, &pack, tip);
    let req = v2_filtered_fetch_req(tip, true);
    let (clones, plan_charged_live, budget_leak) = crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let _ = pack_table::evict_all();
        let pinned = crate::state::with_state(|s| {
          let take = s.store.budget.admittable().saturating_sub(keep_budget);
          s.store.grow(take).expect("pin");
          take
        })
        .unwrap();
        let r1 = run_filtered_clone_once(repository, &req).await;
        let r2 = run_filtered_clone_once(repository, &req).await;
        let _ = pack_table::evict_all();
        let r3 = run_filtered_clone_once(repository, &req).await;
        let r4 = run_filtered_clone_once(repository, &req).await;
        let runs = [r1, r2, r3, r4];
        let (plan_charged_live, budget_leak) = if variant == DeltaLinkVariant::CanonicalOfs {
          verify_plan_budget_live_and_release(repository).await
        } else {
          (true, 0)
        };
        let _ = pack_table::evict_all();
        crate::state::with_state(|s| {
          s.store
            .budget
            .release(slates_mem::budget::Reservation { bytes: pinned });
        });
        (runs, plan_charged_live, budget_leak)
      },
      std::time::Duration::from_secs(180),
    );
    daemon.stop();

    assert!(
      plan_charged_live,
      "{name}: plan memory must be charged to ShardBudget while live"
    );
    assert_eq!(
      budget_leak, 0,
      "{name}: dropping PartialPackParallel must leak 0 plan_budget bytes"
    );
    for (idx, run) in clones.iter().enumerate() {
      assert_clone_run_contract(name, idx, run, variant, expected_objects);
    }
  }

  /// Runs 4 concurrent unpinned clones against an in-pack late-wave `REF_DELTA` repo on one shard
  /// and asserts every clone finishes whole.
  fn assert_concurrent_unpinned_ref_delta_clones() {
    let (pack, tip, expected_objects) =
      build_multi_wave_tree_history(24, 256 << 10, DeltaLinkVariant::InPackRef);
    let (_store, daemon, repository) =
      push_raw_pack_on_daemon("w13-2-a2-late-ref-conc", &pack, tip);
    let req = v2_filtered_fetch_req(tip, true);
    let runs = crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let (tx, rx) = std::sync::mpsc::channel();
        for _ in 0..4 {
          let (req_c, tx_c) = (req.clone(), tx.clone());
          let task = slates_rt::futures::spawn(async move {
            let _ = tx_c.send(run_filtered_clone_once(repository, &req_c).await);
          })
          .unwrap();
          slates_rt::futures::detach(task).unwrap();
        }
        drop(tx);
        let mut out = Vec::with_capacity(4);
        while out.len() < 4 {
          match rx.try_recv() {
            Ok(run) => out.push(run),
            Err(std::sync::mpsc::TryRecvError::Empty) => slates_rt::futures::yield_now().await,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => break,
          }
        }
        out
      },
      std::time::Duration::from_secs(180),
    );
    daemon.stop();
    assert_eq!(runs.len(), 4);
    for (idx, run) in runs.iter().enumerate() {
      assert!(
        run.ok && run.unpacked_objects == Some(expected_objects),
        "concurrent unpinned clone #{idx} must finish whole: {run:?}"
      );
    }
  }

  /// W13.2-A2 R1 P2 Blocker + P3 `plan_budget` regression test:
  /// 1) Multi-wave pack with an in-pack `REF_DELTA` in Wave 2+ falls back cleanly to serial
  ///    `loose()` BEFORE latching `Content-Length`, delivering 100% of objects with `200 OK` on
  ///    cold cache, cached hit, post-eviction cold rebuild, AND 4-way concurrent unpinned clones.
  /// 2) Multi-wave pack with a non-canonical size varint `OFS_DELTA` in Wave 2+ falls back cleanly
  ///    BEFORE latching `Content-Length` across cold, warm, and post-eviction clones.
  /// 3) Multi-wave control pack with canonical `OFS_DELTA` streams in parallel (`slices > 1`),
  ///    latches exact `Content-Length`, caches `delta_verified` across repeat clones, and charges
  ///    + releases `plan_budget` cleanly with zero leak.
  #[test]
  fn late_wave_ref_delta_falls_back_pre_emit_before_content_length_latch() {
    /// Shape: 4 MiB shard budget pin forcing the 6.3 MiB history across multiple waves.
    const PIN_4_MIB: u64 = 4 << 20;
    assert_four_clone_cycle("w13-2-a2-late-ref", DeltaLinkVariant::InPackRef, PIN_4_MIB);
    assert_four_clone_cycle(
      "w13-2-a2-late-noncanon",
      DeltaLinkVariant::NonCanonicalSizeOfs,
      PIN_4_MIB,
    );
    assert_four_clone_cycle(
      "w13-2-a2-late-ofs-ctrl",
      DeltaLinkVariant::CanonicalOfs,
      PIN_4_MIB,
    );
    assert_concurrent_unpinned_ref_delta_clones();
  }

  /// Independent quadratic brute-force reference oracle for [`clip_extents_for_ranges`].
  fn brute_force_clip_extents(
    wave_extents: &[VerifiedExtent],
    ranges: &[(u64, u64)],
  ) -> Vec<VerifiedExtent> {
    let mut out: Vec<VerifiedExtent> = Vec::new();
    for &(req_start, req_end) in ranges {
      for extent in wave_extents {
        let Some(clipped) = clip_verified_extent(extent, req_start, req_end) else {
          continue;
        };
        push_deduped_clipped(&mut out, clipped).unwrap();
      }
    }
    out
  }

  /// Builds synthetic `KeyedBlocks` extents covering `blocks` consecutive blocks starting at
  /// `first_block`.
  fn synthetic_keyed_extent(first_block: u64, blocks: usize) -> VerifiedExtent {
    let piece = PIECE_BYTES;
    VerifiedExtent {
      payload_offset: 0,
      payload_len: u64::MAX / 2,
      log_offset: first_block * to_u64(piece),
      read_len: blocks * piece,
      auth: ExtentAuth::KeyedBlocks {
        first_block,
        digests: (0..blocks)
          .map(|i| [u8::try_from(i & 0xff).unwrap(); 32])
          .collect(),
      },
      copies: vec![ExtentCopy {
        span_index: 0,
        extent_offset: 0,
        flat_offset: 0,
        len: blocks * piece,
      }],
    }
  }

  /// Asserts `clip_extents_for_ranges` matches the brute-force oracle on tricky multi-block,
  /// boundary-spanning, and `SinglePiece` shapes.
  fn assert_clip_extents_oracle_cases() {
    let piece = to_u64(PIECE_BYTES);
    let tricky_extents = [
      synthetic_keyed_extent(0, 4),
      synthetic_keyed_extent(4, 2),
      synthetic_keyed_extent(10, 3),
    ];
    let tricky_ranges = [
      (10, 200),
      (500, 900),
      (2 * piece + 100, 2 * piece + 400),
      (4 * piece - 50, 4 * piece + 50),
      (10 * piece + 1, 12 * piece + 500),
    ];
    let got_tricky = clip_extents_for_ranges(&tricky_extents, &tricky_ranges).unwrap();
    let expected_tricky = brute_force_clip_extents(&tricky_extents, &tricky_ranges);
    assert_eq!(got_tricky.len(), expected_tricky.len());
    for (g, e) in got_tricky.iter().zip(expected_tricky.iter()) {
      assert_eq!((g.log_offset, g.read_len), (e.log_offset, e.read_len));
    }

    let single = make_verified_extents(b"small pack payload for single piece clip");
    let single_ranges = [(0, 10), (12, 20), (25, 35)];
    let got_single = clip_extents_for_ranges(&single, &single_ranges).unwrap();
    assert_eq!(got_single.len(), 1);
  }

  /// W13.2-A2 R1 P4 fix: proves [`clip_extents_for_ranges`] matches a brute-force reference oracle
  /// across overlapping, multi-block, cross-extent, and `SinglePiece` shapes AND runs in strict
  /// `O(N + M)` linear steps on 8,000 ranges over 8,000 extents (`steps <= N + M`, vs `64,000,000`
  /// quadratic).
  #[test]
  fn clip_extents_for_ranges_linear_merge_on_8000_ranges() {
    assert_clip_extents_oracle_cases();

    let piece = to_u64(PIECE_BYTES);
    /// Shape: 8,000 disjoint ranges matching R1's quadratic regression repro.
    const RANGE_COUNT: usize = 8_000;
    let extents: Vec<VerifiedExtent> = (0..RANGE_COUNT)
      .map(|idx| synthetic_keyed_extent(to_u64(idx * 3), 1))
      .collect();
    let ranges: Vec<(u64, u64)> = (0..RANGE_COUNT)
      .map(|idx| {
        let start = to_u64(idx * 3) * piece + 100;
        (start, start + 300)
      })
      .collect();
    let (clipped, steps) = clip_extents_for_ranges_counted(&extents, &ranges).unwrap();
    assert_eq!(clipped.len(), RANGE_COUNT);
    assert!(
      steps <= extents.len() + ranges.len(),
      "clip_extents_for_ranges must stay O(N + M): steps={steps} > {}",
      extents.len() + ranges.len()
    );
    for (idx, ext) in clipped.iter().enumerate() {
      assert_eq!(ext.log_offset, to_u64(idx * 3) * piece);
      assert_eq!(ext.read_len, PIECE_BYTES);
    }
  }

  /// Builds synthetic interleaved `(Tree 300 B, Blob 30 KiB)` pack metadata spanning `> 5 GiB`.
  fn build_interleaved_over_4gib_metas(pairs: usize) -> (Vec<PackEntryMeta>, Positions, u64) {
    let mut at = PACK_HEADER_LEN;
    let mut metas = Vec::with_capacity(pairs * 2);
    let mut wanted = Positions::new();
    for _ in 0..pairs {
      for (kind, len) in [(Kind::Tree, 300_u32), (Kind::Blob, 30_u32 << 10)] {
        let position = u32::try_from(metas.len()).unwrap();
        if kind == Kind::Tree {
          wanted.insert(u64::from(position));
        }
        metas.push(PackEntryMeta {
          offset: at,
          raw_len: len,
          obj_len: u64::from(len),
          position,
          base_position: NO_BASE_POSITION,
          kind: kind.pack_number(),
          delta_verified: true,
          crc32: 0,
        });
        at += u64::from(len);
      }
    }
    (metas, wanted, at)
  }

  /// Verifies pre-emit `StoreError::Sizing` maps to `FallbackPreEmit` while post-emit remains
  /// terminal `Unavailable`.
  async fn check_sizing_fallback_modes(
    disk: &StoreHandle,
    max_extent_bytes: usize,
  ) -> (bool, bool) {
    let oversized_places = vec![
      Place {
        payload: [7_u8; 32],
        offset: 0,
        len: u64::from(u32::MAX),
      },
      Place {
        payload: [7_u8; 32],
        offset: u64::from(u32::MAX),
        len: 64,
      },
    ];
    let over_total = u64::from(u32::MAX) + 64;
    let pre = plan_partial_wave_spans(
      disk,
      oversized_places.clone(),
      over_total,
      max_extent_bytes,
      false,
    )
    .await;
    let mid =
      plan_partial_wave_spans(disk, oversized_places, over_total, max_extent_bytes, true).await;
    (
      matches!(pre, Err(DirectStepError::FallbackPreEmit)),
      matches!(
        mid,
        Err(DirectStepError::Terminal(DirectPackSlabError::Unavailable))
      ),
    )
  }

  /// W13.2-A2 R1 P3 fix: proves every partial slice and every wave popped by `pop_wave_slices`
  /// caps its planned source-extent bytes strictly `<= MAX_PLAN_SEGMENT_BYTES < u32::MAX` even on
  /// a 5.58 GB interleaved pack (180,000 trees × 300 B interleaved with 30 KiB blobs), AND proves
  /// `plan_partial_wave_spans` maps any pre-emit `StoreError::Sizing` to `FallbackPreEmit`.
  #[test]
  fn wave_source_bytes_capped_below_u32_max_and_pre_emit_sizing_falls_back() {
    let (metas, wanted, at) = build_interleaved_over_4gib_metas(180_000);
    let max_pos = u32::try_from(metas.len() - 1).unwrap();
    let plan = filter_and_plan_entries(&metas, max_pos, false, &wanted, ObjectFormat::Sha1)
      .expect("5.58 GB interleaved metadata plans cleanly");
    let workers = crate::bulk_pool::worker_count().max(1);
    let target = derived_partial_slice_bytes(plan.output_pack_len, workers).get();
    let slices = partition_partial_slices(&plan, target);
    assert!(slices.len() > 1);
    for span in &slices {
      assert!(
        span.src_bytes <= MAX_PLAN_SEGMENT_BYTES && span.src_bytes < u64::from(u32::MAX),
        "each slice src_bytes must stay strictly below u32::MAX: {}",
        span.src_bytes
      );
    }

    let (_store, daemon) = crate::test_store::audit_daemon_stored();
    let repository = crate::git_push::tests::git_repository_on(&daemon, "w13-2-a2-4gib");
    let (waves_checked, pre_emit_sizing_fell_back, mid_stream_sizing_terminal) =
      crate::test_store::run_on_first(
        &daemon,
        move || async move {
          let disk = crate::state::with_state(|s| s.vcs_disk.clone())
            .flatten()
            .unwrap();
          let max_extent_bytes = crate::vcs_store::parallel_read::derived_extent_bytes(
            plan.output_pack_len,
            workers,
            None,
          )
          .map(|d| d.get())
          .unwrap_or(PIECE_BYTES);
          let mut stream = PartialPackParallel {
            disk: disk.clone(),
            table_key: PackTableKey {
              owner: crate::state::current_owner().unwrap(),
              repository,
              pack: ContentId::of(b"5.58 GB synthetic pack"),
              pack_len: at + 20,
              entry_count: to_u64(metas.len()),
            },
            identity: [7_u8; 32],
            format: ObjectFormat::Sha1,
            whole_repo_filtered: true,
            band_packet_cap: core::num::NonZeroUsize::new(65_515),
            pending_head: Vec::new(),
            max_extent_bytes,
            plan,
            remaining_slices: slices.into(),
            hasher: Some(Hasher::pack_checksum(ObjectFormat::Sha1)),
            reader: None,
            ready_slabs: VecDeque::new(),
            plan_budget: ShardBudgetGuard::empty(),
            emitted_any: false,
          };
          let mut waves = 0_usize;
          while !stream.remaining_slices.is_empty() {
            let wave = stream.pop_wave_slices();
            assert!(!wave.is_empty());
            let built = build_wave_places(&stream.plan, &wave, stream.identity, max_extent_bytes)
              .expect("every popped wave must fit under MAX_PLAN_SEGMENT_BYTES");
            assert!(
              built.total_bytes <= MAX_PLAN_SEGMENT_BYTES
                && built.total_bytes < u64::from(u32::MAX),
              "wave {waves} source bytes {} must stay < u32::MAX",
              built.total_bytes
            );
            waves += 1;
          }
          let (pre_fell_back, mid_terminal) =
            check_sizing_fallback_modes(&disk, max_extent_bytes).await;
          (waves, pre_fell_back, mid_terminal)
        },
        std::time::Duration::from_secs(120),
      );
    daemon.stop();
    assert!(
      waves_checked >= 2,
      "5.58 GB pack must split across >= 2 bounded waves"
    );
    assert!(
      pre_emit_sizing_fell_back,
      "pre-emit StoreError::Sizing must return FallbackPreEmit, never 503"
    );
    assert!(
      mid_stream_sizing_terminal,
      "post-emit StoreError::Sizing must remain terminal Unavailable"
    );
  }

  /// Builds a wide single-pack repo (`blobs` tiny blobs + 1 tree + 1 commit) for cooperative
  /// `PackOrderTable` build pacing tests.
  fn build_wide_blob_pack(blobs: usize) -> (Vec<u8>, ObjectId) {
    let contents: Vec<Vec<u8>> = (0..blobs)
      .map(|b| format!("wide-blob-{b:07}\n").into_bytes())
      .collect();
    let ids: Vec<ObjectId> = contents
      .iter()
      .map(|c| name_of(ObjectFormat::Sha1, Kind::Blob, c).unwrap())
      .collect();
    let mut tree = Vec::new();
    for (idx, blob_id) in ids.iter().enumerate() {
      tree.extend_from_slice(format!("100644 f{idx:07}").as_bytes());
      tree.push(0);
      tree.extend_from_slice(blob_id.as_bytes());
    }
    let tree_id = name_of(ObjectFormat::Sha1, Kind::Tree, &tree).unwrap();
    let commit = format!(
      "tree {tree_id}\nauthor A <a@b> 1700000000 +0000\ncommitter A <a@b> 1700000000 +0000\n\nc\n"
    )
    .into_bytes();
    let commit_id = name_of(ObjectFormat::Sha1, Kind::Commit, &commit).unwrap();
    let mut pack = Vec::new();
    write_pack_header(u32::try_from(blobs + 2).unwrap(), &mut pack);
    for (kind, body) in [(Kind::Commit, &commit), (Kind::Tree, &tree)] {
      let at = to_u64(pack.len());
      entry::write(
        Header {
          representation: Representation::Whole(kind),
          size: to_u64(body.len()),
        },
        at,
        &mut pack,
      )
      .unwrap();
      pack.extend_from_slice(&test_zlib_stored(body));
    }
    for body in &contents {
      let at = to_u64(pack.len());
      entry::write(
        Header {
          representation: Representation::Whole(Kind::Blob),
          size: to_u64(body.len()),
        },
        at,
        &mut pack,
      )
      .unwrap();
      pack.extend_from_slice(&test_zlib_stored(body));
    }
    let mut hasher = Hasher::pack_checksum(ObjectFormat::Sha1);
    hasher.update(&pack);
    pack.extend_from_slice(hasher.finish().unwrap().as_bytes());
    (pack, commit_id)
  }

  /// Verifies [`pack_table::sort_entries_cooperative`] matches `sort_unstable_by_key` across empty,
  /// singleton, sorted, reverse-sorted, all-duplicate, and 2,048 pseudo-random inputs.
  async fn verify_cooperative_sort_oracle() -> bool {
    let make_meta = |off: u64, pos: u32| PackEntryMeta {
      offset: off,
      raw_len: 10,
      obj_len: 10,
      position: pos,
      base_position: NO_BASE_POSITION,
      kind: Kind::Blob.pack_number(),
      delta_verified: true,
      crc32: 0,
    };
    let mut rng = 0x9e37_79b9_7f4a_7c15_u64;
    let mut random_case = Vec::with_capacity(2_048);
    for idx in 0..2_048_u32 {
      rng = rng.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
      random_case.push(make_meta((rng >> 16) % 100_000, idx));
    }
    let cases = [
      Vec::new(),
      vec![make_meta(42, 0)],
      (0..64_u32)
        .map(|i| make_meta(u64::from(i) * 16, i))
        .collect(),
      (0..64_u32)
        .rev()
        .map(|i| make_meta(u64::from(i) * 16, i))
        .collect(),
      (0..128_u32).map(|i| make_meta(777, i)).collect(),
      random_case,
    ];
    let mut pace = ShardTurnPace::start();
    let mut sort_ok = true;
    for mut case in cases {
      let mut expected = case.clone();
      expected.sort_unstable_by_key(|e| e.offset);
      pack_table::sort_entries_cooperative(&mut case, &mut pace).await;
      let got_offs: Vec<u64> = case.iter().map(|e| e.offset).collect();
      let exp_offs: Vec<u64> = expected.iter().map(|e| e.offset).collect();
      sort_ok &= got_offs == exp_offs;
    }
    sort_ok
  }

  /// W13.2-A2 R1 P3 cooperative `PackOrderTable` build test:
  /// 1) Verifies zero-bloat padding layout (`size_of::<PackEntryMeta>() == 40`,
  ///    `size_of::<PlannedPartialEntry>() == 48`).
  /// 2) Verifies `sort_entries_cooperative` matches `sort_unstable_by_key` across edge cases
  ///    (empty, 1, sorted, reverse-sorted, all-duplicate, and 2,048 pseudo-random entries).
  /// 3) Spawns a peer task on Shard 0 alongside a cold 2,000-entry `plan_partial_pack_from_table`
  ///    build and proves the peer task runs BEFORE the build completes (non-vacuity for A-783
  ///    cooperative yielding).
  #[test]
  fn pack_order_table_build_yields_cooperatively_to_peer_task() {
    assert_eq!(core::mem::size_of::<PackEntryMeta>(), 40);
    assert_eq!(core::mem::size_of::<PlannedPartialEntry>(), 48);

    let (pack, tip) = build_wide_blob_pack(2_000);
    let (_store, daemon, repository) = push_raw_pack_on_daemon("w13-2-a2-coop-table", &pack, tip);
    let (peer_ran_before_finish, planned_entries, sort_oracle_ok) = crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let sort_ok = verify_cooperative_sort_oracle().await;

        // Cold cooperative build of 2,002-entry table alongside a spawned peer task on Shard 0.
        let _ = pack_table::evict_all();
        let info = ShardStores
          .lend_objects(repository, |served, _| {
            slates_git::store::single_pack_partial_info(served.repository)
          })
          .flatten()
          .expect("single pack info");
        let mut wanted = Positions::new();
        for pos in 0..info.entry_count {
          wanted.insert(pos);
        }
        let seed = PartialPackSeed {
          pack_id: info.pack_id,
          pack_len: info.pack_len,
          entry_count: info.entry_count,
          format: info.format,
          wanted,
          whole_repo_filtered: false,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let peer = slates_rt::futures::spawn(async move {
          let _ = tx.send(true);
        })
        .unwrap();
        slates_rt::futures::detach(peer).unwrap();
        let planned = plan_partial_pack_from_table(repository, &seed, |visit| {
          let _ = ShardStores.lend_objects(repository, |served, _| {
            visit(served.repository, served.store);
          });
        })
        .await;
        let peer_ran = rx.try_recv().unwrap_or(false);
        let count = planned.as_ref().map_or(0, |(_, p, _, _)| p.entries.len());
        drop(planned);
        let _ = pack_table::evict_all();
        (peer_ran, count, sort_ok)
      },
      std::time::Duration::from_secs(120),
    );
    daemon.stop();
    assert!(
      sort_oracle_ok,
      "sort_entries_cooperative must match std sort_unstable_by_key"
    );
    assert_eq!(planned_entries, 2_002);
    assert!(
      peer_ran_before_finish,
      "cooperative PackOrderTable build must yield on Shard 0 so peer task runs before finish"
    );
  }
}
