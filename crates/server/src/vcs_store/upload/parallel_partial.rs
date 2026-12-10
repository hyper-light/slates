//! Parallel `BulkPool` slice assembly of Git clones from the packs a repository landed
//! (§4.17.2, Wave 13.2B `W13.2-A2`).
//!
//! **Why this exists.** Cold `git clone --filter=blob:none` previously walked `OrderScan` + serial
//! `StoreOwner` `loose()` on a single core (`196.4 ms` on `git/git`, `1.67x` Apache). With a cached
//! `ShardBudget`-charged [`super::pack_table::PackOrderTable`] of every pack the repository landed,
//! this module:
//! 1. Picks the `wanted` entries in landing order and then pack order, one ascending source space
//!    ([`super::pack_table`]).
//! 2. Verifies **before** fixpoint that every kept delta's base is kept and stands before it;
//!    otherwise falls back cleanly to serial `loose()`. A delta against an object of its own pack
//!    is an `OFS_DELTA`. One against an object landed before is the `REF_DELTA` of a thin pack,
//!    which is what `git push` sends: after a single incremental push the new root tree is one.
//!    Its base is already in the output, so it is written as an `OFS_DELTA` like the rest, its
//!    compressed data untouched.
//! 3. Runs a monotone output-offset fixpoint (`<= 10` passes; 2 passes in practice) giving exact
//!    output offsets, rewritten varint lengths, and exact total `Content-Length`.
//! 4. Partitions kept entries into derived `2–4 MiB` slices and fans out verified
//!    `slates_store::verify::read_and_verify_extent` (keyed BLAKE3) + `crc32fast::hash` +
//!    `OFS_DELTA` header rewrite + contiguous payload copy across all parked `BulkPool` helpers.
//! 5. Streams completed slices in deterministic order through hardware-accelerated
//!    `Hasher::pack_checksum` and in-place Git sideband-64k framing with exact `Content-Length`.
//!
//! Each reason a clone is left to `loose()` before its first byte is counted by name
//! ([`PartialRefused`]), so a path that never fires says why.

use std::collections::{BTreeMap, VecDeque};

use slates_db::catalog::RepositoryId;
use slates_git::Admission;
use slates_git::entry::{self, Header, PACK_HEADER_LEN, Representation};
use slates_git::object_name::{Hasher, ObjectFormat};
use slates_git::store::{
  PackedRepository, Positions, entry_crc32, index_pass_pays, packed_repository, write_pack_header,
};
use slates_git::upload::{PackPlan, Served};
use slates_machine::{Derived, derived};
use slates_store::owner::{OwnerError, StoreHandle};
use slates_store::staging::Identity;
use slates_store::store::{PIECE_BYTES, StoreError};
use slates_store::texts::Place;
use slates_store::verify::{
  ExtentAuth, ExtentCopy, ExtentRead, ImmutableLogReader, VerifiedExtent, VerifiedReadPlan,
  read_and_verify_extent,
};

use crate::vcs_http::git::upload::{DirectPackSlabError, DirectPackSlabStep};
use crate::vcs_store::parallel_read::{
  BatchCancelHandle, FdPermitBatch, HelperCancelGuard, InFlightBatchGuard, ParallelReadBudget,
  ShardBudgetGuard, reclaim_settled_cancellations,
};

use super::pack_table::{
  NO_BASE_POSITION, PackEntryMeta, PackOrderTable, PackTableKey, ShardTurnPace, SourcePack,
  TablePopulateError, acquire_budget_preserving, base_name, forget_table, grow_table,
  mark_deltas_verified, mark_has_ref_delta, record_table_hit, reserve_build,
  with_cached_table_uncounted,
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

/// Why a clone was left to the serial stream before its first byte.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PartialRefused {
  /// The repository's table is past its share of the room the shard could admit.
  TableRoom,
  /// The index gave no sound pack row for some position.
  TableRows,
  /// The table changed or was evicted while the rows of new packs were read.
  TableMoved,
  /// A pack holds a delta the rewrite cannot carry ([`PackOrderTable::has_ref_delta`]).
  UnfitDelta,
  /// A wanted delta's base is not wanted, as a small blob's may not be under `blob:limit`.
  OpenChain,
  /// The plan's own memory is past the shard's room.
  PlanRoom,
  /// A later slice's worst-case single-slice peak exceeds the shard's room before Wave 1 emits.
  WaveRoom,
  /// The first wave could not be read, or met an unfit delta.
  FirstWave,
}

impl PartialRefused {
  /// The reason's counter. Format: a counter name each.
  pub(crate) const fn counter(self) -> &'static str {
    match self {
      Self::TableRoom => "vcs.git.upload.partial_refused.table_room",
      Self::TableRows => "vcs.git.upload.partial_refused.table_rows",
      Self::TableMoved => "vcs.git.upload.partial_refused.table_moved",
      Self::UnfitDelta => "vcs.git.upload.partial_refused.unfit_delta",
      Self::OpenChain => "vcs.git.upload.partial_refused.open_chain",
      Self::PlanRoom => "vcs.git.upload.partial_refused.plan_room",
      Self::WaveRoom => "vcs.git.upload.partial_refused.wave_room",
      Self::FirstWave => "vcs.git.upload.partial_refused.first_wave",
    }
  }
}

/// What a clone must know to be assembled from its repository's packs, captured during
/// `ShardPacks::begin` so `Upload<L>` can plan and verify Wave 1 of [`PartialPackParallel`] before
/// latching `Content-Length`.
#[derive(Clone, Debug)]
pub(crate) struct PartialPackSeed {
  /// The packs the repository's objects lie in, and how many objects it holds.
  pub(crate) packed: PackedRepository,
  /// Wanted repository object positions for this clone.
  pub(crate) wanted: Positions,
  /// Whether negotiation took the `whole_repo_filtered` fast path (for counter parity).
  pub(crate) whole_repo_filtered: bool,
}

impl PartialPackSeed {
  /// The seed of the pack `plan` names, where assembling it can pay: it lists its objects (a run
  /// of versions needs a head the client holds, so no clone has one), its client reads an
  /// `OFS_DELTA`, and it is a clone of the whole repository or wants enough of it that the serial
  /// stream would pass over every object row too ([`index_pass_pays`]). A lazy fetch of one blob
  /// reads one row, and must never build a table of them all.
  pub(crate) fn of(served: &Served<'_>, plan: &PackPlan<'_>) -> Option<PartialPackSeed> {
    let listed = plan.direct_pack.is_none() && plan.runs.is_empty() && !plan.objects.is_empty();
    let pays = plan.whole_repo_filtered
      || index_pass_pays(plan.objects.len(), served.repository.next_position());
    if !listed || !plan.ofs_delta || !pays {
      return None;
    }
    Some(PartialPackSeed {
      packed: packed_repository(served.repository)?,
      wanted: plan.objects.clone(),
      whole_repo_filtered: plan.whole_repo_filtered,
    })
  }
}

/// One kept pack entry with verified source coordinates and converged fixpoint output geometry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PlannedPartialEntry {
  /// Byte offset in the table's source space ([`super::pack_table`]).
  pub(crate) src_offset: u64,
  /// Source raw entry byte length (header + compressed payload).
  pub(crate) src_raw_len: u32,
  /// What the source header must say of the delta's base: the base's offset in the source space, or
  /// for a [`Self::thin`] delta the leading bytes of its name ([`base_name`]); `0` for whole.
  pub(crate) src_base: u64,
  /// Converged output byte offset in the emitted partial packfile.
  pub(crate) out_offset: u64,
  /// Converged output raw entry byte length after `OFS_DELTA` varint rewrite.
  pub(crate) dst_raw_len: u32,
  /// Converged positive relative distance (`out_offset - dst_base_offset`), or `0` for whole.
  pub(crate) dst_ofs_dist: u64,
  /// Git pack object kind number (`Kind::pack_number()`).
  pub(crate) kind: u8,
  /// Whether this entry's on-disk header has already been verified as one the rewrite expects
  /// (always `true` for whole entries; fits in existing struct padding for zero extra RAM).
  pub(crate) delta_verified: bool,
  /// Whether the source header names the delta's base by object name, the base landed in a pack
  /// before this one ([`PackEntryMeta::thin`]).
  pub(crate) thin: bool,
  /// Expected CRC32 over the source raw entry bytes.
  pub(crate) crc32: u32,
}

