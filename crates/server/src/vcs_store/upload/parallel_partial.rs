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
  BatchCancelHandle, FdPermitBatch, HelperCancelGuard, InFlightBatchGuard, ShardBudgetGuard,
  reclaim_settled_cancellations,
};

use super::pack_table::{
  NO_BASE_POSITION, PackEntryMeta, PackOrderTable, PackTableKey, mark_has_ref_delta,
};
use super::{
  DirectStepError, ParkedReader, RESIDENT_REFUSED, ReadyWireSlab, WHOLE_REPO_FILTERED_CLONES,
  acquire_direct_budget, acquire_reader_fd_permit, direct_fd_ceiling, extent_header_slack,
  frame_extent_in_place, framed_range_wire_len, map_store_err_to_slab, to_u64,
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
  validate_closed_delta_chains(&kept, &lookup)
}

/// Validates every kept delta has `base_idx < i` in `kept`, `base.offset < entry.offset`, and
/// `raw_len > ofs_varint_len(src_dist)`.
fn validate_closed_delta_chains(
  kept: &[PackEntryMeta],
  lookup: &KeptIndexLookup,
) -> Option<PreFixpointState> {
  let mut base_kept_idx = Vec::new();
  base_kept_idx.try_reserve_exact(kept.len()).ok()?;
  let mut src_varint_len = Vec::new();
  src_varint_len.try_reserve_exact(kept.len()).ok()?;
  for (idx, entry) in kept.iter().enumerate() {
    if !entry.is_delta() {
      base_kept_idx.push(NO_BASE_POSITION);
      src_varint_len.push(0);
      continue;
    }
    let base_idx_u32 = lookup.get(entry.base_position)?;
    let base_idx = usize::try_from(base_idx_u32).ok()?;
    if base_idx >= idx {
      return None;
    }
    let base_entry = kept.get(base_idx)?;
    let src_dist = entry.offset.checked_sub(base_entry.offset)?;
    let varint = ofs_varint_len(src_dist)?;
    let varint_u8 = u8::try_from(varint).ok()?;
    if u64::from(entry.raw_len) <= u64::from(varint_u8) {
      return None;
    }
    base_kept_idx.push(base_idx_u32);
    src_varint_len.push(varint_u8);
  }
  Some(PreFixpointState {
    kept: kept.to_vec(),
    base_kept_idx,
    src_varint_len,
  })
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
    let slot_at = out_at.get_mut(idx)?;
    *slot_at = cursor;
    let base_u32 = *state.base_kept_idx.get(idx)?;
    if base_u32 != NO_BASE_POSITION {
      let base_idx = usize::try_from(base_u32).ok()?;
      let base_out = *out_at.get(base_idx)?;
      let dst_dist = cursor.checked_sub(base_out)?;
      let dst_varint = u64::try_from(ofs_varint_len(dst_dist)?).ok()?;
      let src_varint = u64::from(*state.src_varint_len.get(idx)?);
      let entry = state.kept.get(idx)?;
      let next_len_u64 = u64::from(entry.raw_len)
        .checked_sub(src_varint)?
        .checked_add(dst_varint)?;
      let next_len = u32::try_from(next_len_u64).ok()?;
      let slot_len = out_len.get_mut(idx)?;
      if *slot_len != next_len {
        *slot_len = next_len;
        changed = true;
      }
    }
    let len_now = *out_len.get(idx)?;
    cursor = cursor.checked_add(u64::from(len_now))?;
  }
  Some((cursor, changed))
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
  let count = state.kept.len();
  let mut out_at = Vec::new();
  out_at.try_reserve_exact(count).ok()?;
  out_at.resize(count, PACK_HEADER_LEN);
  let mut out_len = Vec::new();
  out_len.try_reserve_exact(count).ok()?;
  for entry in &state.kept {
    out_len.push(entry.raw_len);
  }
  let mut payload_end = PACK_HEADER_LEN;
  let mut converged = false;
  for _ in 0..MAX_OFS_VARINT_BYTES {
    let (end_off, changed) = run_fixpoint_pass(&state, &mut out_at, &mut out_len)?;
    payload_end = end_off;
    if !changed {
      converged = true;
      break;
    }
  }
  if !converged {
    return None;
  }
  let trailer_len = u64::try_from(format.raw_len()).ok()?;
  let output_pack_len = payload_end.checked_add(trailer_len)?;
  let object_count = u32::try_from(count).ok()?;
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
    planned.push(PlannedPartialEntry {
      src_offset: entry.offset,
      src_raw_len: entry.raw_len,
      src_base_offset,
      out_offset,
      dst_raw_len,
      dst_ofs_dist,
      kind: entry.kind,
      crc32: entry.crc32,
    });
  }
  Some(PartialPackPlan {
    entries: planned,
    object_count,
    output_pack_len,
  })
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