impl PlannedPartialEntry {
  /// Whether this entry is a delta, written as an `OFS_DELTA` at its new distance.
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
  /// Precomputed maximum single-slice peak upper bound across `self.slice_idx..total_slices`
  /// (`0` until populated once by [`populate_slice_suffix_peaks`]), making tail-reserve queries
  /// `O(1)` without rescanning `remaining_slices` on every wave.
  pub(crate) suffix_peak_bytes: u64,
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
  fn new(objects: u64, entry_count: usize) -> Option<Self> {
    let dense_len = usize::try_from(objects).ok()?;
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
  /// The kept thin deltas, by their place in `kept`, each with the name its header must give its
  /// base.
  thin_names: Vec<(usize, u64)>,
  base_kept_idx: Vec<u32>,
  /// The bytes each kept delta's source header spends on naming its base.
  src_ref_len: Vec<u8>,
}

/// Validates one kept entry's delta link (`base_idx < idx`, `base.offset < entry.offset`, and an
/// entry longer than its base's reference), returning `(base_kept_idx, src_ref_len)`.
fn validate_single_kept_delta(
  kept: &[PackEntryMeta],
  lookup: &KeptIndexLookup,
  (idx, entry): (usize, &PackEntryMeta),
  format: ObjectFormat,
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
  let src_ref = if entry.thin {
    format.raw_len()
  } else {
    ofs_varint_len(src_dist)?
  };
  let src_ref = u8::try_from(src_ref).ok()?;
  if u64::from(entry.raw_len) <= u64::from(src_ref) {
    return None;
  }
  Some((base_idx_u32, src_ref))
}

/// Filters `entries` by `wanted` and verifies before fixpoint that every kept delta's transitive
/// base chain lies strictly earlier in `kept` (necessary and sufficient over strictly ascending
/// offsets). Returns `None` whenever any base is excluded, forward-referenced, or missing.
fn collect_closed_kept_entries(
  entries: &[PackEntryMeta],
  max_position: u32,
  wanted: &Positions,
  format: ObjectFormat,
) -> Option<PreFixpointState> {
  let target_count = usize::try_from(wanted.len()).ok()?;
  if target_count == 0 || u32::try_from(target_count).is_err() {
    return None;
  }
  let objects = u64::from(max_position).checked_add(1)?;
  let mut lookup = KeptIndexLookup::new(objects, entries.len())?;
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
  validate_closed_delta_chains(kept, &lookup, format)
}

/// Validates every kept delta has `base_idx < i` in `kept`, `base.offset < entry.offset`, and
/// `raw_len` past its base's reference without copying `kept`.
fn validate_closed_delta_chains(
  kept: Vec<PackEntryMeta>,
  lookup: &KeptIndexLookup,
  format: ObjectFormat,
) -> Option<PreFixpointState> {
  let mut base_kept_idx = Vec::new();
  base_kept_idx.try_reserve_exact(kept.len()).ok()?;
  let mut src_ref_len = Vec::new();
  src_ref_len.try_reserve_exact(kept.len()).ok()?;
  for entry in kept.iter().enumerate() {
    let (base_u32, src_ref) = validate_single_kept_delta(&kept, lookup, entry, format)?;
    base_kept_idx.push(base_u32);
    src_ref_len.push(src_ref);
  }
  Some(PreFixpointState {
    kept,
    thin_names: Vec::new(),
    base_kept_idx,
    src_ref_len,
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
  let src_ref = u64::from(*state.src_ref_len.get(idx)?);
  let entry = state.kept.get(idx)?;
  let next_len_u64 = u64::from(entry.raw_len)
    .checked_sub(src_ref)?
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
  let (src_base, dst_ofs_dist) = if base_u32 == NO_BASE_POSITION {
    (0_u64, 0_u64)
  } else {
    let base_idx = usize::try_from(base_u32).ok()?;
    let src_base = if entry.thin {
      state.thin_name(idx)?
    } else {
      state.kept.get(base_idx)?.offset
    };
    let dst_base = *out_at.get(base_idx)?;
    (src_base, out_offset.checked_sub(dst_base)?)
  };
  Some(PlannedPartialEntry {
    src_offset: entry.offset,
    src_raw_len: entry.raw_len,
    src_base,
    out_offset,
    dst_raw_len,
    dst_ofs_dist,
    kind: entry.kind,
    delta_verified: entry.delta_verified,
    thin: entry.thin,
    crc32: entry.crc32,
  })
}

impl PreFixpointState {
  /// The name the kept thin delta at `idx` must give its base.
  fn thin_name(&self, idx: usize) -> Option<u64> {
    let at = self
      .thin_names
      .binary_search_by_key(&idx, |(kept_idx, _)| *kept_idx)
      .ok()?;
    self.thin_names.get(at).map(|(_, name)| *name)
  }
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
  let state = collect_closed_kept_entries(entries, max_position, wanted, format)?;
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

/// Where a pass over a cached [`PackOrderTable`]'s entries stands.
#[derive(Clone, Copy, Debug, Default)]
struct TableCursor {
  segment: usize,
  entry: usize,
}

/// Outcome of scanning one cooperative A-783 slice of a cached [`PackOrderTable`].
enum CollectSliceStep {
  /// Reached this entry; yield on the shard before resuming.
  More(TableCursor),
  /// Finished scanning the cached table cleanly.
  Done,
  /// Heap reservation failed (`TryReserveError`).
  Room,
  /// Table refused (`has_ref_delta`, evicted, or position overflow).
  Abort,
}

/// Why one table entry could not be kept during cooperative filtering.
enum KeepError {
  Room,
  Abort,
}

/// The wanted entries of a table, picked in its order.
struct KeptEntries {
  kept: Vec<PackEntryMeta>,
  thin_names: Vec<(usize, u64)>,
  lookup: KeptIndexLookup,
}

impl KeptEntries {
  /// Keeps `entry`, of `segment`; returns [`KeepError::Room`] on allocation refusal or
  /// [`KeepError::Abort`] past the widths an index keeps or for an unnamed thin delta.
  fn keep(
    &mut self,
    segment: &super::pack_table::PackSegment,
    entry: PackEntryMeta,
  ) -> Result<(), KeepError> {
    let idx = self.kept.len();
    let kept_idx = u32::try_from(idx)
      .ok()
      .filter(|idx| *idx != NO_BASE_POSITION)
      .ok_or(KeepError::Abort)?;
    if entry.thin {
      let name = segment
        .thin_base_name(entry.offset)
        .ok_or(KeepError::Abort)?;
      self
        .thin_names
        .try_reserve(1)
        .map_err(|_| KeepError::Room)?;
      self.thin_names.push((idx, name));
    }
    self.kept.try_reserve(1).map_err(|_| KeepError::Room)?;
    self.lookup.insert(entry.position, kept_idx);
    self.kept.push(entry);
    Ok(())
  }
}

/// Keeps `entry` when `wanted` contains its position, mapping refusal into [`CollectSliceStep`].
fn keep_if_wanted(
  wanted: &Positions,
  segment: &super::pack_table::PackSegment,
  entry: PackEntryMeta,
  into: &mut KeptEntries,
) -> Result<(), CollectSliceStep> {
  if !wanted.contains(u64::from(entry.position)) {
    return Ok(());
  }
  into.keep(segment, entry).map_err(|err| match err {
    KeepError::Room => CollectSliceStep::Room,
    KeepError::Abort => CollectSliceStep::Abort,
  })
}

/// Scans one A-783 quantum-bounded slice of `table`'s entries from `cursor` into `into`.
fn collect_cached_kept_slice(
  table: &PackOrderTable,
  mut cursor: TableCursor,
  wanted: &Positions,
  into: &mut KeptEntries,
  pace: &ShardTurnPace,
) -> CollectSliceStep {
  if table.has_ref_delta() {
    return CollectSliceStep::Abort;
  }
  let mut scanned = 0_usize;
  while let Some(segment) = table.segments().get(cursor.segment) {
    let Some(&entry) = segment.entries().get(cursor.entry) else {
      cursor = TableCursor {
        segment: cursor.segment.saturating_add(1),
        entry: 0,
      };
      continue;
    };
    if let Err(stop) = keep_if_wanted(wanted, segment, entry, into) {
      return stop;
    }
    cursor.entry = cursor.entry.saturating_add(1);
    scanned = scanned.saturating_add(1);
    if pace.should_yield_at_stride(scanned) {
      return CollectSliceStep::More(cursor);
    }
  }
  CollectSliceStep::Done
}

/// Pre-reserves [`KeptEntries`] buffers using fallible `try_reserve_exact`.
fn reserve_kept_entries(
  (objects, entry_count): (u64, usize),
  target_count: usize,
  thin_count: usize,
) -> Result<KeptEntries, PartialRefused> {
  let lookup = KeptIndexLookup::new(objects, entry_count).ok_or(PartialRefused::PlanRoom)?;
  let mut kept = Vec::new();
  kept
    .try_reserve_exact(target_count)
    .map_err(|_| PartialRefused::PlanRoom)?;
  let mut thin_names = Vec::new();
  thin_names
    .try_reserve_exact(thin_count.min(target_count))
    .map_err(|_| PartialRefused::PlanRoom)?;
  Ok(KeptEntries {
    kept,
    thin_names,
    lookup,
  })
}

/// Cooperatively filters `key`'s cached [`PackOrderTable`] by `wanted`, dropping the cache
/// `RefCell` borrow before every A-783 shard yield.
async fn collect_closed_kept_cooperative(
  key: PackTableKey,
  wanted: &Positions,
  format: ObjectFormat,
  pace: &mut ShardTurnPace,
) -> Result<PreFixpointState, PartialRefused> {
  let target_count = usize::try_from(wanted.len()).map_err(|_| PartialRefused::PlanRoom)?;
  if target_count == 0 || u32::try_from(target_count).is_err() {
    return Err(PartialRefused::OpenChain);
  }
  let (objects, entry_count, thin_count) = with_cached_table_uncounted(key, |table| {
    (table.objects(), table.entry_count(), table.thin_count())
  })
  .ok_or(PartialRefused::TableMoved)?;
  let mut into = reserve_kept_entries((objects, entry_count), target_count, thin_count)?;
  let mut cursor = TableCursor::default();
  loop {
    let step = with_cached_table_uncounted(key, |table| {
      collect_cached_kept_slice(table, cursor, wanted, &mut into, pace)
    })
    .unwrap_or(CollectSliceStep::Abort);
    match step {
      CollectSliceStep::Done => break,
      CollectSliceStep::More(next) => {
        cursor = next;
        pace.yield_turn().await;
      }
      CollectSliceStep::Room => return Err(PartialRefused::PlanRoom),
      CollectSliceStep::Abort => return Err(PartialRefused::OpenChain),
    }
  }
  if into.kept.len() != target_count {
    return Err(PartialRefused::OpenChain);
  }
  validate_closed_delta_chains_cooperative(into, format, pace).await
}

/// Cooperatively validates closed delta chains in A-783 slices without cloning `kept`.
async fn validate_closed_delta_chains_cooperative(
  KeptEntries {
    kept,
    thin_names,
    lookup,
  }: KeptEntries,
  format: ObjectFormat,
  pace: &mut ShardTurnPace,
) -> Result<PreFixpointState, PartialRefused> {
  let mut base_kept_idx = Vec::new();
  base_kept_idx
    .try_reserve_exact(kept.len())
    .map_err(|_| PartialRefused::PlanRoom)?;
  let mut src_ref_len = Vec::new();
  src_ref_len
    .try_reserve_exact(kept.len())
    .map_err(|_| PartialRefused::PlanRoom)?;
  for (idx, entry) in kept.iter().enumerate() {
    let (base_u32, src_ref) = validate_single_kept_delta(&kept, &lookup, (idx, entry), format)
      .ok_or(PartialRefused::OpenChain)?;
    base_kept_idx.push(base_u32);
    src_ref_len.push(src_ref);
    if pace.should_yield_at_stride(idx.saturating_add(1)) {
      pace.yield_turn().await;
    }
  }
  Ok(PreFixpointState {
    kept,
    thin_names,
    base_kept_idx,
    src_ref_len,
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
) -> Result<PartialPackPlan, PartialRefused> {
  let mut planned = Vec::new();
  planned
    .try_reserve_exact(state.kept.len())
    .map_err(|_| PartialRefused::PlanRoom)?;
  for (idx, entry) in state.kept.iter().enumerate() {
    planned.push(
      build_planned_entry(state, out_at, out_len, idx, entry).ok_or(PartialRefused::OpenChain)?,
    );
    if pace.should_yield_at_stride(idx.saturating_add(1)) {
      pace.yield_turn().await;
    }
  }
  Ok(PartialPackPlan {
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
) -> Result<PartialPackPlan, PartialRefused> {
  let state = collect_closed_kept_cooperative(key, wanted, format, pace).await?;
  let (mut out_at, mut out_len) = init_fixpoint_arrays(&state).ok_or(PartialRefused::PlanRoom)?;
  let payload_end = converge_fixpoint_cooperative(&state, &mut out_at, &mut out_len, pace)
    .await
    .ok_or(PartialRefused::OpenChain)?;
  let geometry =
    plan_output_geometry(state.kept.len(), payload_end, format).ok_or(PartialRefused::OpenChain)?;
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
    suffix_peak_bytes: 0,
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

/// One verified extent of a landed pack, with where that pack begins in the table's source space.
#[derive(Clone, Debug)]
pub(crate) struct SourceExtent {
  /// The pack's [`SourcePack::base`], a whole number of pieces.
  pub(crate) base: u64,
  /// The extent, its offsets counted in the store's log.
  pub(crate) extent: VerifiedExtent,
}

impl SourceExtent {
  /// Half-open byte span `[start, end)` in the source space.
  #[inline]
  fn span(&self) -> Option<(u64, u64)> {
    let in_pack = self
      .extent
      .log_offset
      .checked_sub(self.extent.payload_offset)?;
    let start = self.base.checked_add(in_pack)?;
    let end = start.checked_add(to_u64(self.extent.read_len))?;
    Some((start, end))
  }
}

/// Clips one extent to the `PIECE_BYTES`-aligned sub-extent covering `[req_start, req_end)` of the
/// source space (matching `validate_extent_auth_alignment` exactly).
pub(crate) fn clip_source_extent(
  source: &SourceExtent,
  req_start: u64,
  req_end: u64,
) -> Option<SourceExtent> {
  let extent = clip_verified_extent(
    &source.extent,
    req_start.saturating_sub(source.base),
    req_end.checked_sub(source.base)?,
  )?;
  Some(SourceExtent {
    base: source.base,
    extent,
  })
}

/// Clips one `VerifiedExtent` to the `PIECE_BYTES`-aligned sub-extent covering
/// `[req_start, req_end)` inside its own payload.
fn clip_verified_extent(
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

/// Appends `clipped` onto `out`, skipping or trimming any leading blocks already covered by
/// `out.last()`.
fn push_deduped_clipped(out: &mut Vec<SourceExtent>, mut clipped: SourceExtent) -> Option<()> {
  if let Some(prev) = out.last() {
    let (_, prev_end) = prev.span()?;
    let (clip_start, clip_end) = clipped.span()?;
    if clip_end <= prev_end {
      return Some(());
    }
    if clip_start < prev_end {
      clipped = clip_source_extent(&clipped, prev_end, clip_end)?;
    }
  }
  out.push(clipped);
  Some(())
}

/// Advances `ext_idx` past sorted `wave_extents` ending at or before `eff_start` and clips every
/// overlapping extent for `[eff_start, req_end)`, accumulating visited extent count into `steps`.
fn clip_sorted_range(
  wave_extents: &[SourceExtent],
  ext_idx: &mut usize,
  (eff_start, req_end): (u64, u64),
  out: &mut Vec<SourceExtent>,
  steps: &mut usize,
) -> Option<()> {
  while let Some(extent) = wave_extents.get(*ext_idx) {
    let (_, ext_end) = extent.span()?;
    if ext_end > eff_start {
      break;
    }
    *ext_idx = ext_idx.saturating_add(1);
    *steps = steps.saturating_add(1);
  }
  let mut scan = *ext_idx;
  while let Some(extent) = wave_extents.get(scan) {
    let (ext_start, ext_end) = extent.span()?;
    if ext_start >= req_end {
      break;
    }
    *steps = steps.saturating_add(1);
    if let Some(clipped) = clip_source_extent(extent, eff_start, req_end) {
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
  wave_extents: &[SourceExtent],
  ranges: &[(u64, u64)],
) -> Option<(Vec<SourceExtent>, usize)> {
  let mut out: Vec<SourceExtent> = Vec::new();
  let mut ext_idx = 0_usize;
  let mut steps = 0_usize;
  for &(req_start, req_end) in ranges {
    if req_start >= req_end {
      continue;
    }
    let prev_end = match out.last() {
      Some(prev) => prev.span()?.1,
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

/// Collects clipped, deduplicated, strictly ascending extents covering all ascending `ranges` from
/// ascending `wave_extents` in a single `O(N + M)` merge pass.
pub(crate) fn clip_extents_for_ranges(
  wave_extents: &[SourceExtent],
  ranges: &[(u64, u64)],
) -> Option<Vec<SourceExtent>> {
  clip_extents_for_ranges_counted(wave_extents, ranges).map(|(out, _)| out)
}

/// Computes worst-case worker scratch bytes (`max_extent_read_len + max_boundary_entry_len`) for
/// one slice so `ShardBudget` is pre-charged before worker allocations; `None` for an extent
/// outside the source space.
fn measure_slice_scratch_bytes(
  entries: &[PlannedPartialEntry],
  extents: &[SourceExtent],
) -> Option<u64> {
  let max_ext = extents
    .iter()
    .map(|source| source.extent.read_len)
    .max()
    .unwrap_or(0);
  let mut max_boundary = 0_u64;
  let mut ext_idx = 0_usize;
  for entry in entries {
    let start = entry.src_offset;
    let end = start.saturating_add(u64::from(entry.src_raw_len));
    while let Some(source) = extents.get(ext_idx) {
      let (_, ext_end) = source.span()?;
      if ext_end > start {
        if end > ext_end {
          max_boundary = max_boundary.max(u64::from(entry.src_raw_len));
        }
        break;
      }
      ext_idx = ext_idx.saturating_add(1);
    }
  }
  Some(to_u64(max_ext).saturating_add(max_boundary))
}

/// Upper bound on the largest `PIECE_BYTES`-aligned clipped extent read for `entries` under
/// `max_extent_bytes`.
fn max_slice_aligned_extent_upper_bound(
  entries: &[PlannedPartialEntry],
  max_extent_bytes: usize,
  aligned_max_ext: u64,
  piece: u64,
) -> u64 {
  let ranges = merge_slice_src_ranges(entries, to_u64(max_extent_bytes.max(PIECE_BYTES)));
  let mut max_ext = 0_u64;
  for (req_start, req_end) in ranges {
    if req_start >= req_end {
      continue;
    }
    let aligned_start = req_start
      .checked_div(piece)
      .unwrap_or(0)
      .saturating_mul(piece);
    let aligned_end = req_end.div_ceil(piece).saturating_mul(piece);
    let span_ext = aligned_end
      .saturating_sub(aligned_start)
      .min(aligned_max_ext);
    max_ext = max_ext.max(span_ext);
  }
  max_ext
}

/// Upper bound on `boundary_buf` bytes for `entries`: the largest entry spanning a `PIECE_BYTES`
/// boundary (entries strictly inside one block can never cross an aligned extent boundary).
fn max_slice_boundary_entry_bytes(entries: &[PlannedPartialEntry], piece: u64) -> u64 {
  let mut max_boundary = 0_u64;
  for entry in entries {
    let len = u64::from(entry.src_raw_len);
    if len == 0 {
      continue;
    }
    let start_block = entry.src_offset.checked_div(piece).unwrap_or(0);
    let end_block = entry
      .src_offset
      .saturating_add(len)
      .saturating_sub(1)
      .checked_div(piece)
      .unwrap_or(0);
    if start_block != end_block {
      max_boundary = max_boundary.max(len);
    }
  }
  max_boundary
}

/// Proven upper bound on one slice's worker read/boundary + output wire buffers
/// (`wire_bytes + max_clipped_extent_bytes + max_boundary_entry_bytes`, excluding the small
/// cloned slice entry-descriptor vec), computed purely from the in-RAM plan before latching
/// `Content-Length`.
fn estimate_slice_peak_upper_bound(
  plan: &PartialPackPlan,
  span: PartialSliceSpan,
  max_extent_bytes: usize,
  band_packet_cap: Option<core::num::NonZeroUsize>,
) -> Option<u64> {
  let framed = framed_range_wire_len(
    (span.out_start, span.out_end, plan.output_pack_len),
    band_packet_cap,
  )?;
  let wire_bytes = to_u64(framed);
  let entries = plan.entries.get(span.entry_start..span.entry_end)?;
  let piece = to_u64(PIECE_BYTES).max(1);
  let aligned_max_ext = to_u64(
    max_extent_bytes
      .max(PIECE_BYTES)
      .div_ceil(PIECE_BYTES)
      .checked_mul(PIECE_BYTES)?,
  );
  let max_ext =
    max_slice_aligned_extent_upper_bound(entries, max_extent_bytes, aligned_max_ext, piece);
  let max_boundary = max_slice_boundary_entry_bytes(entries, piece);
  wire_bytes.checked_add(max_ext)?.checked_add(max_boundary)
}

/// Populates each slice's `suffix_peak_bytes` in one reverse pass (`O(N)` entries total, once per
/// clone) so tail-reserve queries on `PartialPackParallel` run in `O(1)` without rescanning
/// `remaining_slices` on every wave.
fn populate_slice_suffix_peaks(
  plan: &PartialPackPlan,
  slices: &mut [PartialSliceSpan],
  max_extent_bytes: usize,
  band_packet_cap: Option<core::num::NonZeroUsize>,
) -> Option<()> {
  let mut suffix_max = 0_u64;
  for span in slices.iter_mut().rev() {
    let peak = estimate_slice_peak_upper_bound(plan, *span, max_extent_bytes, band_packet_cap)?;
    suffix_max = suffix_max.max(peak);
    span.suffix_peak_bytes = suffix_max;
  }
  Some(())
}

/// Computes the maximum single-slice peak memory across `slices`, returning `0` when empty
/// (test oracle verifying [`populate_slice_suffix_peaks`] equivalence across waves).
#[cfg(test)]
fn max_slices_peak_upper_bound(
  plan: &PartialPackPlan,
  slices: impl IntoIterator<Item = PartialSliceSpan>,
  max_extent_bytes: usize,
  band_packet_cap: Option<core::num::NonZeroUsize>,
) -> Option<u64> {
  let mut max_peak = 0_u64;
  for span in slices {
    let peak = estimate_slice_peak_upper_bound(plan, span, max_extent_bytes, band_packet_cap)?;
    max_peak = max_peak.max(peak);
  }
  Some(max_peak)
}

/// Typed refusal returned by one slice worker distinguishing pre-emit `REF_DELTA` fallback from
/// cryptographic / CRC32 corruption or cancellation.
#[derive(Debug)]
pub(crate) enum SliceAssembleError {
  /// Encountered a delta header the plan did not expect (a `REF_DELTA` to a base in its own pack, an
  /// `OFS_DELTA` to a second copy of a base landed before, or a non-canonical varint length)
  /// -> fall back to `loose()`.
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
  extents: &'a [SourceExtent],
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
    extents: &'a [SourceExtent],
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
    let source = self
      .extents
      .get(self.next_idx)
      .ok_or(SliceAssembleError::Corrupt)?;
    self.next_idx = self.next_idx.saturating_add(1);
    let (raw_start, raw_end) = source.span().ok_or(SliceAssembleError::Corrupt)?;
    let extent = &source.extent;
    self.cur_buf.clear();
    self
      .cur_buf
      .try_reserve_exact(extent.read_len)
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
      .try_reserve_exact(len)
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
  rewrite_delta_entry(entry, entry_bytes, format, out)
}

/// Verifies one delta entry's on-disk header bytes against its plan:
/// - The header must name the base the plan names, as the plan expects it named: at its offset in
///   the same pack, or for a thin delta by the name of an object landed before. The right base
///   named the other way, or a longer header than git writes, is
///   [`SliceAssembleError::RefDeltaOrLengthDrift`] (triggering pre-emit fallback to `loose()`).
/// - Another base, a `Whole` entry or an unparseable header is [`SliceAssembleError::Corrupt`].
pub(crate) fn verify_delta_entry_header(
  entry: PlannedPartialEntry,
  header_bytes: &[u8],
  format: ObjectFormat,
) -> Result<(Header, usize), SliceAssembleError> {
  let mut unlimited = Admission::new(u64::MAX);
  let (header, src_hdr_len) = entry::read(header_bytes, entry.src_offset, format, &mut unlimited)
    .map_err(|_| SliceAssembleError::Corrupt)?
    .ok_or(SliceAssembleError::Corrupt)?;
  let named = match (header.representation, entry.thin) {
    (Representation::OfsDelta { base }, false) => base,
    (Representation::RefDelta { base }, true) => base_name(&base),
    (Representation::OfsDelta { .. }, true) | (Representation::RefDelta { .. }, false) => {
      return Err(SliceAssembleError::RefDeltaOrLengthDrift);
    }
    (Representation::Whole(_), _) => return Err(SliceAssembleError::Corrupt),
  };
  if named != entry.src_base {
    return Err(SliceAssembleError::Corrupt);
  }
  let canonical_len =
    entry::written_len(header, entry.src_offset).map_err(|_| SliceAssembleError::Corrupt)?;
  let src_hdr_u64 = to_u64(src_hdr_len);
  if src_hdr_u64 != canonical_len || src_hdr_u64 > u64::from(entry.src_raw_len) {
    return Err(SliceAssembleError::RefDeltaOrLengthDrift);
  }
  Ok((header, src_hdr_len))
}

/// Verifies a delta's header ([`verify_delta_entry_header`]), writes it anew as an `OFS_DELTA` at
/// its distance in the output, and copies the compressed payload verbatim.
fn rewrite_delta_entry(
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
  extents: &[SourceExtent],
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
  extents: &[SourceExtent],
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
  extents: Vec<SourceExtent>,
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
  extents: &[SourceExtent],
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
  extents: Vec<SourceExtent>,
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

/// One landed pack as the store keeps it, with its place in the source space.
#[derive(Clone, Copy, Debug)]
struct StoredPack {
  base: u64,
  identity: Identity,
}

/// The places one read plan asks of the store, each with its pack's base.
#[derive(Default)]
struct SourcePlaces {
  places: Vec<Place>,
  bases: Vec<u64>,
  total_bytes: u64,
}

impl SourcePlaces {
  /// Asks for `[start, end)` of the source space, which lies in one pack; `None` where no pack
  /// holds it or the places pass [`MAX_PLAN_SEGMENT_BYTES`] (`< u32::MAX`).
  fn ask(&mut self, packs: &[StoredPack], (start, end): (u64, u64)) -> Option<()> {
    let after = packs.partition_point(|pack| pack.base <= start);
    let pack = packs.get(after.checked_sub(1)?)?;
    let len = end.checked_sub(start)?;
    self.total_bytes = self
      .total_bytes
      .checked_add(len)
      .filter(|total| *total <= MAX_PLAN_SEGMENT_BYTES)?;
    self.places.push(Place {
      payload: pack.identity,
      offset: start.checked_sub(pack.base)?,
      len,
    });
    self.bases.push(pack.base);
    Some(())
  }
}

/// The extents planned for places whose packs begin at `bases`, each put in the source space;
/// `None` for an extent that serves no place.
fn source_extents(extents: Vec<VerifiedExtent>, bases: &[u64]) -> Option<Vec<SourceExtent>> {
  extents
    .into_iter()
    .map(|extent| {
      let base = *bases.get(extent.copies.first()?.span_index)?;
      Some(SourceExtent { base, extent })
    })
    .collect()
}

/// Coalesced source-space `[start, end)` byte ranges for one parallel output slice.
type SliceSourceRanges = Vec<(u64, u64)>;

/// Coalesced source-pack `Place` batch and per-slice `[start, end)` ranges for one parallel wave.
struct WavePlaces {
  per_slice_ranges: Vec<SliceSourceRanges>,
  asked: SourcePlaces,
}

/// Borrowed per-slice source ranges and source-pack bases used to clip one wave's verified extents.
struct WaveExtentLayout<'a> {
  per_slice_ranges: &'a [SliceSourceRanges],
  bases: &'a [u64],
}

/// Builds the coalesced `Place` vector and per-slice source ranges for one wave of slices,
/// refusing any wave whose summed source bytes exceed [`MAX_PLAN_SEGMENT_BYTES`] (`< u32::MAX`).
fn build_wave_places(
  plan: &PartialPackPlan,
  wave_slices: &[PartialSliceSpan],
  packs: &[StoredPack],
  max_extent_bytes: usize,
) -> Option<WavePlaces> {
  let max_range = to_u64(max_extent_bytes);
  let mut per_slice_ranges = Vec::with_capacity(wave_slices.len());
  let mut asked = SourcePlaces::default();
  for span in wave_slices {
    let entries = plan.entries.get(span.entry_start..span.entry_end)?;
    let ranges = merge_slice_src_ranges(entries, max_range);
    for &range in &ranges {
      asked.ask(packs, range)?;
    }
    per_slice_ranges.push(ranges);
  }
  Some(WavePlaces {
    per_slice_ranges,
    asked,
  })
}

/// Computes exact `(total_peak_bytes, per_slice_wire_bytes)` for all slices in one wave before
/// cloning FDs or dispatching workers.
fn measure_partial_wave_budget(
  plan: &PartialPackPlan,
  wave_slices: &[PartialSliceSpan],
  per_slice_extents: &[Vec<SourceExtent>],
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
    let scratch = measure_slice_scratch_bytes(entries, extents)
      .ok_or(DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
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

/// Yields still-unverified delta entries within `span` of `plan`.
fn unverified_in_span(
  plan: &PartialPackPlan,
  span: PartialSliceSpan,
) -> impl Iterator<Item = PlannedPartialEntry> + '_ {
  plan
    .entries
    .get(span.entry_start..span.entry_end)
    .into_iter()
    .flatten()
    .copied()
    .filter(|entry| entry.is_ofs_delta() && !entry.delta_verified)
}

/// Counts still-unverified delta entries across `slices`.
fn count_unverified_deltas(
  plan: &PartialPackPlan,
  slices: impl IntoIterator<Item = PartialSliceSpan>,
) -> usize {
  slices.into_iter().fold(0_usize, |sum, span| {
    sum.saturating_add(unverified_in_span(plan, span).count())
  })
}

/// Collects all still-unverified delta entries belonging to Wave 2+ `remaining_slices`,
/// pre-reserving via `try_reserve_exact` and returning `FallbackPreEmit` on allocation refusal.
fn collect_unverified_remaining_deltas(
  plan: &PartialPackPlan,
  remaining_slices: &VecDeque<PartialSliceSpan>,
  expected_count: usize,
) -> Result<Vec<PlannedPartialEntry>, DirectStepError> {
  let mut out = Vec::new();
  out
    .try_reserve_exact(expected_count)
    .map_err(|_| DirectStepError::FallbackPreEmit)?;
  for &span in remaining_slices {
    for entry in unverified_in_span(plan, span) {
      out
        .try_reserve(1)
        .map_err(|_| DirectStepError::FallbackPreEmit)?;
      out.push(entry);
    }
  }
  Ok(out)
}

/// Records verified delta offsets from `unverified` onto `table_key`, charging and releasing both
/// temporary buffers under `ShardBudget` and `try_reserve_exact`.
///
/// Parameter drop order is load-bearing: `unverified_budget` precedes `unverified` so any early
/// error drops the `Vec` strictly before releasing its `ShardBudgetGuard`.
fn mark_verified_delta_entries(
  table_key: PackTableKey,
  unverified_budget: ShardBudgetGuard,
  unverified: Vec<PlannedPartialEntry>,
) -> Result<(), DirectStepError> {
  let offsets_bytes = unverified
    .len()
    .checked_mul(core::mem::size_of::<u64>())
    .and_then(|bytes| u64::try_from(bytes).ok())
    .ok_or(DirectStepError::FallbackPreEmit)?;
  let offsets_budget = acquire_budget_preserving(Some(table_key), offsets_bytes)
    .ok_or(DirectStepError::FallbackPreEmit)?;
  let mut verified_offsets = Vec::new();
  verified_offsets
    .try_reserve_exact(unverified.len())
    .map_err(|_| DirectStepError::FallbackPreEmit)?;
  for entry in &unverified {
    verified_offsets.push(entry.src_offset);
  }
  drop(unverified);
  drop(unverified_budget);
  mark_deltas_verified(table_key, &verified_offsets);
  drop(verified_offsets);
  drop(offsets_budget);
  Ok(())
}

/// Builds the places of one delta-header verification batch.
fn build_delta_verify_places(
  deltas: &[PlannedPartialEntry],
  packs: &[StoredPack],
  format: ObjectFormat,
) -> Option<SourcePlaces> {
  let mut asked = SourcePlaces::default();
  for range in merge_delta_header_ranges(deltas, format) {
    asked.ask(packs, range)?;
  }
  Some(asked)
}

/// One balanced worker chunk of unverified delta entries paired with its clipped verified extents.
struct DeltaVerifyChunk {
  deltas: Vec<PlannedPartialEntry>,
  extents: Vec<SourceExtent>,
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
  wave_extents: &[SourceExtent],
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
    let max_ext = clipped
      .iter()
      .map(|source| source.extent.read_len)
      .max()
      .unwrap_or(0);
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

/// Why [`PartialPackParallel::prepare_first_wave`] could not latch `Content-Length`.
pub(super) enum PrepareFirstWaveError {
  /// Pre-emit refusal routed seamlessly back to serial `loose()`, counted by exact reason.
  Fallback(PartialRefused),
  /// Corrupt block/header or terminal store unavailability.
  Terminal(DirectPackSlabError),
}

impl From<DirectStepError> for PrepareFirstWaveError {
  fn from(err: DirectStepError) -> Self {
    match err {
      DirectStepError::FallbackPreEmit => Self::Fallback(PartialRefused::FirstWave),
      DirectStepError::Terminal(err) => Self::Terminal(err),
    }
  }
}

/// How one wave's `ShardBudgetGuard` was funded so [`PartialPackParallel::finish_disk_wave`]
/// either splits fresh per-slab reservations or restores the pre-reserved single-slice guard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WaveBudgetSource {
  /// Fresh `ShardBudgetGuard` acquired for this wave (Wave 1 or uncontended multi-slice Wave 2+).
  Fresh,
  /// Pre-reserved single-slice `fallback_slice_guard` borrowed under Wave 2+ pressure.
  FallbackReserve {
    /// Exact byte count carried in the borrowed guard so restoration preserves accounting.
    reserved_bytes: u64,
    /// Whether no slices remain afterward, so the final slab splits its wire charge and drops
    /// scratch excess permanently.
    is_final_slice: bool,
  },
}

/// Collects unordered `PartialSliceResult`s into deterministic `0..slice_count` slots, restoring
/// any returned [`ParkedReader`] and capturing the first typed worker error while releasing helper
/// cancel guards strictly after buffer drops.
fn collect_partial_wave_results(
  results: Vec<PartialSliceResult>,
  slice_count: usize,
  reader_out: &mut Option<ParkedReader>,
) -> (Vec<Option<AssembledSliceWire>>, Option<SliceAssembleError>) {
  let mut slots: Vec<Option<AssembledSliceWire>> = (0..slice_count).map(|_| None).collect();
  let mut first_err: Option<SliceAssembleError> = None;
  for res in results {
    let PartialSliceResult {
      wave_pos,
      returned_reader,
      output,
      _cancel,
    } = res;
    if let Some(parked) = returned_reader {
      *reader_out = Some(parked);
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
  (slots, first_err)
}

/// 13-core parallel verified partial-clone streamer coordinating `BulkPool` slice assembly,
/// deterministic `Hasher::pack_checksum`, and exact `Content-Length` in-place sideband framing.
///
/// Field drop order is load-bearing: `ready_slabs`, `remaining_slices`, `plan`, and `reader` drop
/// strictly before `plan_budget` and `fallback_slice_guard`, and `Drop` drains settled cancelled
/// batches.
pub(crate) struct PartialPackParallel {
  disk: StoreHandle,
  table_key: PackTableKey,
  /// The repository's packs, by base.
  packs: Vec<StoredPack>,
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
  fallback_slice_guard: ShardBudgetGuard,
  fallback_slice_bytes: u64,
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
    self.fallback_slice_guard = ShardBudgetGuard::empty();
    self.fallback_slice_bytes = 0;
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

  /// Releases Wave 1 slabs and any pre-reserved fallback guard when falling back before emit.
  fn clear_pre_emit_state(&mut self) {
    self.ready_slabs.clear();
    self.fallback_slice_guard = ShardBudgetGuard::empty();
    self.fallback_slice_bytes = 0;
  }

  /// Maximum single-slice peak memory across all still-pending Wave 2+ slices (`0` when empty),
  /// read in `O(1)` from the precomputed suffix-max on the front remaining slice.
  #[inline]
  fn max_remaining_slice_peak(&self) -> u64 {
    self
      .remaining_slices
      .front()
      .map_or(0_u64, |span| span.suffix_peak_bytes)
  }

  /// Releases excess bytes from `fallback_slice_guard` once larger slices have finished (and
  /// drops the guard completely once `remaining_slices` is empty).
  fn tighten_fallback_reserve(&mut self) {
    if self.fallback_slice_bytes == 0 {
      return;
    }
    let needed = self.max_remaining_slice_peak();
    if needed == 0 {
      self.fallback_slice_guard = ShardBudgetGuard::empty();
      self.fallback_slice_bytes = 0;
    } else if needed < self.fallback_slice_bytes {
      let spare = self.fallback_slice_bytes.saturating_sub(needed);
      self.fallback_slice_guard.release_part(spare);
      self.fallback_slice_bytes = needed;
    }
  }

  /// Checks before Wave 1 disk I/O whether the largest tail slice can fit in live headroom plus
  /// evictable idle tables, returning its peak bytes so Wave 1 sizes itself without starving it.
  fn check_tail_slice_room_pre_emit(&self) -> Result<u64, PrepareFirstWaveError> {
    let tail_peak = self
      .remaining_slices
      .get(1)
      .map_or(0_u64, |span| span.suffix_peak_bytes);
    if tail_peak == 0 {
      return Ok(0);
    }
    let admittable = crate::state::with_state(|state| state.store.admittable()).unwrap_or(0);
    let reclaimable = super::pack_table::evictable_bytes(Some(self.table_key));
    if admittable.saturating_add(reclaimable) < tail_peak {
      return Err(PrepareFirstWaveError::Fallback(PartialRefused::WaveRoom));
    }
    Ok(tail_peak)
  }

  /// Acquires `fallback_slice_guard` for the worst-case remaining Wave 2+ slice BEFORE latching
  /// `Content-Length`, returning `PartialRefused::WaveRoom` if it cannot be reserved.
  fn reserve_fallback_slice_guard(&mut self) -> Result<(), PrepareFirstWaveError> {
    if self.remaining_slices.is_empty() {
      return Ok(());
    }
    let peak = self.max_remaining_slice_peak();
    if peak == 0 {
      return Ok(());
    }
    let Some(guard) = acquire_budget_preserving(Some(self.table_key), peak) else {
      return Err(PrepareFirstWaveError::Fallback(PartialRefused::WaveRoom));
    };
    self.fallback_slice_guard = guard;
    self.fallback_slice_bytes = peak;
    Ok(())
  }

  /// Plans, verifies, checksums, and frames Wave 1, verifies every unverified Wave 2+ delta
  /// header, AND reserves worst-case single-slice forward-progress budget for Waves 2..end before
  /// HTTP headers commit (`Content-Length` latch).
  ///
  /// Returns `Ok(())` only once Wave 1 is ready in `self.ready_slabs`, every delta entry across
  /// all remaining waves is proven canonical, and `self.fallback_slice_guard` covers the largest
  /// remaining slice; otherwise clears pre-emit state and returns `Fallback(reason)` or `Terminal`.
  pub(super) async fn prepare_first_wave(&mut self) -> Result<(), PrepareFirstWaveError> {
    let tail_reserve = self.check_tail_slice_room_pre_emit()?;
    if let Err(err) = self.execute_next_wave(tail_reserve).await {
      self.clear_pre_emit_state();
      return Err(err.into());
    }
    if let Err(err) = self.verify_remaining_delta_headers().await {
      self.clear_pre_emit_state();
      return Err(err.into());
    }
    if let Err(err) = self.reserve_fallback_slice_guard() {
      self.clear_pre_emit_state();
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
    let count = count_unverified_deltas(&self.plan, self.remaining_slices.iter().copied());
    if count == 0 {
      return Ok(());
    }
    let unverified_bytes = count
      .checked_mul(core::mem::size_of::<PlannedPartialEntry>())
      .and_then(|bytes| u64::try_from(bytes).ok())
      .ok_or(DirectStepError::FallbackPreEmit)?;
    let unverified_budget = acquire_budget_preserving(Some(self.table_key), unverified_bytes)
      .ok_or(DirectStepError::FallbackPreEmit)?;
    let unverified =
      collect_unverified_remaining_deltas(&self.plan, &self.remaining_slices, count)?;
    for batch in split_delta_verify_batches(&unverified, self.format) {
      self.verify_delta_batch(batch).await?;
    }
    mark_verified_delta_entries(self.table_key, unverified_budget, unverified)
  }

  /// Plans and runs one `<= MAX_PLAN_SEGMENT_BYTES` parallel `BulkPool` delta-header verification
  /// batch, reusing and preserving `self.reader` across waves.
  async fn verify_delta_batch(
    &mut self,
    deltas: &[PlannedPartialEntry],
  ) -> Result<(), DirectStepError> {
    let asked = build_delta_verify_places(deltas, &self.packs, self.format)
      .ok_or(DirectStepError::FallbackPreEmit)?;
    let verified_plan = plan_partial_wave_spans(
      &self.disk,
      asked.places,
      asked.total_bytes,
      PIECE_BYTES,
      false,
    )
    .await?;
    if verified_plan.extents.is_empty() || !verified_plan.inline.is_empty() {
      return Err(DirectStepError::FallbackPreEmit);
    }
    let extents = source_extents(verified_plan.extents, &asked.bases)
      .ok_or(DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
    let workers = crate::bulk_pool::worker_count().max(1);
    let admittable = crate::state::with_state(|state| state.store.admittable()).unwrap_or(0);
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
    let batch_plan = partition_delta_verify_chunks(deltas, &extents, task_count, self.format)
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
  /// parallel wave when `ready_slabs` empties and counting each emitted slice in
  /// [`PARTIAL_PARALLEL_SLICES`].
  pub(super) async fn next_slab(&mut self) -> Result<DirectPackSlabStep, DirectStepError> {
    if self.ready_slabs.is_empty() && !self.remaining_slices.is_empty() {
      self.tighten_fallback_reserve();
      self.execute_next_wave(0).await?;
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
    let _ = crate::state::with_state_counted(|state| state.count(PARTIAL_PARALLEL_SLICES, 1));
    let more = self.has_more();
    let ReadyWireSlab { wire, budget } = slab;
    Ok(DirectPackSlabStep {
      bytes: wire,
      more,
      _budget: Some(budget),
    })
  }

  /// Pops up to `workers.max(1)` slices bounded by half live shard budget (less `tail_reserve` on
  /// Wave 1 so the fallback guard for later slices is not starved) AND strictly below
  /// [`MAX_PLAN_SEGMENT_BYTES`] (`< u32::MAX`) source-extent bytes for the next wave.
  fn pop_wave_slices(&mut self, tail_reserve: u64) -> Vec<PartialSliceSpan> {
    let workers = crate::bulk_pool::worker_count().max(1);
    let admittable = crate::state::with_state(|state| state.store.admittable()).unwrap_or(0);
    let budget_cap = super::derived_wave_budget_cap(admittable.saturating_sub(tail_reserve)).get();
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
  async fn execute_next_wave(&mut self, tail_reserve: u64) -> Result<(), DirectStepError> {
    let mut wave_slices = self.pop_wave_slices(tail_reserve);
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
    let WavePlaces {
      per_slice_ranges,
      asked,
    } = build_wave_places(&self.plan, &wave_slices, &self.packs, self.max_extent_bytes)
      .ok_or_else(|| self.fallback_or_unavailable())?;
    let verified_plan = plan_partial_wave_spans(
      &self.disk,
      asked.places,
      asked.total_bytes,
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
        WaveExtentLayout {
          per_slice_ranges: &per_slice_ranges,
          bases: &asked.bases,
        },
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

  /// Pushes slices `1..` back onto `self.remaining_slices` in order, truncating the wave vectors
  /// to slice 0 and releasing extra FD permits so the wave runs as 1 slice reusing `self.reader`.
  fn shrink_wave_to_first_slice(
    &mut self,
    wave_slices: &mut Vec<PartialSliceSpan>,
    per_slice_extents: &mut Vec<Vec<SourceExtent>>,
    per_slice_wire: &mut Vec<u64>,
    permits: &mut FdPermitBatch,
  ) {
    if wave_slices.len() > 1 {
      let tail = wave_slices.split_off(1);
      for span in tail.into_iter().rev() {
        self.remaining_slices.push_front(span);
      }
      per_slice_extents.truncate(1);
      per_slice_wire.truncate(1);
    }
    *permits = FdPermitBatch::try_acquire_up_to(0, 0);
  }

  /// Acquires a fresh `ShardBudgetGuard` for the full multi-slice wave when live headroom allows
  /// (preserving full multi-core throughput), or immediately shrinks to 1 slice funded by
  /// `self.fallback_slice_guard` on Wave 2+ pressure (zero 10 s wait, zero mid-body abort).
  fn acquire_wave_budget_or_fallback(
    &mut self,
    wave_slices: &mut Vec<PartialSliceSpan>,
    per_slice_extents: &mut Vec<Vec<SourceExtent>>,
    per_slice_wire: &mut Vec<u64>,
    permits: &mut FdPermitBatch,
    total_peak: u64,
  ) -> Result<(ShardBudgetGuard, WaveBudgetSource), DirectStepError> {
    if let Some(guard) = acquire_budget_preserving(Some(self.table_key), total_peak) {
      return Ok((guard, WaveBudgetSource::Fresh));
    }
    if !self.emitted_any {
      return Err(DirectStepError::FallbackPreEmit);
    }
    self.shrink_wave_to_first_slice(wave_slices, per_slice_extents, per_slice_wire, permits);
    let (single_peak, single_wire) = measure_partial_wave_budget(
      &self.plan,
      wave_slices,
      per_slice_extents,
      (self.pending_head.len(), self.band_packet_cap),
    )?;
    *per_slice_wire = single_wire;
    if let Some(guard) = acquire_budget_preserving(Some(self.table_key), single_peak) {
      return Ok((guard, WaveBudgetSource::Fresh));
    }
    if self.fallback_slice_bytes < single_peak {
      return Err(DirectStepError::Terminal(DirectPackSlabError::Unavailable));
    }
    let is_final_slice = self.remaining_slices.is_empty();
    let reserved_bytes = self.fallback_slice_bytes;
    self.fallback_slice_bytes = 0;
    let guard = core::mem::replace(&mut self.fallback_slice_guard, ShardBudgetGuard::empty());
    Ok((
      guard,
      WaveBudgetSource::FallbackReserve {
        reserved_bytes,
        is_final_slice,
      },
    ))
  }

  /// Runs a parallel `BulkPool` wave over landed `VerifiedExtent`s, pre-charging peak RAM and
  /// using bounded cloned-FD permits before spawning helpers.
  async fn execute_disk_wave(
    &mut self,
    mut wave_slices: Vec<PartialSliceSpan>,
    layout: WaveExtentLayout<'_>,
    verified_plan: VerifiedReadPlan,
    permits: &mut FdPermitBatch,
  ) -> Result<(), DirectStepError> {
    let extents = source_extents(verified_plan.extents, layout.bases)
      .ok_or(DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
    let mut per_slice_extents = Vec::with_capacity(wave_slices.len());
    for ranges in layout.per_slice_ranges {
      let clipped = clip_extents_for_ranges(&extents, ranges)
        .ok_or(DirectStepError::Terminal(DirectPackSlabError::Corrupt))?;
      per_slice_extents.push(clipped);
    }
    let (total_peak, mut per_slice_wire) = measure_partial_wave_budget(
      &self.plan,
      &wave_slices,
      &per_slice_extents,
      (self.pending_head.len(), self.band_packet_cap),
    )?;
    let (wave_budget, budget_source) = self.acquire_wave_budget_or_fallback(
      &mut wave_slices,
      &mut per_slice_extents,
      &mut per_slice_wire,
      permits,
      total_peak,
    )?;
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
    self.finish_disk_wave(
      results,
      in_flight,
      &wave_slices,
      &per_slice_wire,
      budget_source,
    )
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
    per_slice_extents: Vec<Vec<SourceExtent>>,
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

  /// Returns `Err(FallbackPreEmit)` before any slab is emitted, or `Ok(())` post-emit so an
  /// optional delta-verification cache update never aborts a live stream.
  fn pre_emit_fallback_or_skip_cache(&self) -> Result<(), DirectStepError> {
    if !self.emitted_any {
      Err(DirectStepError::FallbackPreEmit)
    } else {
      Ok(())
    }
  }

  /// Marks all newly-verified `OFS_DELTA` entries from `wave_slices` on the cached
  /// [`PackOrderTable`] so repeat clones skip redundant header checks.
  fn record_wave_verified_deltas(
    &self,
    wave_slices: &[PartialSliceSpan],
  ) -> Result<(), DirectStepError> {
    if with_cached_table_uncounted(self.table_key, PackOrderTable::all_deltas_verified)
      .unwrap_or(false)
    {
      return Ok(());
    }
    let count = count_unverified_deltas(&self.plan, wave_slices.iter().copied());
    if count == 0 {
      return Ok(());
    }
    let offsets_bytes = count
      .checked_mul(core::mem::size_of::<u64>())
      .and_then(|bytes| u64::try_from(bytes).ok());
    let Some(offsets_budget) =
      offsets_bytes.and_then(|bytes| acquire_budget_preserving(Some(self.table_key), bytes))
    else {
      return self.pre_emit_fallback_or_skip_cache();
    };
    let mut verified_offsets = Vec::new();
    if verified_offsets.try_reserve_exact(count).is_err() {
      drop(verified_offsets);
      drop(offsets_budget);
      return self.pre_emit_fallback_or_skip_cache();
    }
    collect_wave_unverified_offsets(&self.plan, wave_slices, &mut verified_offsets);
    mark_deltas_verified(self.table_key, &verified_offsets);
    drop(verified_offsets);
    drop(offsets_budget);
    Ok(())
  }

  /// Drops `plan.entries` and releases `plan_budget` once the final wave has been assembled.
  fn release_plan_if_done(&mut self) {
    if self.remaining_slices.is_empty() {
      self.plan.entries = Vec::new();
      self.remaining_slices = VecDeque::new();
      self.plan_budget = ShardBudgetGuard::empty();
    }
  }

  /// Settles `wave_budget` after a completed wave: drops fresh scratch excess (and tightens any
  /// leftover `fallback_slice_guard`), or restores a non-final borrowed fallback guard intact so
  /// peer pressure cannot reclaim it between slices.
  fn settle_wave_budget(&mut self, wave_budget: ShardBudgetGuard, source: WaveBudgetSource) {
    match source {
      WaveBudgetSource::Fresh => {
        drop(wave_budget);
        self.tighten_fallback_reserve();
      }
      WaveBudgetSource::FallbackReserve {
        is_final_slice: true,
        ..
      } => {
        drop(wave_budget);
      }
      WaveBudgetSource::FallbackReserve {
        reserved_bytes,
        is_final_slice: false,
      } => {
        self.fallback_slice_guard = wave_budget;
        self.fallback_slice_bytes = reserved_bytes;
      }
    }
  }

  /// Collects completed slice slabs in exact deterministic `0..N` order, updates the sequential
  /// `Hasher::pack_checksum`, appends the final trailer on the last slice, frames each slab in
  /// place, and settles wave budget.
  fn finish_disk_wave(
    &mut self,
    results: Vec<PartialSliceResult>,
    in_flight: InFlightBatchGuard,
    wave_slices: &[PartialSliceSpan],
    per_slice_wire: &[u64],
    budget_source: WaveBudgetSource,
  ) -> Result<(), DirectStepError> {
    let (slots, first_err) =
      collect_partial_wave_results(results, wave_slices.len(), &mut self.reader);
    let Ok(Some(mut wave_budget)) = in_flight.disarm() else {
      drop(slots);
      return Err(DirectStepError::Terminal(DirectPackSlabError::Unavailable));
    };
    if let Some(err) = first_err {
      drop(slots);
      drop(wave_budget);
      return Err(self.map_slice_error(err));
    }
    let split_slabs = !matches!(
      budget_source,
      WaveBudgetSource::FallbackReserve {
        is_final_slice: false,
        ..
      }
    );
    self.checksum_and_queue_wave(
      slots,
      wave_slices,
      per_slice_wire,
      &mut wave_budget,
      split_slabs,
    )?;
    self.settle_wave_budget(wave_budget, budget_source);
    self.record_wave_verified_deltas(wave_slices)?;
    self.release_plan_if_done();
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
    split_slabs: bool,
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
      let slab_budget = if split_slabs {
        wave_budget.split(wire_charge)
      } else {
        ShardBudgetGuard::empty()
      };
      self.ready_slabs.push_back(ReadyWireSlab {
        wire: assembled.wire,
        budget: slab_budget,
      });
    }
    Ok(())
  }
}

/// Appends source offsets of unverified delta entries in `wave_slices` into `out` (which already
/// reserved capacity via `try_reserve_exact`).
fn collect_wave_unverified_offsets(
  plan: &PartialPackPlan,
  wave_slices: &[PartialSliceSpan],
  out: &mut Vec<u64>,
) {
  for &span in wave_slices {
    for entry in unverified_in_span(plan, span) {
      if out.try_reserve(1).is_ok() {
        out.push(entry.src_offset);
      }
    }
  }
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
  let extra = acquire_budget_preserving(Some(keep), delta)?;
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

/// A clone planned from its repository's table: what [`PartialPackParallel`] streams.
pub(crate) struct PlannedFromTable {
  key: PackTableKey,
  /// The packs of the source space the plan's offsets count in, by base.
  packs: Vec<SourcePack>,
  plan: PartialPackPlan,
  budget: ShardBudgetGuard,
  charged: u64,
}

/// The most bytes planning `kept` of `table_entries` entries (at most `thin_entries` thin deltas)
/// holds at once: each kept entry's copy, its base's place, its header's reference length, its
/// output offset and length and its planned form, each kept thin delta's `(kept_idx, base_name)`
/// record, and the lookup's word an entry.
fn planning_bytes(kept: usize, table_entries: usize, thin_entries: usize) -> Option<u64> {
  let word = core::mem::size_of::<u32>();
  let a_kept_entry = core::mem::size_of::<PackEntryMeta>()
    .checked_add(core::mem::size_of::<PlannedPartialEntry>())?
    .checked_add(core::mem::size_of::<u64>())?
    .checked_add(word.checked_mul(2)?)?
    .checked_add(core::mem::size_of::<u8>())?;
  let thin = thin_entries
    .min(kept)
    .checked_mul(core::mem::size_of::<(usize, u64)>())?;
  let lookup = table_entries.checked_mul(word)?;
  let total = kept
    .checked_mul(a_kept_entry)?
    .checked_add(thin)?
    .checked_add(lookup)?;
  u64::try_from(total).ok()
}

/// Brings `key`'s resident [`PackOrderTable`] up to the repository's last position, reading only
/// the rows it lacks, in A-783 slices.
async fn bring_table_up<F>(
  key: PackTableKey,
  packed: &PackedRepository,
  pace: &mut ShardTurnPace,
  mut lend_repo: F,
) -> Result<(), PartialRefused>
where
  F: FnMut(&mut dyn FnMut(&slates_git::store::Repository, &slates_vcs::ContentStore)),
{
  if with_cached_table_uncounted(key, |table| table.agrees_with(packed)) == Some(false) {
    forget_table(key);
  }
  let resident = with_cached_table_uncounted(key, |t| (t.objects(), t.has_ref_delta()));
  if let Some((objects, has_ref_delta)) = resident {
    record_table_hit();
    if has_ref_delta {
      return Err(PartialRefused::UnfitDelta);
    }
    if objects >= packed.objects {
      return Ok(());
    }
  }
  let reserved = reserve_build(key, packed).ok_or(PartialRefused::TableRoom)?;
  let built = reserved
    .populate(packed.format, pace, &mut lend_repo)
    .await
    .map_err(|err| match err {
      TablePopulateError::Room => PartialRefused::TableRoom,
      TablePopulateError::Rows => PartialRefused::TableRows,
    })?;
  grow_table(built).ok_or(PartialRefused::TableMoved)
}

/// Cooperatively brings the cached [`PackOrderTable`] up to the repository and computes
/// [`PartialPackPlan`] across A-783 slices without cloning the cached table or holding the shard
/// across quanta.
pub(crate) async fn plan_partial_pack_from_table<F>(
  repository: RepositoryId,
  seed: &PartialPackSeed,
  lend_repo: F,
) -> Result<PlannedFromTable, PartialRefused>
where
  F: FnMut(&mut dyn FnMut(&slates_git::store::Repository, &slates_vcs::ContentStore)),
{
  let owner = crate::state::current_owner().ok_or(PartialRefused::TableMoved)?;
  let key = PackTableKey { owner, repository };
  let mut pace = ShardTurnPace::start();
  bring_table_up(key, &seed.packed, &mut pace, lend_repo).await?;
  let (packs, entries, thin_entries, has_ref_delta) = with_cached_table_uncounted(key, |table| {
    let packs: Vec<SourcePack> = table
      .segments()
      .iter()
      .map(super::pack_table::PackSegment::source)
      .collect();
    (
      packs,
      table.entry_count(),
      table.thin_count(),
      table.has_ref_delta(),
    )
  })
  .ok_or(PartialRefused::TableMoved)?;
  if has_ref_delta {
    return Err(PartialRefused::UnfitDelta);
  }
  let charged = usize::try_from(seed.wanted.len())
    .ok()
    .and_then(|kept| planning_bytes(kept, entries, thin_entries))
    .ok_or(PartialRefused::PlanRoom)?;
  let budget = acquire_budget_preserving(Some(key), charged).ok_or(PartialRefused::PlanRoom)?;
  let plan =
    filter_and_plan_cached_cooperative(key, &seed.wanted, seed.packed.format, &mut pace).await?;
  Ok(PlannedFromTable {
    key,
    packs,
    plan,
    budget,
    charged,
  })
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
  let planned = match plan_partial_pack_from_table(repository, seed, lend_repo).await {
    Ok(planned) => planned,
    Err(refused) => return Ok(leave_to_loose(refused)),
  };
  let Some(mut stream) = stream_of(planned, seed, wire_spec) else {
    return Ok(leave_to_loose(PartialRefused::PlanRoom));
  };
  match stream.prepare_first_wave().await {
    Ok(()) => Ok(Some(stream)),
    Err(PrepareFirstWaveError::Fallback(reason)) => Ok(leave_to_loose(reason)),
    Err(PrepareFirstWaveError::Terminal(err)) => Err(err),
  }
}

/// Counts why a clone is left to the serial stream, which then sends it.
fn leave_to_loose(refused: PartialRefused) -> Option<Box<PartialPackParallel>> {
  let _ = crate::state::with_state_counted(|state| state.count(refused.counter(), 1));
  None
}

/// The stream of a planned clone, its plan's charge settled to what it holds: `None` where the
/// shard keeps no landed packs or cannot hold the plan.
fn stream_of(
  planned: PlannedFromTable,
  seed: &PartialPackSeed,
  (head, band_packet_cap): (&[u8], Option<core::num::NonZeroUsize>),
) -> Option<Box<PartialPackParallel>> {
  let PlannedFromTable {
    key,
    packs,
    mut plan,
    budget,
    charged,
  } = planned;
  let (disk, packs) = crate::state::with_state(|state| {
    let disk = state.vcs_disk.clone()?;
    let content = state.vcs_stores.content()?;
    let packs: Vec<StoredPack> = packs
      .iter()
      .map(|source| StoredPack {
        base: source.base,
        identity: content.object_identity(&source.pack).0,
      })
      .collect();
    Some((disk, packs))
  })
  .flatten()?;
  let workers = crate::bulk_pool::worker_count();
  let slice_target = derived_partial_slice_bytes(plan.output_pack_len, workers).get();
  let mut slices = partition_partial_slices(&plan, slice_target);
  if slices.is_empty() {
    return None;
  }
  let max_extent_bytes =
    crate::vcs_store::parallel_read::derived_extent_bytes(plan.output_pack_len, workers, None)
      .map(|d| d.get())
      .unwrap_or(PIECE_BYTES);
  populate_slice_suffix_peaks(&plan, &mut slices, max_extent_bytes, band_packet_cap)?;
  plan.entries.shrink_to_fit();
  slices.shrink_to_fit();
  let remaining_slices: VecDeque<PartialSliceSpan> = slices.into();
  let held = measure_plan_heap_bytes(&plan, &remaining_slices)?;
  let plan_budget = reconcile_plan_budget(key, budget, charged, held)?;
  Some(Box::new(PartialPackParallel {
    disk,
    table_key: key,
    packs,
    format: seed.packed.format,
    whole_repo_filtered: seed.whole_repo_filtered,
    band_packet_cap,
    pending_head: head.to_vec(),
    max_extent_bytes,
    plan,
    remaining_slices,
    hasher: Some(Hasher::pack_checksum(seed.packed.format)),
    reader: None,
    ready_slabs: VecDeque::new(),
    plan_budget,
    fallback_slice_guard: ShardBudgetGuard::empty(),
    fallback_slice_bytes: 0,
    emitted_any: false,
  }))
}

#[cfg(test)]
mod tests {
  use std::collections::BTreeSet;

  use super::*;
  use crate::vcs_http::Exchange as HttpExchange;
  use crate::vcs_http::git::upload::StoreLender;
  use crate::vcs_http::git::{GitServices, Start, UploadServices};
  use crate::vcs_store::upload::{ShardStores, pack_table};
  use slates_git::http::{Service, Version};
  use slates_git::object_name::{Kind, ObjectId, name_of};
  use slates_git::pktline::{self, Packet};
  use slates_git::receive::Outcome;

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
  fn make_verified_extents(pack: &[u8]) -> Vec<SourceExtent> {
    assert!(pack.len() <= PIECE_BYTES);
    let base_off = to_u64(slates_store::log::SEAL_PREAMBLE_BYTES);
    let payload_len = to_u64(pack.len());
    let id = *blake3::hash(pack).as_bytes();
    vec![SourceExtent {
      base: 0,
      extent: VerifiedExtent {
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
      },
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

  /// Builds a valid packfile in `format` and its exact offset-sorted [`PackEntryMeta`] table.
  fn build_pack_and_meta_in(
    format: ObjectFormat,
    specs: &[EntrySpec<'_>],
  ) -> (Vec<u8>, Vec<PackEntryMeta>) {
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
        thin: false,
        crc32,
      });
    }
    let mut hasher = Hasher::pack_checksum(format);
    hasher.update(&pack);
    let checksum = hasher.finish().unwrap();
    pack.extend_from_slice(checksum.as_bytes());
    (pack, metas)
  }

  /// Builds a valid SHA-1 packfile and its exact offset-sorted [`PackEntryMeta`] table.
  fn build_pack_and_meta(specs: &[EntrySpec<'_>]) -> (Vec<u8>, Vec<PackEntryMeta>) {
    build_pack_and_meta_in(ObjectFormat::Sha1, specs)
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
    v2_fetch_req(want, ofs_delta, Some("blob:none"))
  }

  /// Builds a protocol v2 `fetch` request with optional `ofs-delta` and an optional filter.
  fn v2_fetch_req(want: ObjectId, ofs_delta: bool, filter: Option<&str>) -> Vec<u8> {
    let mut req = Vec::new();
    let format_line = format!("object-format={}\n", want.format().name());
    pktline::write(Packet::Data(b"command=fetch\n"), &mut req).unwrap();
    pktline::write(Packet::Data(b"agent=git/2.50.1\n"), &mut req).unwrap();
    pktline::write(Packet::Data(format_line.as_bytes()), &mut req).unwrap();
    pktline::write(Packet::Delim, &mut req).unwrap();
    if ofs_delta {
      pktline::write(Packet::Data(b"ofs-delta\n"), &mut req).unwrap();
    }
    if let Some(filter) = filter {
      let line = format!("filter {filter}\n");
      pktline::write(Packet::Data(line.as_bytes()), &mut req).unwrap();
    }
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
    push_main(&daemon, repository, (None, tip), pack);
    (store, daemon, repository)
  }

  /// Pushes `pack`, moving `refs/heads/main` from its first commit to its second.
  fn push_main(
    daemon: &crate::Daemon,
    repository: slates_db::catalog::RepositoryId,
    (from, to): (Option<ObjectId>, ObjectId),
    pack: &[u8],
  ) {
    let format = to.format();
    let from = from.unwrap_or_else(|| ObjectId::null(format));
    let mut request = Vec::new();
    let format_cap = match format {
      ObjectFormat::Sha1 => "",
      ObjectFormat::Sha256 => " object-format=sha256",
    };
    let line = format!("{from} {to} refs/heads/main\0report-status ofs-delta{format_cap}\n");
    pktline::write(Packet::Data(line.as_bytes()), &mut request).unwrap();
    pktline::write(Packet::Flush, &mut request).unwrap();
    request.extend_from_slice(pack);
    let received = crate::git_push::tests::pushed_on(daemon, repository, &request);
    let moved = |outcome: &Outcome| matches!(outcome, Outcome::Ok(_));
    assert!(
      !received.outcomes.is_empty() && received.outcomes.iter().all(moved),
      "the push landed: {:?} {:?}",
      received.unpacked,
      received.outcomes
    );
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
    /// The names of the objects the pack unpacked to.
    ids: BTreeSet<ObjectId>,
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
    let format = crate::vcs_store::git_format(record.format).unwrap();
    let complete = ok && fixed_len.is_none_or(|len| len == to_u64(wire.len()));
    let ids: Option<BTreeSet<ObjectId>> = complete.then(|| {
      let pack = extract_pack_from_v2_wire(&wire);
      slates_git::unpack::read_whole(
        &pack,
        format,
        &slates_git::unpack::NoIndex,
        &mut Admission::new(u64::MAX),
      )
      .map(|unpacked| unpacked.objects.iter().map(|object| object.id).collect())
      .unwrap_or_default()
    });
    CloneRun {
      fixed_len,
      sent: wire.len(),
      ok,
      slices: get_cnt(PARTIAL_PARALLEL_SLICES) - slices_before,
      table_hits: get_cnt(pack_table::PACK_ORDER_TABLE_HITS) - hits_before,
      unpacked_objects: ids.as_ref().map(BTreeSet::len),
      ids: ids.unwrap_or_default(),
    }
  }

  /// The packs `repository`'s objects lie in.
  fn landed_packs(repository: slates_db::catalog::RepositoryId) -> PackedRepository {
    ShardStores
      .lend_objects(repository, |served, _| packed_repository(served.repository))
      .flatten()
      .expect("every object lies in a landed pack")
  }

  /// Verifies live `plan_budget` charge and 0-byte leak on stream drop for `repository`.
  async fn verify_plan_budget_live_and_release(
    repository: slates_db::catalog::RepositoryId,
  ) -> (bool, u64) {
    let packed = landed_packs(repository);
    let wanted = Positions::span(0, packed.objects - 1);
    let seed = PartialPackSeed {
      packed,
      wanted,
      whole_repo_filtered: true,
    };
    let unreserved = || {
      crate::state::with_state(|s| {
        s.store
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
      assert_eq!(
        run.slices,
        0,
        "{name} clone #{}: pre-emit fallback must NEVER report PARTIAL_PARALLEL_SLICES > 0: {run:?}",
        idx + 1
      );
    }
  }

  /// Shape: 256 KiB whole-tree payload size used by multi-wave partial-clone test histories.
  const MULTI_WAVE_TREE_BYTES: usize = 256 << 10;

  /// Derives a tight initial `ShardBudget` headroom for the multi-wave tree-history fixture from
  /// the live shard's `BulkPool` worker count and page-derived slice/extent ceilings.
  ///
  /// Must run on a daemon shard thread so `crate::bulk_pool::worker_count()` sees the live helper
  /// pool: across every core count (2/3/4/6/10/18+ cores, 4 KiB or 16 KiB pages), the returned
  /// room fits Wave 1 (1 slice) plus `fallback_slice_guard` and table/plan overhead while keeping
  /// `derived_wave_budget_cap(room - tail_peak)` below two slices so Wave 2+ always remains.
  fn multi_wave_test_room_for_pool(total_out_bytes: u64, max_entry_bytes: u64) -> u64 {
    /// Shape: extra pieces covering commit entries and sideband framing overhead on one slice.
    const SLICE_OVERHEAD_PIECES: u64 = 2;
    /// Shape: extra pieces covering `PackOrderTable`, `plan_budget`, and pre-emit delta verify.
    const TABLE_PLAN_SLACK_PIECES: u64 = 8;

    let workers = crate::bulk_pool::worker_count();
    let slice_target = to_u64(derived_partial_slice_bytes(total_out_bytes, workers).get());
    let max_extent =
      crate::vcs_store::parallel_read::derived_extent_bytes(total_out_bytes, workers, None)
        .map(|d| to_u64(d.get()))
        .unwrap_or(to_u64(PIECE_BYTES));
    let piece = to_u64(PIECE_BYTES);
    let slice_wire_bound = slice_target
      .saturating_add(max_entry_bytes)
      .saturating_add(piece.saturating_mul(SLICE_OVERHEAD_PIECES));
    let aligned_ext_bound = max_extent.saturating_add(piece);
    let slice_peak_bound = slice_wire_bound
      .saturating_add(aligned_ext_bound)
      .saturating_add(max_entry_bytes);
    slice_wire_bound
      .saturating_add(slice_peak_bound)
      .saturating_add(piece.saturating_mul(TABLE_PLAN_SLACK_PIECES))
  }

  /// Pins shard admittable to the live pool's multi-wave headroom, runs cold -> warm -> evict ->
  /// cold -> warm clones, and asserts exact `200 OK`, `Content-Length`, object completeness, and
  /// `plan_budget` hygiene.
  fn assert_four_clone_cycle(name: &str, variant: DeltaLinkVariant) {
    let (pack, tip, expected_objects) =
      build_multi_wave_tree_history(24, MULTI_WAVE_TREE_BYTES, variant);
    let pack_len = to_u64(pack.len());
    let (_store, daemon, repository) = push_raw_pack_on_daemon(name, &pack, tip);
    let req = v2_filtered_fetch_req(tip, true);
    let (clones, plan_charged_live, budget_leak) = crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let _ = pack_table::evict_all();
        let keep_budget = multi_wave_test_room_for_pool(pack_len, to_u64(MULTI_WAVE_TREE_BYTES));
        let pinned = crate::state::with_state(|s| {
          let take = s.store.admittable().saturating_sub(keep_budget);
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
      build_multi_wave_tree_history(24, MULTI_WAVE_TREE_BYTES, DeltaLinkVariant::InPackRef);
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
    assert_four_clone_cycle("w13-2-a2-late-ref", DeltaLinkVariant::InPackRef);
    assert_four_clone_cycle(
      "w13-2-a2-late-noncanon",
      DeltaLinkVariant::NonCanonicalSizeOfs,
    );
    assert_four_clone_cycle("w13-2-a2-late-ofs-ctrl", DeltaLinkVariant::CanonicalOfs);
    assert_concurrent_unpinned_ref_delta_clones();
  }

  /// Independent quadratic brute-force reference oracle for [`clip_extents_for_ranges`].
  fn brute_force_clip_extents(
    wave_extents: &[SourceExtent],
    ranges: &[(u64, u64)],
  ) -> Vec<SourceExtent> {
    let mut out: Vec<SourceExtent> = Vec::new();
    for &(req_start, req_end) in ranges {
      for extent in wave_extents {
        let Some(clipped) = clip_source_extent(extent, req_start, req_end) else {
          continue;
        };
        push_deduped_clipped(&mut out, clipped).unwrap();
      }
    }
    out
  }

  /// Builds synthetic `KeyedBlocks` extents covering `blocks` consecutive blocks starting at
  /// `first_block`.
  fn synthetic_keyed_extent(first_block: u64, blocks: usize) -> SourceExtent {
    let piece = PIECE_BYTES;
    SourceExtent {
      base: 0,
      extent: VerifiedExtent {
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
      },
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
      assert_eq!(g.span(), e.span());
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
    let extents: Vec<SourceExtent> = (0..RANGE_COUNT)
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
      assert_eq!(ext.extent.log_offset, to_u64(idx * 3) * piece);
      assert_eq!(ext.extent.read_len, PIECE_BYTES);
    }
  }

  /// Builds synthetic interleaved `(Tree 300 B, Blob 30 KiB)` pack metadata spanning `> 5 GiB`.
  fn build_interleaved_over_4gib_metas(pairs: usize) -> (Vec<PackEntryMeta>, Positions) {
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
          thin: false,
          crc32: 0,
        });
        at += u64::from(len);
      }
    }
    (metas, wanted)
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
    let (metas, wanted) = build_interleaved_over_4gib_metas(180_000);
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
            },
            packs: vec![StoredPack {
              base: 0,
              identity: [7_u8; 32],
            }],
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
            fallback_slice_guard: ShardBudgetGuard::empty(),
            fallback_slice_bytes: 0,
            emitted_any: false,
          };
          let mut waves = 0_usize;
          while !stream.remaining_slices.is_empty() {
            let wave = stream.pop_wave_slices(0);
            assert!(!wave.is_empty());
            let built = build_wave_places(&stream.plan, &wave, &stream.packs, max_extent_bytes)
              .expect("every popped wave must fit under MAX_PLAN_SEGMENT_BYTES");
            let total_bytes = built.asked.total_bytes;
            assert!(
              total_bytes <= MAX_PLAN_SEGMENT_BYTES && total_bytes < u64::from(u32::MAX),
              "wave {waves} source bytes {total_bytes} must stay < u32::MAX"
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

  /// Verifies [`pack_table::sort_by_offset`] matches the standard sort across empty, singleton,
  /// sorted, reverse-sorted and 2,048 pseudo-random inputs, the last in packs whose offsets take
  /// three bytes and five (an odd and an even count of passes, and past `u32::MAX`).
  async fn verify_cooperative_sort_oracle() -> bool {
    let make_meta = |off: u64, pos: u32| PackEntryMeta {
      offset: off,
      raw_len: 10,
      obj_len: 10,
      position: pos,
      base_position: NO_BASE_POSITION,
      kind: Kind::Blob.pack_number(),
      delta_verified: true,
      thin: false,
      crc32: 0,
    };
    let mut rng = 0x9e37_79b9_7f4a_7c15_u64;
    let mut random_case = Vec::with_capacity(2_048);
    for idx in 0..2_048_u32 {
      rng = rng.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
      random_case.push(make_meta((rng >> 16) % 100_000, idx));
    }
    let wide_case: Vec<PackEntryMeta> = random_case
      .iter()
      .map(|meta| make_meta(meta.offset << 20 | meta.offset, meta.position))
      .collect();
    let deep_case: Vec<PackEntryMeta> = random_case
      .iter()
      .map(|meta| make_meta(meta.offset << 24 | meta.offset, meta.position))
      .collect();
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
      wide_case,
      deep_case,
    ];
    let mut pace = ShardTurnPace::start();
    let mut sort_ok = true;
    for mut case in cases {
      let mut expected = case.clone();
      expected.sort_by_key(|entry| entry.offset);
      let pack_len = expected.last().map_or(1, |entry| entry.offset + 1);
      let sorted = pack_table::sort_by_offset(&mut case, pack_len, None, &mut pace).await;
      sort_ok &= sorted.is_ok() && case == expected;
    }
    sort_ok
  }

  /// W13.2-A2 R1 P3 cooperative `PackOrderTable` build test:
  /// 1) Verifies zero-bloat padding layout (`size_of::<PackEntryMeta>() == 40`,
  ///    `size_of::<PlannedPartialEntry>() == 48`).
  /// 2) Verifies `sort_by_offset` matches the standard stable sort across edge cases (empty, 1,
  ///    sorted, reverse-sorted, all-duplicate, and 2,048 pseudo-random entries at three widths).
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
        let packed = landed_packs(repository);
        let wanted = Positions::span(0, packed.objects);
        let seed = PartialPackSeed {
          packed,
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
        let count = planned.as_ref().map_or(0, |found| found.plan.entries.len());
        drop(planned);
        let _ = pack_table::evict_all();
        (peer_ran, count, sort_ok)
      },
      std::time::Duration::from_secs(120),
    );
    daemon.stop();
    assert!(
      sort_oracle_ok,
      "sort_by_offset must match the standard stable sort"
    );
    assert_eq!(planned_entries, 2_002);
    assert!(
      peer_ran_before_finish,
      "cooperative PackOrderTable build must yield on Shard 0 so peer task runs before finish"
    );
  }

  /// The objects of a small history whose second version grows the first, as bytes and names.
  struct TwoVersions {
    format: ObjectFormat,
    large_blob: Vec<u8>,
    small_blob: Vec<u8>,
    trees: [Vec<u8>; 3],
    commits: [Vec<u8>; 3],
    pushed_blob: Vec<u8>,
  }

  /// One tree row for a regular file in `format`.
  fn tree_row_in(format: ObjectFormat, name: &str, blob: &[u8]) -> Vec<u8> {
    let mut row = format!("100644 {name}\0").into_bytes();
    row.extend_from_slice(name_of(format, Kind::Blob, blob).unwrap().as_bytes());
    row
  }

  /// One SHA-1 tree row for a regular file.
  fn tree_row(name: &str, blob: &[u8]) -> Vec<u8> {
    tree_row_in(ObjectFormat::Sha1, name, blob)
  }

  /// A commit of `tree` on `parent` in `format`.
  fn commit_of_in(format: ObjectFormat, tree: &[u8], parent: Option<&[u8]>) -> Vec<u8> {
    let tree = name_of(format, Kind::Tree, tree).unwrap();
    let parent = parent.map_or_else(String::new, |commit| {
      let id = name_of(format, Kind::Commit, commit).unwrap();
      format!("parent {id}\n")
    });
    format!(
      "tree {tree}\n{parent}author A <a@b> 1700000000 +0000\ncommitter A <a@b> 1700000000 +0000\n\nc\n"
    )
    .into_bytes()
  }

  /// A SHA-1 commit of `tree` on `parent`.
  fn commit_of(tree: &[u8], parent: Option<&[u8]>) -> Vec<u8> {
    commit_of_in(ObjectFormat::Sha1, tree, parent)
  }

  impl TwoVersions {
    /// Three SHA-1 commits, each tree the one before with a row more; the first two are the first
    /// push's.
    fn new() -> TwoVersions {
      Self::with_format(ObjectFormat::Sha1)
    }

    /// Three commits in `format`, each tree the one before with a row more; the first two are the
    /// first push's.
    fn with_format(format: ObjectFormat) -> TwoVersions {
      let large_blob = vec![b'L'; 300];
      let small_blob = b"a small blob\n".to_vec();
      let pushed_blob = b"the blob of the second push\n".to_vec();
      let first = tree_row_in(format, "a", &large_blob);
      let second = [first.clone(), tree_row_in(format, "b", &small_blob)].concat();
      let third = [second.clone(), tree_row_in(format, "c", &pushed_blob)].concat();
      let root = commit_of_in(format, &first, None);
      let child = commit_of_in(format, &second, Some(&root));
      let pushed = commit_of_in(format, &third, Some(&child));
      TwoVersions {
        format,
        large_blob,
        small_blob,
        trees: [first, second, third],
        commits: [root, child, pushed],
        pushed_blob,
      }
    }

    /// The delta that grows tree `version` into the next.
    fn growth(&self, version: usize) -> Vec<u8> {
      let (from, to) = (&self.trees[version], &self.trees[version + 1]);
      test_append_delta(from.len(), from.len(), &to[from.len()..])
    }

    fn id(kind: Kind, bytes: &[u8]) -> ObjectId {
      name_of(ObjectFormat::Sha1, kind, bytes).unwrap()
    }

    fn object_id(&self, kind: Kind, bytes: &[u8]) -> ObjectId {
      name_of(self.format, kind, bytes).unwrap()
    }

    /// The names of the first `versions` versions' commits and trees.
    fn history(&self, versions: usize) -> BTreeSet<ObjectId> {
      let commits = self.commits[..versions].iter();
      let trees = self.trees[..versions].iter();
      commits
        .map(|commit| self.object_id(Kind::Commit, commit))
        .chain(trees.map(|tree| self.object_id(Kind::Tree, tree)))
        .collect()
    }

    /// The first push: two versions, the second tree an `OFS_DELTA` on the first.
    fn first_push(&self) -> Vec<u8> {
      let growth = self.growth(0);
      build_pack_and_meta_in(
        self.format,
        &[
          EntrySpec::Whole(Kind::Commit, &self.commits[1]),
          EntrySpec::Whole(Kind::Commit, &self.commits[0]),
          EntrySpec::Whole(Kind::Tree, &self.trees[0]),
          EntrySpec::OfsDelta {
            base_idx: 2,
            kind: Kind::Tree,
            delta: &growth,
            obj_len: to_u64(self.trees[1].len()),
          },
          EntrySpec::Whole(Kind::Blob, &self.large_blob),
          EntrySpec::Whole(Kind::Blob, &self.small_blob),
        ],
      )
      .0
    }

    /// The second push as `git push` sends it: a thin pack, its tree a `REF_DELTA` on the tree the
    /// first push landed.
    fn thin_push(&self) -> Vec<u8> {
      let growth = self.growth(1);
      build_pack_and_meta_in(
        self.format,
        &[
          EntrySpec::Whole(Kind::Commit, &self.commits[2]),
          EntrySpec::RefDelta {
            base_idx: 0,
            base_id: self.object_id(Kind::Tree, &self.trees[1]),
            kind: Kind::Tree,
            delta: &growth,
            obj_len: to_u64(self.trees[2].len()),
          },
          EntrySpec::Whole(Kind::Blob, &self.pushed_blob),
        ],
      )
      .0
    }

    /// The second push holding a second copy of the tree the first landed, its own tree an
    /// `OFS_DELTA` on that copy, which the repository indexes where it first lay.
    fn push_with_a_second_copy(&self) -> Vec<u8> {
      let growth = self.growth(1);
      build_pack_and_meta_in(
        self.format,
        &[
          EntrySpec::Whole(Kind::Commit, &self.commits[2]),
          EntrySpec::Whole(Kind::Tree, &self.trees[1]),
          EntrySpec::OfsDelta {
            base_idx: 1,
            kind: Kind::Tree,
            delta: &growth,
            obj_len: to_u64(self.trees[2].len()),
          },
          EntrySpec::Whole(Kind::Blob, &self.pushed_blob),
        ],
      )
      .0
    }
  }

  /// Runs `requests` in turn as filtered clones on `daemon`'s first shard.
  fn clones_of(
    daemon: &crate::Daemon,
    repository: slates_db::catalog::RepositoryId,
    requests: Vec<Vec<u8>>,
  ) -> Vec<CloneRun> {
    crate::test_store::run_on_first(
      daemon,
      move || async move {
        let mut runs = Vec::with_capacity(requests.len());
        for request in &requests {
          runs.push(run_filtered_clone_once(repository, request).await);
        }
        runs
      },
      std::time::Duration::from_secs(120),
    )
  }

  /// How often a clone on `daemon`'s first shard was left to the serial stream for `refused`.
  fn times_refused(daemon: &crate::Daemon, refused: PartialRefused) -> u64 {
    crate::test_store::run_on_first(
      daemon,
      move || async move {
        crate::state::with_state(|state| {
          let counted = state.refusals.get(refused.counter());
          counted.copied().unwrap_or(0)
        })
        .unwrap()
      },
      std::time::Duration::from_secs(30),
    )
  }

  /// Takes everything the shard's own ledger holds free, as a daemon that has just taken a push or
  /// served a clone does, the pool left as it was.
  fn fill_own_ledger(daemon: &crate::Daemon) -> (u64, u64) {
    crate::test_store::run_on_first(
      daemon,
      move || async move {
        crate::state::with_state(|state| {
          let free = state.store.budget.admittable();
          state.store.grow(free).expect("the ledger's own free room");
          (state.store.budget.admittable(), state.store.admittable())
        })
        .unwrap()
      },
      std::time::Duration::from_secs(30),
    )
  }

  /// Do: push one pack, leave the shard's own ledger no free room while the pool has plenty, then
  /// clone with `blob:none` and with `blob:limit=128`. Expect: both clones are assembled from the
  /// pack and hold exactly the objects the filter keeps. The table's share was once taken of the
  /// shard's own ledger, so on a live daemon no clone of `git/git` was ever assembled
  /// (2026-12-10: 17.0 MB asked, 9.0 MB allowed).
  #[test]
  fn a_clone_is_assembled_while_the_shards_own_ledger_is_full() {
    let history = TwoVersions::new();
    let tip = TwoVersions::id(Kind::Commit, &history.commits[1]);
    let (_store, daemon, repository) =
      push_raw_pack_on_daemon("w13-2-a2-full-ledger", &history.first_push(), tip);
    let (own, with_the_pool) = fill_own_ledger(&daemon);
    let runs = clones_of(
      &daemon,
      repository,
      vec![
        v2_fetch_req(tip, true, Some("blob:none")),
        v2_fetch_req(tip, true, Some("blob:limit=128")),
      ],
    );
    daemon.stop();

    assert_eq!(own, 0, "the shard's own ledger holds nothing free");
    assert!(with_the_pool > 0, "the pool still has room to claim");
    let without_blobs = history.history(2);
    let mut with_small_blobs = without_blobs.clone();
    with_small_blobs.insert(TwoVersions::id(Kind::Blob, &history.small_blob));
    for (run, expected) in runs.iter().zip([without_blobs, with_small_blobs]) {
      assert!(run.slices > 0, "assembled from the pack: {run:?}");
      assert_eq!(run.ids, expected);
    }
    assert_eq!(runs[0].fixed_len, Some(to_u64(runs[0].sent)), "its length");
  }

  /// Do: push a pack, clone, push a thin pack as `git push` does (its tree a `REF_DELTA` on a tree
  /// the first push landed), then clone with `blob:none`, with `blob:limit=128` and whole. Expect:
  /// every clone is assembled, holds exactly the objects of both packs its filter keeps, and finds
  /// the first pack's entries still resident.
  #[test]
  fn a_clone_after_a_thin_push_is_assembled_from_both_packs() {
    let history = TwoVersions::new();
    let tips = [1, 2].map(|at: usize| TwoVersions::id(Kind::Commit, &history.commits[at]));
    let (_store, daemon) = crate::test_store::audit_daemon_stored();
    // The push fixture reads a thin delta's base through the store's own synchronous calls, which
    // bring no let-go window back as a daemon's push does.
    crate::test_store::keep_landed(&daemon);
    let repository = crate::git_push::tests::git_repository_on(&daemon, "w13-2-a2-two-packs");
    push_main(&daemon, repository, (None, tips[0]), &history.first_push());
    let before = clones_of(
      &daemon,
      repository,
      vec![v2_filtered_fetch_req(tips[0], true)],
    );
    push_main(
      &daemon,
      repository,
      (Some(tips[0]), tips[1]),
      &history.thin_push(),
    );
    let filters = [Some("blob:none"), Some("blob:limit=128"), None];
    let after = clones_of(
      &daemon,
      repository,
      filters
        .map(|filter| v2_fetch_req(tips[1], true, filter))
        .into(),
    );
    let serial = clones_of(
      &daemon,
      repository,
      filters
        .map(|filter| v2_fetch_req(tips[1], false, filter))
        .into(),
    );
    daemon.stop();

    assert_eq!((before[0].table_hits, before[0].ids.len()), (0, 4));
    assert!(before[0].slices > 0, "one pack: {:?}", before[0]);
    let without_blobs = history.history(3);
    let mut with_small_blobs = without_blobs.clone();
    with_small_blobs.insert(TwoVersions::id(Kind::Blob, &history.small_blob));
    with_small_blobs.insert(TwoVersions::id(Kind::Blob, &history.pushed_blob));
    let mut whole = with_small_blobs.clone();
    whole.insert(TwoVersions::id(Kind::Blob, &history.large_blob));
    for (at, expected) in [without_blobs, with_small_blobs, whole].iter().enumerate() {
      let (run, serial) = (&after[at], &serial[at]);
      assert!(run.slices > 0, "{:?} assembled: {run:?}", filters[at]);
      assert_eq!(run.table_hits, 1, "the first pack's entries were resident");
      assert_eq!(&run.ids, expected, "{:?}", filters[at]);
      assert_eq!(
        (serial.slices, &serial.ids),
        (0, expected),
        "the serial oracle"
      );
    }
  }

  /// A second push whose deltas no rewrite can carry, the clone's filter, what the clone must hold
  /// and why it is left to the serial stream.
  struct LeftToSerial {
    name: &'static str,
    second_push: Vec<u8>,
    tip: ObjectId,
    filter: &'static str,
    expected: BTreeSet<ObjectId>,
    refused: PartialRefused,
  }

  /// A second push of `blobs` under one tree grown from the first push's last, with the names of
  /// its commit and tree.
  fn push_of_blobs(
    history: &TwoVersions,
    rows: &[(&str, &[u8])],
    entries: Vec<EntrySpec<'_>>,
  ) -> (Vec<u8>, ObjectId, BTreeSet<ObjectId>) {
    let mut tree = history.trees[1].clone();
    for (name, blob) in rows {
      tree.extend_from_slice(&tree_row(name, blob));
    }
    let commit = commit_of(&tree, Some(&history.commits[1]));
    let mut specs = entries;
    specs.push(EntrySpec::Whole(Kind::Commit, &commit));
    specs.push(EntrySpec::Whole(Kind::Tree, &tree));
    let (pack, _) = build_pack_and_meta(&specs);
    let tip = TwoVersions::id(Kind::Commit, &commit);
    let mut ids = history.history(2);
    ids.extend([tip, TwoVersions::id(Kind::Tree, &tree)]);
    (pack, tip, ids)
  }

  /// The second pushes of [`a_delta_no_rewrite_carries_leaves_the_clone_to_the_serial_stream`].
  fn pushes_left_to_serial(history: &TwoVersions) -> Vec<LeftToSerial> {
    let large = vec![b'X'; 300];
    let small = [vec![b'X'; 40], b"!".to_vec()].concat();
    let shrink = test_append_delta(large.len(), 40, b"!");
    let small_id = TwoVersions::id(Kind::Blob, &small);
    let rows: [(&str, &[u8]); 2] = [("x", &large), ("y", &small)];
    let mut blob_ids = BTreeSet::from([small_id]);
    blob_ids.insert(TwoVersions::id(Kind::Blob, &history.small_blob));

    let in_pack_reference = EntrySpec::RefDelta {
      base_idx: 0,
      base_id: TwoVersions::id(Kind::Blob, &large),
      kind: Kind::Blob,
      delta: &shrink,
      obj_len: to_u64(small.len()),
    };
    let (by_name, by_name_tip, mut by_name_ids) = push_of_blobs(
      history,
      &rows,
      vec![EntrySpec::Whole(Kind::Blob, &large), in_pack_reference],
    );
    by_name_ids.extend(blob_ids.iter().copied());
    by_name_ids.extend([&history.large_blob, &large].map(|blob| TwoVersions::id(Kind::Blob, blob)));

    let in_pack_offset = EntrySpec::OfsDelta {
      base_idx: 0,
      kind: Kind::Blob,
      delta: &shrink,
      obj_len: to_u64(small.len()),
    };
    let (open, open_tip, mut open_ids) = push_of_blobs(
      history,
      &rows,
      vec![EntrySpec::Whole(Kind::Blob, &large), in_pack_offset],
    );
    open_ids.extend(blob_ids.iter().copied());
    vec![
      LeftToSerial {
        name: "a base in its own pack named by object name",
        second_push: by_name,
        tip: by_name_tip,
        filter: "blob:limit=1000",
        expected: by_name_ids,
        refused: PartialRefused::FirstWave,
      },
      LeftToSerial {
        name: "a second copy of a base landed before",
        second_push: history.push_with_a_second_copy(),
        tip: TwoVersions::id(Kind::Commit, &history.commits[2]),
        filter: "blob:none",
        expected: history.history(3),
        refused: PartialRefused::UnfitDelta,
      },
      LeftToSerial {
        name: "a small blob on a base the filter leaves out",
        second_push: open,
        tip: open_tip,
        filter: "blob:limit=128",
        expected: open_ids,
        refused: PartialRefused::OpenChain,
      },
    ]
  }

  /// Do: after a first push, land a second pack holding each delta no rewrite can carry, and clone
  /// twice. Expect: each clone is left to the serial stream, counted by its reason, and holds
  /// exactly the objects its filter keeps.
  #[test]
  fn a_delta_no_rewrite_carries_leaves_the_clone_to_the_serial_stream() {
    let history = TwoVersions::new();
    let first_tip = TwoVersions::id(Kind::Commit, &history.commits[1]);
    for case in pushes_left_to_serial(&history) {
      let (_store, daemon, repository) =
        push_raw_pack_on_daemon("w13-2-a2-left", &history.first_push(), first_tip);
      push_main(
        &daemon,
        repository,
        (Some(first_tip), case.tip),
        &case.second_push,
      );
      let request = v2_fetch_req(case.tip, true, Some(case.filter));
      let runs = clones_of(&daemon, repository, vec![request.clone(), request]);
      let refused = times_refused(&daemon, case.refused);
      daemon.stop();
      assert!(refused > 0, "{}: counted by its reason", case.name);
      for run in &runs {
        assert!(run.ok, "{}: {run:?}", case.name);
        assert_eq!(run.slices, 0, "{}: {run:?}", case.name);
        assert_eq!(run.ids, case.expected, "{}", case.name);
      }
    }
  }

  /// Do: fetch one blob by name from a repository of 2,002 objects, as a partial clone does when it
  /// first reads a file. Expect: the blob alone comes back, and no table of every object is built
  /// for it.
  #[test]
  fn a_lazy_fetch_of_one_blob_builds_no_table() {
    let (pack, tip) = build_wide_blob_pack(2_000);
    let (_store, daemon, repository) = push_raw_pack_on_daemon("w13-2-a2-lazy", &pack, tip);
    let blob = TwoVersions::id(Kind::Blob, b"wide-blob-0000007\n");
    let runs = clones_of(&daemon, repository, vec![v2_fetch_req(blob, true, None)]);
    let table_bytes = crate::test_store::run_on_first(
      &daemon,
      || async { pack_table::cached_bytes() },
      std::time::Duration::from_secs(30),
    );
    daemon.stop();
    assert!(runs[0].ok, "{:?}", runs[0]);
    assert_eq!(runs[0].ids, BTreeSet::from([blob]));
    assert_eq!((runs[0].slices, table_bytes), (0, 0));
  }

  /// Do: check a thin delta's header, then the same header for an in-pack delta, one naming another
  /// base, and an offset header for a thin delta. Expect: the first passes, a base named the wrong
  /// way is left to the serial stream, and a pack that names another base than the index is corrupt.
  #[test]
  fn a_thin_deltas_header_must_name_the_base_the_index_names() {
    let base = TwoVersions::id(Kind::Tree, b"the base");
    let other = TwoVersions::id(Kind::Tree, b"another base");
    let entry = |thin: bool, src_base: u64| PlannedPartialEntry {
      src_offset: 1_000,
      src_raw_len: 100,
      src_base,
      out_offset: 900,
      dst_raw_len: 100,
      dst_ofs_dist: 10,
      kind: Kind::Tree.pack_number(),
      delta_verified: false,
      thin,
      crc32: 0,
    };
    let header = |representation: Representation| {
      let mut bytes = Vec::new();
      let header = Header {
        representation,
        size: 70,
      };
      entry::write(header, 1_000, &mut bytes).unwrap();
      bytes
    };
    let judged = |entry: PlannedPartialEntry, header: &[u8]| {
      verify_delta_entry_header(entry, header, ObjectFormat::Sha1).map(|_| ())
    };
    let by_name = header(Representation::RefDelta { base });
    let by_offset = header(Representation::OfsDelta { base: 500 });
    assert!(judged(entry(true, base_name(&base)), &by_name).is_ok());
    assert!(judged(entry(false, 500), &by_offset).is_ok());
    for (wrong_way, header) in [
      (entry(false, 500), &by_name),
      (entry(true, base_name(&base)), &by_offset),
    ] {
      let refused = judged(wrong_way, header);
      assert!(matches!(
        refused,
        Err(SliceAssembleError::RefDeltaOrLengthDrift)
      ));
    }
    for (another, header) in [
      (entry(true, base_name(&other)), &by_name),
      (entry(false, 600), &by_offset),
    ] {
      let refused = judged(another, header);
      assert!(matches!(refused, Err(SliceAssembleError::Corrupt)));
    }
  }

  /// Plans `repository` from `PACK_ORDER_CACHE`, pinning `state.store.admittable()` to
  /// `keep_bytes` on the first `lend_repo` call (strictly after `reserve_build` and before
  /// `sort_by_offset`), then releasing the pin before returning.
  async fn plan_pinning_before_sort(
    repository: slates_db::catalog::RepositoryId,
    seed: &PartialPackSeed,
    keep_bytes: u64,
  ) -> Result<(), PartialRefused> {
    let mut pinned = 0_u64;
    let res = plan_partial_pack_from_table(repository, seed, |visit| {
      if pinned == 0 {
        pinned = crate::state::with_state(|s| {
          let take = s.store.admittable().saturating_sub(keep_bytes);
          s.store.grow(take).expect("pin before sort");
          take
        })
        .unwrap();
      }
      let _ = ShardStores.lend_objects(repository, |served, _| {
        visit(served.repository, served.store);
      });
    })
    .await
    .map(|_| ());
    if pinned > 0 {
      crate::state::with_state(|s| {
        s.store
          .budget
          .release(slates_mem::budget::Reservation { bytes: pinned });
      });
    }
    res
  }

  /// Do: (a) cache an idle repository's `PackOrderTable`, then build a second repository's table
  /// whose `sort_by_offset` scratch exceeds remaining headroom once `reserve_build` finishes;
  /// (b) repeat with an empty cache so no idle table can be evicted.
  /// Expect: (a) `sort_by_offset` evicts the idle LRU table and succeeds; (b) budget refusal is
  /// reported as `PartialRefused::TableRoom` (never misreported as `PartialRefused::TableRows`),
  /// with zero budget leak.
  #[test]
  fn sort_scratch_evicts_idle_lru_and_reports_table_room_on_refusal() {
    let (idle_pack, idle_tip) = build_wide_blob_pack(512);
    let (target_pack, target_tip) = build_wide_blob_pack(64);
    let (_store, daemon) = crate::test_store::audit_daemon_stored();
    let repo_idle = crate::git_push::tests::git_repository_on(&daemon, "w13-2-a2-sort-idle");
    let repo_target = crate::git_push::tests::git_repository_on(&daemon, "w13-2-a2-sort-target");
    push_main(&daemon, repo_idle, (None, idle_tip), &idle_pack);
    push_main(&daemon, repo_target, (None, target_tip), &target_pack);

    let (evicted_res, idle_evicted, target_cached, refused_res, budget_leak) =
      crate::test_store::run_on_first(
        &daemon,
        move || async move {
          let unreserved = || {
            crate::state::with_state(|s| {
              s.store
                .admittable()
                .saturating_add(s.store.budget.retained())
            })
            .unwrap()
          };
          let _ = pack_table::evict_all();
          let before = unreserved();
          let owner = crate::state::current_owner().unwrap();
          let idle_key = PackTableKey {
            owner,
            repository: repo_idle,
          };
          let target_key = PackTableKey {
            owner,
            repository: repo_target,
          };
          let seed_of = |repo| {
            let packed = landed_packs(repo);
            let wanted = Positions::span(0, packed.objects);
            PartialPackSeed {
              packed,
              wanted,
              whole_repo_filtered: false,
            }
          };
          let seed_idle = seed_of(repo_idle);
          let seed_target = seed_of(repo_target);

          // Warm `repo_idle` in `PACK_ORDER_CACHE`.
          let warm = plan_partial_pack_from_table(repo_idle, &seed_idle, |visit| {
            let _ = ShardStores.lend_objects(repo_idle, |served, _| {
              visit(served.repository, served.store);
            });
          })
          .await;
          assert!(warm.is_ok(), "warm idle table must build: {:?}", warm.err());
          drop(warm);

          // Pin headroom below `target` sort scratch (66 * 40 = 2,640 B); idle table (~20.5 KiB)
          // must be evicted so `repo_target` succeeds.
          /// Shape: 1 KiB headroom strictly below 66-entry (2,640 B) sort scratch.
          const BELOW_SORT_SCRATCH: u64 = 1_024;
          let evicted_res =
            plan_pinning_before_sort(repo_target, &seed_target, BELOW_SORT_SCRATCH).await;
          let idle_evicted = with_cached_table_uncounted(idle_key, |_| ()).is_none();
          let target_cached = with_cached_table_uncounted(target_key, |_| ()).is_some();

          // With an empty cache, the same pressure must refuse as `TableRoom` (not `TableRows`).
          let _ = pack_table::evict_all();
          let refused_res =
            plan_pinning_before_sort(repo_target, &seed_target, BELOW_SORT_SCRATCH).await;

          let _ = pack_table::evict_all();
          let after = unreserved();
          (
            evicted_res,
            idle_evicted,
            target_cached,
            refused_res,
            before.saturating_sub(after),
          )
        },
        std::time::Duration::from_secs(120),
      );
    daemon.stop();

    assert_eq!(
      evicted_res,
      Ok(()),
      "sort scratch must evict idle LRU table"
    );
    assert!(idle_evicted, "idle LRU table must have been evicted");
    assert!(target_cached, "target table must remain cached");
    assert_eq!(
      refused_res,
      Err(PartialRefused::TableRoom),
      "sort scratch budget refusal must report TableRoom, never TableRows"
    );
    assert_eq!(budget_leak, 0, "must leak 0 ShardBudget bytes");
  }

  /// Creates a SHA-256 Git repository `name` on `daemon`'s first shard.
  fn sha256_git_repository_on(
    daemon: &crate::Daemon,
    name: &str,
  ) -> slates_db::catalog::RepositoryId {
    crate::test_store::create_on(
      daemon,
      0,
      &crate::git_push::tests::owner(),
      (
        name,
        slates_ipc::protocol::VcsTool::Git,
        slates_ipc::protocol::ObjectFormat::Sha256,
        "main",
      ),
    )
    .0
  }

  /// Asserts one SHA-256 thin-push clone run fired `PartialPackParallel`, latched exact
  /// `Content-Length` when `expect_fixed_len` is `true`, unpacked 32-byte SHA-256 IDs matching
  /// `expected`, and agreed with `oracle`.
  fn assert_sha256_thin_clone_run(
    filter: Option<&str>,
    expect_fixed_len: bool,
    run: &CloneRun,
    oracle: &CloneRun,
    expected: &BTreeSet<ObjectId>,
  ) {
    assert!(
      run.ok && run.slices > 0 && run.table_hits == 1,
      "SHA-256 {filter:?} must assemble via warm parallel table: {run:?}"
    );
    let expected_fixed = expect_fixed_len.then_some(to_u64(run.sent));
    assert_eq!(
      run.fixed_len, expected_fixed,
      "SHA-256 {filter:?} Content-Length latch"
    );
    assert_eq!(&run.ids, expected, "SHA-256 {filter:?}");
    let all_32_byte = run
      .ids
      .iter()
      .all(|id| id.format() == ObjectFormat::Sha256 && id.as_bytes().len() == 32);
    assert!(
      all_32_byte,
      "every unpacked object ID must be 32-byte SHA-256"
    );
    assert_eq!(
      (oracle.slices, &oracle.ids),
      (0, expected),
      "SHA-256 serial oracle"
    );
  }

  /// Do: create a SHA-256 (`format.raw_len() == 32`) multi-pack repository, push Pack 1, clone
  /// cold, push thin Pack 2 containing a 32-byte `REF_DELTA` referencing a tree in Pack 1, then
  /// clone with `blob:none`, `blob:limit=128`, and whole against the serial oracle.
  /// Expect: `PartialPackParallel` fires (`slices > 0`), hits the warm Pack 1 table, rewrites the
  /// 32-byte `REF_DELTA` -> `OFS_DELTA`, latches exact `Content-Length`, and produces valid
  /// SHA-256 packs unpacking to the exact expected 32-byte object IDs.
  #[test]
  fn sha256_thin_push_clone_rewrites_32_byte_ref_delta_and_latches_content_length() {
    let format = ObjectFormat::Sha256;
    assert_eq!(format.raw_len(), 32);
    let history = TwoVersions::with_format(format);
    let tips = [1, 2].map(|at: usize| history.object_id(Kind::Commit, &history.commits[at]));
    let (_store, daemon) = crate::test_store::audit_daemon_stored();
    crate::test_store::keep_landed(&daemon);
    let repository = sha256_git_repository_on(&daemon, "w13-2-a2-sha256-two-packs");
    push_main(&daemon, repository, (None, tips[0]), &history.first_push());
    let before = clones_of(
      &daemon,
      repository,
      vec![v2_filtered_fetch_req(tips[0], true)],
    );
    push_main(
      &daemon,
      repository,
      (Some(tips[0]), tips[1]),
      &history.thin_push(),
    );
    let filters = [Some("blob:none"), Some("blob:limit=128"), None];
    let after = clones_of(
      &daemon,
      repository,
      filters
        .map(|filter| v2_fetch_req(tips[1], true, filter))
        .into(),
    );
    let serial = clones_of(
      &daemon,
      repository,
      filters
        .map(|filter| v2_fetch_req(tips[1], false, filter))
        .into(),
    );
    daemon.stop();

    assert_eq!((before[0].table_hits, before[0].ids.len()), (0, 4));
    assert!(
      before[0].slices > 0 && before[0].fixed_len == Some(to_u64(before[0].sent)),
      "SHA-256 Pack 1 assembled with exact Content-Length: {:?}",
      before[0]
    );
    let without_blobs = history.history(3);
    let mut with_small_blobs = without_blobs.clone();
    with_small_blobs.insert(history.object_id(Kind::Blob, &history.small_blob));
    with_small_blobs.insert(history.object_id(Kind::Blob, &history.pushed_blob));
    let mut whole = with_small_blobs.clone();
    whole.insert(history.object_id(Kind::Blob, &history.large_blob));
    let expect_fixed = [true, false, true];
    for (at, expected) in [without_blobs, with_small_blobs, whole].iter().enumerate() {
      assert_sha256_thin_clone_run(
        filters[at],
        expect_fixed[at],
        &after[at],
        &serial[at],
        expected,
      );
    }
  }

  /// Releases a synthetic test budget pin back to the active shard.
  fn release_test_budget_pin(bytes: u64) {
    if bytes > 0 {
      crate::state::with_state(|s| {
        s.store
          .budget
          .release(slates_mem::budget::Reservation { bytes });
      })
      .unwrap();
    }
  }

  /// Pins `state.store.admittable()` down to `keep_bytes`, returning the bytes pinned.
  fn squeeze_shard_admittable_to(keep_bytes: u64) -> u64 {
    crate::state::with_state(|s| {
      let take = s.store.admittable().saturating_sub(keep_bytes);
      if take > 0 {
        s.store.grow(take).expect("squeeze shard budget");
      }
      take
    })
    .unwrap()
  }

  /// Live unreserved `ShardBudget` headroom on the current shard (`admittable + retained`).
  fn shard_unreserved_budget_now() -> u64 {
    crate::state::with_state(|s| {
      s.store
        .admittable()
        .saturating_add(s.store.budget.retained())
    })
    .unwrap()
  }

  /// Lets every window of `pack` go from RAM onto disk, returning `(away_windows, total_windows)`.
  fn let_pack_windows_go(daemon: &crate::Daemon, pack: &[u8]) -> (usize, usize) {
    let pack = pack.to_vec();
    crate::daemon::observe_first(daemon, move |state| {
      let window = state.vcs_stores.content().unwrap().window();
      let ids: Vec<slates_vcs::ContentId> =
        pack.chunks(window).map(slates_vcs::ContentId::of).collect();
      crate::vcs_store::homes::landed_pack_here(state, slates_vcs::ContentId::of(&pack));
      crate::vcs_store::within_budget(state, 0, |stores| {
        let content = stores.content_mut().unwrap();
        for id in &ids {
          content.mark_landed(id);
        }
      });
      for id in &ids {
        let _ = crate::vcs_store::let_go_read(state, id);
      }
      let content = state.vcs_stores.content().unwrap();
      (
        ids.iter().filter(|id| content.is_away(id)).count(),
        ids.len(),
      )
    })
  }

  /// Outcome of driving one `HttpExchange` clone while a peer squeezes free room to `room_left`
  /// after every emitted chunk.
  struct SteadyRoomCloneResult {
    fixed_len: Option<u64>,
    sent: usize,
    ended: Result<(), String>,
    slices: u64,
    ids: BTreeSet<ObjectId>,
    budget_leak: i128,
  }

  /// Drives one V2 upload-pack exchange starting with `start_room` bytes free and squeezing free
  /// room to `room_left` after the first bytes emit.
  async fn run_clone_in_steady_room(
    repository: slates_db::catalog::RepositoryId,
    request: &[u8],
    (start_room, room_left): (u64, u64),
  ) -> SteadyRoomCloneResult {
    let _ = pack_table::evict_all();
    let before = shard_unreserved_budget_now();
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
    let read_slices = || {
      crate::state::with_state(|s| {
        s.refusals
          .get(PARTIAL_PARALLEL_SLICES)
          .copied()
          .unwrap_or(0)
      })
      .unwrap()
    };
    let slices_before = read_slices();
    let mut pinned = squeeze_shard_admittable_to(start_room);
    let mut services = UploadServices::new(ShardStores, 256 << 10, 5_000_000_000);
    let mut ex = services.start(&start).unwrap();
    ex.run_body_bytes(request).await.unwrap();
    ex.run_body_end().await.unwrap();
    let fixed_len = HttpExchange::fixed_reply_len(&ex);
    let (mut wire, mut scratch) = (Vec::new(), Vec::new());
    let ended = loop {
      match HttpExchange::reply_into(
        &mut ex,
        &mut scratch,
        crate::vcs_http::ClientGone::never(),
        |chunk| wire.extend_from_slice(chunk),
      )
      .await
      {
        Ok(true) => {
          if !wire.is_empty() {
            pinned = pinned.saturating_add(squeeze_shard_admittable_to(room_left));
          }
          slates_rt::futures::yield_now().await;
        }
        Ok(false) => break Ok(()),
        Err(err) => break Err(format!("{err:?}")),
      }
    };
    let ids = if ended.is_ok() {
      unpack_v2_pack_ids(&wire, ObjectFormat::Sha1).unwrap_or_default()
    } else {
      BTreeSet::new()
    };
    drop(ex);
    release_test_budget_pin(pinned);
    let _ = pack_table::evict_all();
    let after = shard_unreserved_budget_now();
    SteadyRoomCloneResult {
      fixed_len,
      sent: wire.len(),
      ended,
      slices: read_slices().saturating_sub(slices_before),
      ids,
      budget_leak: i128::from(before) - i128::from(after),
    }
  }

  /// Unpacks object IDs from a V2 sideband upload-pack reply for oracle comparison.
  fn unpack_v2_pack_ids(wire: &[u8], format: ObjectFormat) -> Option<BTreeSet<ObjectId>> {
    let raw = extract_pack_from_v2_wire(wire);
    slates_git::unpack::read_whole(
      &raw,
      format,
      &slates_git::unpack::NoIndex,
      &mut Admission::new(u64::MAX),
    )
    .ok()
    .map(|unpacked| unpacked.objects.iter().map(|object| object.id).collect())
  }

  /// Outcome of driving [`PartialPackParallel`] directly under a post-Wave-1 budget drain.
  struct SqueezedPartialOutcome {
    promised: u64,
    sent_wire: usize,
    ended: Result<(), String>,
    budget_leak: i128,
  }

  /// Drains all remaining slabs from `stream`, returning `(added_wire_bytes, completion_result)`.
  async fn drain_partial_stream_to_end(
    stream: &mut PartialPackParallel,
  ) -> (usize, Result<(), String>) {
    let mut added = 0_usize;
    let ended = loop {
      match stream.next_slab().await {
        Ok(step) => {
          added = added.saturating_add(step.bytes.len());
          if !step.more {
            break Ok(());
          }
        }
        Err(DirectStepError::FallbackPreEmit) => break Err("FallbackPreEmit".to_string()),
        Err(DirectStepError::Terminal(err)) => break Err(format!("Terminal({err:?})")),
      }
    };
    (added, ended)
  }

  /// Spawns a peer shard task that drains `admittable` to `room_left` and holds it until `stop`.
  fn spawn_squeeze_peer_task(
    room_left: u64,
    stop: &'static core::sync::atomic::AtomicBool,
    gone: &'static core::sync::atomic::AtomicBool,
  ) {
    use core::sync::atomic::Ordering;
    let task = slates_rt::futures::spawn(async move {
      let taken = squeeze_shard_admittable_to(room_left);
      while !stop.load(Ordering::Acquire) {
        let _ = slates_rt::futures::sleep(1_000_000).await;
      }
      release_test_budget_pin(taken);
      gone.store(true, Ordering::Release);
    })
    .unwrap();
    slates_rt::futures::detach(task).unwrap();
  }

  /// Drives `PartialPackParallel` directly: drains Wave 1, drains `admittable` to `room_left`
  /// either before Wave 2 sizing (`inside_wave == false`) or concurrently mid-wave
  /// (`inside_wave == true`), and verifies complete delivery with zero budget leak.
  async fn drive_squeezed_partial_stream(
    repository: slates_db::catalog::RepositoryId,
    (start_room, room_left): (u64, u64),
    inside_wave: bool,
  ) -> SqueezedPartialOutcome {
    use core::sync::atomic::{AtomicBool, Ordering};
    let _ = pack_table::evict_all();
    let before = shard_unreserved_budget_now();
    let pinned = squeeze_shard_admittable_to(start_room);
    let packed = landed_packs(repository);
    let wanted = Positions::span(0, packed.objects);
    let seed = PartialPackSeed {
      packed,
      wanted,
      whole_repo_filtered: false,
    };
    let mut stream = try_start_partial_pack_parallel(
      repository,
      &seed,
      (b"", core::num::NonZeroUsize::new(65_515)),
      |visit| {
        let _ = ShardStores.lend_objects(repository, |served, _| {
          visit(served.repository, served.store);
        });
      },
    )
    .await
    .unwrap()
    .expect("PartialPackParallel must start under derived initial room");
    let promised = stream.output_pack_len();
    let mut sent_wire = 0_usize;
    while !stream.ready_slabs.is_empty() {
      let step = stream.next_slab().await.map_err(|_| ()).unwrap();
      sent_wire = sent_wire.saturating_add(step.bytes.len());
    }
    assert!(
      !stream.remaining_slices.is_empty(),
      "later wave must remain"
    );
    let stop: &'static AtomicBool = Box::leak(Box::new(AtomicBool::new(false)));
    let gone: &'static AtomicBool = Box::leak(Box::new(AtomicBool::new(false)));
    let squeezed = if inside_wave {
      spawn_squeeze_peer_task(room_left, stop, gone);
      0
    } else {
      gone.store(true, Ordering::Release);
      squeeze_shard_admittable_to(room_left)
    };
    let (more_wire, ended) = drain_partial_stream_to_end(&mut stream).await;
    sent_wire = sent_wire.saturating_add(more_wire);
    drop(stream);
    stop.store(true, Ordering::Release);
    while !gone.load(Ordering::Acquire) {
      let _ = slates_rt::futures::sleep(1_000_000).await;
    }
    release_test_budget_pin(squeezed);
    release_test_budget_pin(pinned);
    let _ = pack_table::evict_all();
    let after = shard_unreserved_budget_now();
    SqueezedPartialOutcome {
      promised,
      sent_wire,
      ended,
      budget_leak: i128::from(before) - i128::from(after),
    }
  }

  /// Two-pack fixture whose Pack 1 and late-blob Pack 2 windows are all `Away` on disk.
  struct AwayLateBlobFixture {
    daemon: crate::Daemon,
    repository: slates_db::catalog::RepositoryId,
    tip: ObjectId,
    _store: crate::test_store::TestStore,
  }

  /// Pushes a multi-wave tree history plus a second pack holding one `blob_bytes`-byte blob and
  /// evicts every window of both packs to disk (`Away`).
  fn push_away_late_large_blob_fixture(blob_bytes: usize) -> AwayLateBlobFixture {
    let (first, tip, _) =
      build_multi_wave_tree_history(24, 256 << 10, DeltaLinkVariant::CanonicalOfs);
    let (store, daemon, repository) = push_raw_pack_on_daemon("w13-2-a2-rev-g", &first, tip);
    let big = vec![b'B'; blob_bytes];
    let tree = tree_row("big", &big);
    let tree_id = name_of(ObjectFormat::Sha1, Kind::Tree, &tree).unwrap();
    let commit = format!(
      "tree {tree_id}\nparent {tip}\nauthor A <a@b> 1700000001 +0000\ncommitter A <a@b> 1700000001 +0000\n\nbig\n"
    )
    .into_bytes();
    let next = name_of(ObjectFormat::Sha1, Kind::Commit, &commit).unwrap();
    let (second, _) = build_pack_and_meta(&[
      EntrySpec::Whole(Kind::Commit, &commit),
      EntrySpec::Whole(Kind::Tree, &tree),
      EntrySpec::Whole(Kind::Blob, &big),
    ]);
    push_main(&daemon, repository, (Some(tip), next), &second);
    let away = (
      let_pack_windows_go(&daemon, &first),
      let_pack_windows_go(&daemon, &second),
    );
    assert_eq!(away.0.0, away.0.1, "Pack 1 windows must be Away");
    assert_eq!(away.1.0, away.1.1, "Pack 2 windows must be Away");
    AwayLateBlobFixture {
      daemon,
      repository,
      tip: next,
      _store: store,
    }
  }

  /// Verifies the `6 MiB` serial control and `64 MiB` parallel control runs for the late-blob test.
  fn assert_late_large_object_controls(serial_control: &CloneRun, ample_control: &CloneRun) {
    assert!(serial_control.ok, "serial control at 6 MiB must succeed");
    assert!(
      ample_control.ok
        && ample_control.slices > 0
        && ample_control.fixed_len == Some(to_u64(ample_control.sent)),
      "parallel control at 64 MiB must assemble whole: {:?}",
      ample_control
    );
  }

  /// Verifies one tight-room parallel clone completed with the serial object set and never emitted
  /// a mismatched latched `Content-Length`.
  fn assert_tight_room_parallel_fallback_run(
    idx: usize,
    run: &CloneRun,
    serial_control: &CloneRun,
  ) {
    assert!(
      run.ok && run.ids == serial_control.ids,
      "parallel clone #{idx} at 6 MiB must complete whole without mid-body abort: {run:?}"
    );
    if let Some(fixed) = run.fixed_len {
      assert_eq!(
        fixed,
        to_u64(run.sent),
        "latched Content-Length must match sent bytes"
      );
    }
  }

  /// W13.2-A2 P2 regression (`rev_v3_g`): Do push a multi-wave tree history followed by a second
  /// pack holding a single `4 MiB` blob, let every window go to disk, and run full clones under
  /// `6 MiB` steady free room (serial and parallel) and `64 MiB` free room (parallel).
  /// Expect: under `6 MiB` free room where the `4 MiB` slice's peak exceeds free room, the
  /// parallel path falls back cleanly BEFORE latching `Content-Length` (never aborting mid-body),
  /// delivering the whole repository; under `64 MiB` free room it assembles in parallel with exact
  /// `Content-Length`, zero budget leak.
  #[test]
  fn late_large_object_under_tight_room_falls_back_pre_emit_and_never_aborts_mid_body() {
    /// Shape: 4 MiB blob pushed in Pack 2 whose single-slice peak exceeds 6 MiB free room.
    const LATE_BLOB_BYTES: usize = 4 << 20;
    /// Shape: 6 MiB steady free room where serial completes and parallel must never mid-body abort.
    const TIGHT_ROOM: u64 = 6 << 20;
    /// Shape: 64 MiB ample room where parallel must assemble all slices.
    const AMPLE_ROOM: u64 = 64 << 20;

    let fixture = push_away_late_large_blob_fixture(LATE_BLOB_BYTES);
    let repository = fixture.repository;
    let (parallel, serial) = (
      v2_fetch_req(fixture.tip, true, None),
      v2_fetch_req(fixture.tip, false, None),
    );
    let (runs, budget_leak) = crate::test_store::run_on_first(
      &fixture.daemon,
      move || async move {
        let _ = pack_table::evict_all();
        crate::state::with_state(|s| crate::vcs_store::git_encode::give_back_idle(s, repository))
          .unwrap();
        let before = shard_unreserved_budget_now();
        let mut out = Vec::new();
        for (request, room) in [
          (&serial, TIGHT_ROOM),
          (&parallel, TIGHT_ROOM),
          (&parallel, TIGHT_ROOM),
          (&parallel, AMPLE_ROOM),
        ] {
          let pinned = squeeze_shard_admittable_to(room);
          let run = run_filtered_clone_once(repository, request).await;
          release_test_budget_pin(pinned);
          out.push(run);
        }
        let _ = pack_table::evict_all();
        crate::state::with_state(|s| crate::vcs_store::git_encode::give_back_idle(s, repository))
          .unwrap();
        let after = shard_unreserved_budget_now();
        (out, i128::from(before) - i128::from(after))
      },
      std::time::Duration::from_secs(100),
    );
    let wave_room_refusals = times_refused(&fixture.daemon, PartialRefused::WaveRoom);
    fixture.daemon.stop();

    assert_late_large_object_controls(&runs[0], &runs[3]);
    for (idx, run) in runs[1..=2].iter().enumerate() {
      assert_tight_room_parallel_fallback_run(idx, run, &runs[0]);
    }
    assert!(
      wave_room_refusals >= 2,
      "6 MiB tight room must refuse late 4 MiB slice pre-emit via PartialRefused::WaveRoom: {wave_room_refusals}"
    );
    assert_eq!(
      budget_leak, 0,
      "must not leak ShardBudget bytes across tight-room fallback and parallel runs: leak={budget_leak}"
    );
  }

  /// Verifies one steady-squeeze `HttpExchange` parallel run completed with exact `Content-Length`,
  /// matched the serial oracle object set, used parallel slices, and leaked zero `ShardBudget`.
  fn assert_steady_room_parallel_exchange_run(
    room_left: u64,
    label: &str,
    run: &SteadyRoomCloneResult,
    expected_ids: &BTreeSet<ObjectId>,
  ) {
    assert!(
      run.ended.is_ok(),
      "{label} at room_left={room_left} must never abort mid-body: {:?}",
      run.ended
    );
    assert!(
      run.slices > 0,
      "{label} at room_left={room_left} must run parallel slices"
    );
    assert_eq!(
      run.fixed_len,
      Some(to_u64(run.sent)),
      "{label} at room_left={room_left} Content-Length must equal delivered bytes"
    );
    assert_eq!(
      &run.ids, expected_ids,
      "{label} at room_left={room_left} objects"
    );
    assert_eq!(
      run.budget_leak, 0,
      "{label} at room_left={room_left} zero budget leak"
    );
  }

  /// Verifies one direct `PartialPackParallel` drain under zero free room finished without error,
  /// delivered at least the promised byte count, and leaked zero `ShardBudget`.
  fn assert_squeezed_direct_partial_outcome(inside_wave: bool, outcome: &SqueezedPartialOutcome) {
    assert!(
      outcome.ended.is_ok(),
      "direct PartialPackParallel inside_wave={inside_wave} under 0 free room failed: {:?}",
      outcome.ended
    );
    assert!(
      to_u64(outcome.sent_wire) >= outcome.promised,
      "direct stream inside_wave={inside_wave} sent {} < promised {}",
      outcome.sent_wire,
      outcome.promised
    );
    assert_eq!(
      outcome.budget_leak, 0,
      "direct stream inside_wave={inside_wave} zero budget leak"
    );
  }

  /// W13.2-A2 P2 regression (`rev_v3_a2` + `rev_v3_a`): Do clone a multi-wave Away pack under
  /// pool-derived initial room while a peer squeezes remaining free room after Wave 1 down to
  /// `1 MiB`, `512 KiB`, and `0` bytes (both steady over `HttpExchange` and directly on
  /// `PartialPackParallel` before/inside Wave 2). Expect: every clone completes 100% of its
  /// latched `Content-Length`, matches the serial oracle object set, fires parallel slices, and
  /// leaks zero `ShardBudget`.
  #[test]
  fn parallel_partial_clone_completes_under_steady_post_emit_squeeze_and_total_drain() {
    let (pack, tip, _) =
      build_multi_wave_tree_history(24, MULTI_WAVE_TREE_BYTES, DeltaLinkVariant::CanonicalOfs);
    let pack_len = to_u64(pack.len());
    let (_store, daemon, repository) = push_raw_pack_on_daemon("w13-2-a2-rev-a2", &pack, tip);
    let (away_n, total_n) = let_pack_windows_go(&daemon, &pack);
    assert_eq!(away_n, total_n, "all pack windows must be Away");
    let (parallel, serial) = (
      v2_filtered_fetch_req(tip, true),
      v2_filtered_fetch_req(tip, false),
    );
    let (exchange_rows, direct_rows) = crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let start_room = multi_wave_test_room_for_pool(pack_len, to_u64(MULTI_WAVE_TREE_BYTES));
        let oracle = run_clone_in_steady_room(repository, &serial, (start_room, 1 << 20)).await;
        let mut exchange_rows = vec![(1 << 20, "serial", oracle)];
        for room_left in [1_u64 << 20, 1 << 19, 0] {
          let run = run_clone_in_steady_room(repository, &parallel, (start_room, room_left)).await;
          exchange_rows.push((room_left, "parallel", run));
        }
        let mut direct_rows = Vec::new();
        for inside_wave in [false, true] {
          direct_rows.push((
            inside_wave,
            drive_squeezed_partial_stream(repository, (start_room, 0), inside_wave).await,
          ));
        }
        (exchange_rows, direct_rows)
      },
      std::time::Duration::from_secs(120),
    );
    daemon.stop();

    let expected_ids = &exchange_rows[0].2.ids;
    assert!(
      exchange_rows[0].2.ended.is_ok() && !expected_ids.is_empty(),
      "serial oracle must succeed"
    );
    for (room_left, label, run) in &exchange_rows[1..] {
      assert_steady_room_parallel_exchange_run(*room_left, label, run, expected_ids);
    }
    for (inside_wave, outcome) in &direct_rows {
      assert_squeezed_direct_partial_outcome(*inside_wave, outcome);
    }
  }

  /// Observed results of growing a resident table under sort pressure (Probe C).
  struct SortGrowthCheck {
    refused_sort: Result<(), PartialRefused>,
    kept_after_refusal: Option<usize>,
    grown_sort: Result<(), PartialRefused>,
    target_segs_after: Option<usize>,
    idle_after: Option<usize>,
    budget_leak: i128,
  }

  /// W13.2-A2 P4 regression (`rev_v3_e` + Probe C): Do (a) warm an idle `PackOrderTable`, pin
  /// free room to `1 KiB`, and ask `acquire_budget_preserving` for more than `free + cached`;
  /// (b) grow a resident repository's table by a second pack while sort scratch does not fit,
  /// first with no idle table and then with an idle table present.
  /// Expect: (a) unsatisfiable request returns `None` leaving idle cached bytes completely intact;
  /// (b) refusal reports `PartialRefused::TableRoom` leaving the growing table at 1 segment, and
  /// with an idle table present the idle table is evicted while the growing table reaches 2
  /// segments in place with zero budget leak.
  #[test]
  fn unsatisfiable_budget_preserves_idle_tables_and_sort_spares_growing_table() {
    /// Shape: 1 KiB headroom strictly below sort scratch and unsatisfiable request thresholds.
    const TINY_HEADROOM: u64 = 1_024;
    let (_store, daemon) = crate::test_store::audit_daemon_stored();
    let idle = crate::git_push::tests::git_repository_on(&daemon, "w13-2-a2-rev-ec-idle");
    let target = crate::git_push::tests::git_repository_on(&daemon, "w13-2-a2-rev-ec-target");
    let (idle_pack, idle_tip) = build_wide_blob_pack(512);
    let (first_pack, first_tip) = build_wide_blob_pack(64);
    let (second_pack, second_tip) = build_wide_blob_pack(160);
    push_main(&daemon, idle, (None, idle_tip), &idle_pack);
    push_main(&daemon, target, (None, first_tip), &first_pack);

    let seed_of = |repo| {
      let packed = landed_packs(repo);
      let wanted = Positions::span(0, packed.objects);
      PartialPackSeed {
        packed,
        wanted,
        whole_repo_filtered: false,
      }
    };
    let segments_of = |repo| {
      let owner = crate::state::current_owner().unwrap();
      with_cached_table_uncounted(
        PackTableKey {
          owner,
          repository: repo,
        },
        |table| table.segments().len(),
      )
    };

    let (cached_before, refused_unsat, cached_after, target_segs_before) =
      crate::test_store::run_on_first(
        &daemon,
        move || async move {
          let _ = pack_table::evict_all();
          let warm = |repo| async move {
            plan_partial_pack_from_table(repo, &seed_of(repo), |visit| {
              let _ = ShardStores.lend_objects(repo, |served, _| {
                visit(served.repository, served.store);
              });
            })
            .await
            .is_ok()
          };
          assert!(warm(idle).await, "idle table must warm");
          let cached_before = pack_table::cached_bytes();
          let pinned = squeeze_shard_admittable_to(TINY_HEADROOM);
          let unsatisfiable = TINY_HEADROOM
            .saturating_add(cached_before)
            .saturating_add(1 << 20);
          let refused_unsat = acquire_budget_preserving(None, unsatisfiable).is_none();
          let cached_after = pack_table::cached_bytes();
          release_test_budget_pin(pinned);

          let _ = pack_table::evict_all();
          assert!(warm(target).await, "target Pack 1 table must warm");
          (
            cached_before,
            refused_unsat,
            cached_after,
            segments_of(target),
          )
        },
        std::time::Duration::from_secs(60),
      );
    push_main(&daemon, target, (Some(first_tip), second_tip), &second_pack);

    let growth = crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let refused_sort = plan_pinning_before_sort(target, &seed_of(target), TINY_HEADROOM).await;
        let kept_after_refusal = segments_of(target);
        let warm_idle = plan_partial_pack_from_table(idle, &seed_of(idle), |visit| {
          let _ = ShardStores.lend_objects(idle, |served, _| {
            visit(served.repository, served.store);
          });
        })
        .await
        .is_ok();
        assert!(warm_idle, "idle table must warm before growth");
        let before = shard_unreserved_budget_now().saturating_add(pack_table::cached_bytes());
        let grown_sort = plan_pinning_before_sort(target, &seed_of(target), TINY_HEADROOM).await;
        let target_segs_after = segments_of(target);
        let idle_after = segments_of(idle);
        let after = shard_unreserved_budget_now().saturating_add(pack_table::cached_bytes());
        SortGrowthCheck {
          refused_sort,
          kept_after_refusal,
          grown_sort,
          target_segs_after,
          idle_after,
          budget_leak: i128::from(before) - i128::from(after),
        }
      },
      std::time::Duration::from_secs(60),
    );
    daemon.stop();

    assert!(cached_before > 0 && refused_unsat);
    assert_eq!(
      cached_after, cached_before,
      "unsatisfiable acquire_budget_preserving must keep idle tables intact"
    );
    assert_eq!(target_segs_before, Some(1));
    assert_eq!(growth.refused_sort, Err(PartialRefused::TableRoom));
    assert_eq!(
      growth.kept_after_refusal,
      Some(1),
      "growing resident table must survive sort-pressure refusal"
    );
    assert_eq!(growth.grown_sort, Ok(()));
    assert_eq!(
      growth.target_segs_after,
      Some(2),
      "resident table must grow in place by evicting idle table"
    );
    assert_eq!(
      growth.idle_after, None,
      "idle table must be evicted under pressure"
    );
    assert_eq!(growth.budget_leak, 0, "must leak 0 ShardBudget bytes");
  }

  /// Builds a synthetic multi-entry plan with non-monotone entry sizes so slice peaks rise and
  /// fall across slices (exercising strict suffix-max drops on wave progression).
  fn build_non_uniform_peak_plan() -> PartialPackPlan {
    /// Shape: non-monotone raw entry sizes producing distinct rising/falling per-slice peaks.
    const ENTRY_LENS: [u32; 6] = [40_000, 320_000, 90_000, 510_000, 140_000, 30_000];
    let mut at = PACK_HEADER_LEN;
    let mut metas = Vec::with_capacity(ENTRY_LENS.len());
    let mut wanted = Positions::new();
    for (idx, &len) in ENTRY_LENS.iter().enumerate() {
      let position = u32::try_from(idx).unwrap();
      wanted.insert(u64::from(position));
      metas.push(PackEntryMeta {
        offset: at,
        raw_len: len,
        obj_len: u64::from(len),
        position,
        base_position: NO_BASE_POSITION,
        kind: Kind::Tree.pack_number(),
        delta_verified: true,
        thin: false,
        crc32: 0,
      });
      at += u64::from(len);
    }
    let max_pos = u32::try_from(metas.len() - 1).unwrap();
    filter_and_plan_entries(&metas, max_pos, false, &wanted, ObjectFormat::Sha1).unwrap()
  }

  /// W13.2-A2 v4 P3 (`rev_v4_p6`): Do populate `suffix_peak_bytes` once on a non-uniform
  /// multi-slice plan, pop slices in waves, push a slice back onto the front (mirroring permit
  /// cap / wave shrink), and drain to empty. Expect: `O(1)` front/tail `suffix_peak_bytes` equals
  /// the full-scan `max_slices_peak_upper_bound` oracle bit-for-bit at every step and drops to `0`
  /// when empty.
  #[test]
  fn suffix_max_slice_peak_matches_full_scan_across_pop_and_push_front() {
    /// Shape: 128 KiB target slice size splitting the non-uniform fixture into multiple slices.
    const SLICE_TARGET: usize = 128 << 10;
    /// Shape: 256 KiB extent cap exercising clipped-extent + boundary-entry peak estimation.
    const MAX_EXTENT: usize = 256 << 10;
    let band = core::num::NonZeroUsize::new(65_515);
    let plan = build_non_uniform_peak_plan();
    let mut slices = partition_partial_slices(&plan, SLICE_TARGET);
    assert!(slices.len() >= 4, "fixture must span >= 4 slices");
    populate_slice_suffix_peaks(&plan, &mut slices, MAX_EXTENT, band).unwrap();
    let mut remaining: VecDeque<PartialSliceSpan> = slices.into();
    let oracle = |deque: &VecDeque<PartialSliceSpan>| {
      max_slices_peak_upper_bound(&plan, deque.iter().copied(), MAX_EXTENT, band).unwrap()
    };
    let tail_oracle =
      max_slices_peak_upper_bound(&plan, remaining.iter().skip(1).copied(), MAX_EXTENT, band)
        .unwrap();
    assert_eq!(
      remaining.get(1).map_or(0_u64, |s| s.suffix_peak_bytes),
      tail_oracle,
      "pre-emit tail suffix-max must match full scan of remaining_slices[1..]"
    );
    let first = remaining.pop_front().unwrap();
    let second = remaining.pop_front().unwrap();
    assert_eq!(
      remaining.front().map_or(0_u64, |s| s.suffix_peak_bytes),
      oracle(&remaining)
    );
    remaining.push_front(second);
    assert_eq!(
      remaining.front().map_or(0_u64, |s| s.suffix_peak_bytes),
      oracle(&remaining),
      "push_front after wave shrink must restore exact suffix-max"
    );
    remaining.push_front(first);
    let mut distinct_peaks = BTreeSet::new();
    while !remaining.is_empty() {
      let fast = remaining.front().map_or(0_u64, |s| s.suffix_peak_bytes);
      assert_eq!(fast, oracle(&remaining));
      distinct_peaks.insert(fast);
      let _ = remaining.pop_front();
    }
    assert_eq!(remaining.front().map_or(0_u64, |s| s.suffix_peak_bytes), 0);
    assert!(
      distinct_peaks.len() >= 2,
      "non-vacuous: suffix-max must drop across waves: {distinct_peaks:?}"
    );
  }
}