/// Partitions `plan.entries` into contiguous output slices of approximately `target_slice_bytes`.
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
  for (idx, entry) in plan.entries.iter().enumerate() {
    accum = accum.saturating_add(u64::from(entry.dst_raw_len));
    let is_last = idx.saturating_add(1) == plan.entries.len();
    if accum >= target || is_last {
      let slice_idx = slices.len();
      let include_header = slice_idx == 0;
      let out_start = if include_header {
        0_u64
      } else {
        plan
          .entries
          .get(entry_start)
          .map_or(0_u64, |first| first.out_offset)
      };
      let out_end = if is_last {
        plan.output_pack_len
      } else {
        entry
          .out_offset
          .saturating_add(u64::from(entry.dst_raw_len))
      };
      slices.push(PartialSliceSpan {
        slice_idx,
        entry_start,
        entry_end: idx.saturating_add(1),
        out_start,
        out_end,
        include_header,
        include_trailer: is_last,
      });
      entry_start = idx.saturating_add(1);
      accum = 0;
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

/// Collects clipped, deduplicated, strictly ascending `VerifiedExtent`s covering all `ranges`
/// from `wave_extents`.
pub(crate) fn clip_extents_for_ranges(
  wave_extents: &[VerifiedExtent],
  ranges: &[(u64, u64)],
) -> Option<Vec<VerifiedExtent>> {
  let mut out: Vec<VerifiedExtent> = Vec::new();
  for &(req_start, req_end) in ranges {
    for extent in wave_extents {
      let Some(mut clipped) = clip_verified_extent(extent, req_start, req_end) else {
        continue;
      };
      // Trim any leading blocks already covered by the previous clipped extent in this slice.
      if let Some(prev) = out.last() {
        let prev_end = prev
          .log_offset
          .checked_sub(prev.payload_offset)?
          .checked_add(to_u64(prev.read_len))?;
        let clip_start = clipped.log_offset.checked_sub(clipped.payload_offset)?;
        let clip_end = clip_start.checked_add(to_u64(clipped.read_len))?;
        if clip_end <= prev_end {
          continue;
        }
        if clip_start < prev_end {
          clipped = clip_verified_extent(&clipped, prev_end, clip_end)?;
        }
      }
      out.push(clipped);
    }
  }
  Some(out)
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

/// Parses an `OFS_DELTA` header, rejects `REF_DELTA` or header-length drift cleanly for pre-emit
/// fallback, writes the rewritten `OFS_DELTA` header, and copies the compressed payload verbatim.
fn rewrite_ofs_delta_entry(
  entry: PlannedPartialEntry,
  entry_bytes: &[u8],
  format: ObjectFormat,
  out: &mut Vec<u8>,
) -> Result<(), SliceAssembleError> {
  let mut unlimited = Admission::new(u64::MAX);
  let parsed = entry::read(entry_bytes, entry.src_offset, format, &mut unlimited)
    .map_err(|_| SliceAssembleError::Corrupt)?
    .ok_or(SliceAssembleError::Corrupt)?;
  let (header, src_hdr_len) = parsed;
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

/// Bounded `plan_verified_spans` RPC honoring `read_patience_ns()` and `TEST_UNANSWERED`.
async fn plan_partial_wave_spans(
  disk: &StoreHandle,
  places: Vec<Place>,
  max_bytes: u64,
  max_extent_bytes: usize,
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

/// Builds the coalesced `Place` vector and per-slice source ranges for one wave of slices.
fn build_wave_places(
  plan: &PartialPackPlan,
  wave_slices: &[PartialSliceSpan],
  identity: Identity,
  max_extent_bytes: usize,
) -> Option<(Vec<Vec<(u64, u64)>>, Vec<Place>, u64)> {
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
      places.push(Place {
        payload: identity,
        offset: start,
        len,
      });
    }
    per_slice_ranges.push(ranges);
  }
  Some((per_slice_ranges, places, total_bytes))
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

/// 13-core parallel verified partial-clone streamer coordinating `BulkPool` slice assembly,
/// deterministic `Hasher::pack_checksum`, and exact `Content-Length` in-place sideband framing.
///
/// Field drop order is load-bearing: `ready_slabs` drops before `reader` and `plan_budget`, and
/// `Drop` drains settled cancelled batches.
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
  emitted_any: bool,
}

impl Drop for PartialPackParallel {
  fn drop(&mut self) {
    self.ready_slabs.clear();
    self.remaining_slices.clear();
    self.reader = None;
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

  /// Plans, verifies, checksums, and frames the first wave of slices before HTTP headers commit.
  /// Returns `Ok(())` once Wave 1 is ready in `self.ready_slabs`, `Err(FallbackPreEmit)` on
  /// `REF_DELTA` or tight pre-emit resources (marking `has_ref_delta` when applicable), or
  /// `Err(Terminal(_))` on cryptographic/CRC32 corruption.
  pub(super) async fn prepare_first_wave(&mut self) -> Result<(), DirectStepError> {
    self.execute_next_wave().await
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

  /// Pops up to `workers.max(1)` slices bounded by half live shard budget for the next wave.
  fn pop_wave_slices(&mut self) -> Vec<PartialSliceSpan> {
    let workers = crate::bulk_pool::worker_count().max(1);
    let admittable = crate::state::with_state(|state| state.store.budget.admittable()).unwrap_or(0);
    let budget_cap = super::derived_wave_budget_cap(admittable).get();
    let mut wave = Vec::with_capacity(workers.min(self.remaining_slices.len()));
    let mut approx_peak = to_u64(self.pending_head.len());
    while wave.len() < workers {
      let Some(front) = self.remaining_slices.front() else {
        break;
      };
      let raw_span = front.out_end.saturating_sub(front.out_start);
      let slice_est = raw_span
        .saturating_mul(to_u64(crate::bulk_pool::INBOX_SLOTS))
        .max(to_u64(PIECE_BYTES));
      let next_peak = approx_peak.saturating_add(slice_est);
      if !wave.is_empty() && next_peak > budget_cap {
        break;
      }
      if let Some(span) = self.remaining_slices.pop_front() {
        approx_peak = next_peak;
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
    let (per_slice_ranges, places, total_bytes) = build_wave_places(
      &self.plan,
      &wave_slices,
      self.identity,
      self.max_extent_bytes,
    )
    .ok_or_else(|| self.fallback_or_unavailable())?;
    let verified_plan =
      plan_partial_wave_spans(&self.disk, places, total_bytes, self.max_extent_bytes).await?;
    if verified_plan.extents.is_empty() || !verified_plan.inline.is_empty() {
      drop(permits);
      return Err(self.fallback_or_unavailable());
    }
    self
      .execute_disk_wave(wave_slices, &per_slice_ranges, verified_plan, &mut permits)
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

/// Resolves or lazily builds the cached [`PackOrderTable`] and computes [`PartialPackPlan`]
/// without cloning the cached table or borrowing `ShardState` re-entrantly.
pub(crate) fn plan_partial_pack_from_table<F>(
  repository: RepositoryId,
  seed: &PartialPackSeed,
  lend_repo: F,
) -> Option<(PackTableKey, PartialPackPlan)>
where
  F: FnOnce(&mut dyn FnMut(&slates_git::store::Repository, &slates_vcs::ContentStore)),
{
  let owner = crate::state::current_owner()?;
  let key = PackTableKey {
    owner,
    repository,
    pack: seed.pack_id,
    pack_len: seed.pack_len,
    entry_count: seed.entry_count,
  };
  if let Some(planned) = super::pack_table::with_cached_table(key, |table: &PackOrderTable| {
    filter_and_plan_entries(
      table.entries(),
      table.max_position(),
      table.has_ref_delta(),
      &seed.wanted,
      seed.format,
    )
  }) {
    return planned.map(|plan| (key, plan));
  }
  let reserved = super::pack_table::try_reserve_for_build(key)?;
  let mut holder = Some(reserved);
  let mut built: Option<PackOrderTable> = None;
  let format = seed.format;
  let mut scan_cb = |repo: &slates_git::store::Repository, store: &slates_vcs::ContentStore| {
    if let Some(res) = holder.take() {
      built = res.populate(repo, store, format);
    }
  };
  lend_repo(&mut scan_cb);
  let table = built?;
  let planned = super::pack_table::insert_and_visit(table, |cached: &PackOrderTable| {
    filter_and_plan_entries(
      cached.entries(),
      cached.max_position(),
      cached.has_ref_delta(),
      &seed.wanted,
      seed.format,
    )
  })?;
  planned.map(|plan| (key, plan))
}

/// Attempts to build and verify Wave 1 of [`PartialPackParallel`] for `seed`, returning
/// `Ok(Some(stream))` once Wave 1 is cryptographically verified and ready for streaming,
/// `Ok(None)` for seamless fallback to serial `loose()`, or `Err(DirectPackSlabError)` on a
/// corrupt pack block / CRC32 mismatch.
pub(crate) async fn try_start_partial_pack_parallel<F>(
  repository: RepositoryId,
  seed: &PartialPackSeed,
  wire_spec: (&[u8], Option<core::num::NonZeroUsize>),
  lend_repo: F,
) -> Result<Option<Box<PartialPackParallel>>, DirectPackSlabError>
where
  F: FnOnce(&mut dyn FnMut(&slates_git::store::Repository, &slates_vcs::ContentStore)),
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
  let Some((table_key, plan)) = plan_partial_pack_from_table(repository, seed, lend_repo) else {
    return Ok(None);
  };
  let workers = crate::bulk_pool::worker_count();
  let slice_target = derived_partial_slice_bytes(plan.output_pack_len, workers).get();
  let slices = partition_partial_slices(&plan, slice_target);
  if slices.is_empty() {
    return Ok(None);
  }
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
    remaining_slices: slices.into(),
    hasher: Some(Hasher::pack_checksum(seed.format)),
    reader: None,
    ready_slabs: VecDeque::new(),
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
        size_bytes.push((copy_len & 0xff) as u8);
      }
      if (copy_len >> 8) & 0xff != 0 {
        cmd |= 0x20;
        size_bytes.push(((copy_len >> 8) & 0xff) as u8);
      }
      if (copy_len >> 16) & 0xff != 0 {
        cmd |= 0x40;
        size_bytes.push(((copy_len >> 16) & 0xff) as u8);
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

  /// Verifies cascading `128 -> 127` and `16_512 -> 16_511` `OFS_DELTA` shrinking across multiple
  /// slices, excluded-base pre-fixpoint rejection, `REF_DELTA` pre-emit fallback, and corrupt
  /// CRC32 refusal.
  fn assert_pure_varint_and_refusal_oracles() {
    assert_ofs_varint_boundaries();
    let seal = [0x5a_u8; slates_store::log::SEAL_BYTES];

    // Base blob (short) + excluded pad1 (~200 B -> pushes delta1 past 128) + delta1 (-> base)
    // + excluded pad2 (~17,000 B -> pushes delta2 past 16,512) + delta2 (-> delta1) + delta3 (-> base).
    let base_bytes = b"base-tree-payload-0123456789".to_vec();
    let pad1_bytes = vec![0x41_u8; 220];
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

    // Confirm source distances sit strictly above 128 and 16,512 before filtering.
    assert!(metas[2].offset - metas[0].offset >= 128);
    assert!(metas[4].offset - metas[2].offset >= 16_512);
    assert!(metas[5].offset - metas[0].offset >= 16_512);

    // Filter out pad1 (pos 1) and pad2 (pos 3), keeping base + chained deltas (0, 2, 4, 5).
    let mut wanted = Positions::new();
    for pos in [0_u64, 2, 4, 5] {
      wanted.insert(pos);
    }
    let plan = filter_and_plan_entries(&metas, 5, false, &wanted, ObjectFormat::Sha1)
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

    // Assemble across multiple slices (target_slice_bytes = 32 forces >= 3 slices!) and verify
    // assembled bytes unpack cleanly through `slates_git::unpack::read_whole`.
    let slices = partition_partial_slices(&plan, 32);
    assert!(slices.len() >= 3, "must exercise multi-slice assembly");
    let (reader, durable_end) = MemReader::from_pack(&pack);
    let extents = make_verified_extents(&pack);
    let mut assembled = Vec::new();
    let mut hasher = Hasher::pack_checksum(ObjectFormat::Sha1);
    for span in &slices {
      let entries = &plan.entries[span.entry_start..span.entry_end];
      let ranges = merge_slice_src_ranges(entries, to_u64(PIECE_BYTES));
      let clipped = clip_extents_for_ranges(&extents, &ranges).expect("clip extents");
      let raw = assemble_slice_raw_from_extents(
        &reader,
        (&seal, durable_end),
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

    // Excluded-base (`blob:limit`) fallback BEFORE fixpoint: keep pos 0 and pos 4 while excluding
    // pos 2 (delta2's base) -> `filter_and_plan_entries` MUST return `None`.
    let mut broken_wanted = Positions::new();
    broken_wanted.insert(0);
    broken_wanted.insert(4);
    assert!(
      filter_and_plan_entries(&metas, 5, false, &broken_wanted, ObjectFormat::Sha1).is_none(),
      "excluded delta base must fall back cleanly to loose() BEFORE fixpoint"
    );

    // Internal `REF_DELTA` fallback pre-emit -> `SliceAssembleError::RefDeltaOrLengthDrift`.
    let base_id = name_of(ObjectFormat::Sha1, Kind::Blob, &base_bytes).unwrap();
    let (ref_pack, ref_metas) = build_pack_and_meta(&[
      EntrySpec::Whole(Kind::Blob, &base_bytes),
      EntrySpec::Whole(Kind::Blob, &pad1_bytes),
      EntrySpec::RefDelta {
        base_idx: 0,
        base_id,
        kind: Kind::Blob,
        delta: &delta1_bytes,
        obj_len: obj1_len,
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
      (&seal, ref_durable_end),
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

    // Corrupt CRC32 bit-flip -> typed `SliceAssembleError::Corrupt`.
    let mut bad_entry = plan.entries[0];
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

        // Cold filtered clone #1 (lazy PackOrderTable build + PartialPackParallel).
        let mut ex1 = services.start(&start).unwrap();
        ex1.run_body_bytes(&req_parallel).await.unwrap();
        ex1.run_body_end().await.unwrap();
        let fixed_len_1 = HttpExchange::fixed_reply_len(&ex1);
        let mut wire_1 = Vec::new();
        while ex1.run_reply(&mut wire_1).await.unwrap() {
          slates_rt::futures::yield_now().await;
        }
        drop(ex1);
        let (slices_after_1, table_hits_after_1, cached_during) = crate::state::with_state(|s| {
          let c = |k: &str| s.refusals.get(k).copied().unwrap_or(0);
          (
            c(PARTIAL_PARALLEL_SLICES),
            c(pack_table::PACK_ORDER_TABLE_HITS),
            pack_table::cached_bytes(),
          )
        })
        .unwrap();

        // Cold filtered clone #2 (warm PackOrderTable cache hit + PartialPackParallel).
        let mut ex2 = services.start(&start).unwrap();
        ex2.run_body_bytes(&req_parallel).await.unwrap();
        ex2.run_body_end().await.unwrap();
        let fixed_len_2 = HttpExchange::fixed_reply_len(&ex2);
        let mut wire_2 = Vec::new();
        while ex2.run_reply(&mut wire_2).await.unwrap() {
          slates_rt::futures::yield_now().await;
        }
        drop(ex2);
        let (slices_after_2, table_hits_after_2, filtered_clones) = crate::state::with_state(|s| {
          let c = |k: &str| s.refusals.get(k).copied().unwrap_or(0);
          (
            c(PARTIAL_PARALLEL_SLICES),
            c(pack_table::PACK_ORDER_TABLE_HITS),
            c(WHOLE_REPO_FILTERED_CLONES),
          )
        })
        .unwrap();

        // Evict PackOrderTable cache BEFORE serial loose() -> 0 bytes cached, 0 ShardBudget leaked.
        let _ = pack_table::evict_all();
        let cached_after_evict = pack_table::cached_bytes();
        let budget_after_evict = crate::state::with_state(|s| s.store.budget.committed()).unwrap();

        // Serial loose() oracle (no ofs-delta -> bypasses PartialPackParallel).
        let mut ex_serial = services.start(&start).unwrap();
        ex_serial.run_body_bytes(&req_serial).await.unwrap();
        ex_serial.run_body_end().await.unwrap();
        let mut wire_serial = Vec::new();
        while ex_serial.run_reply(&mut wire_serial).await.unwrap() {
          slates_rt::futures::yield_now().await;
        }
        drop(ex_serial);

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
    assert!(
      check.cached_during > 0,
      "PackOrderTable must be charged to ShardBudget while resident"
    );
    assert_eq!(check.cached_after_evict, 0);
    assert_eq!(
      check.budget_after_evict, check.budget_before,
      "evicting PackOrderTable must leak 0 ShardBudget bytes"
    );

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
}
