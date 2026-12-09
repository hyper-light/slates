//! `BulkPool` parallel verified extent read coordinator over `slates-store` (§4.17.1, Wave-13
//! Card 1).
//!
//! **Why this exists.** Every cold Git pack window (`read_through.rs`), Mercurial
//! `places_bytes_flat` batch, and Subversion `disk.texts` span previously serialized `pread` and
//! single-core per-64 KiB keyed BLAKE3 hashing on the single `StoreOwner` OS thread (`~38 ms` for
//! 153 MiB, plus `~38 ms` for Git's second single-core plain BLAKE3 pass).
//!
//! **How it works.**
//! 1. Calls [`StoreHandle::plan_verified_spans`] once on `StoreOwner` (`< 0.25 ms`, zero payload
//!    disk reads or hashing) to obtain an immutable [`VerifiedReadPlan`] plus a strictly read-only
//!    [`ImmutableLogReader`] (R1, R2, zero `unsafe`).
//! 2. Partitions extents into at most `max(1, bulk_pool::worker_count())` contiguous byte-balanced
//!    worker tasks (cloning `ImmutableLogReader` at most `worker_count() - 1` times and dropping
//!    every clone immediately when the batch finishes — bounded transient FDs, zero leaks).
//! 3. Computes worst-case peak RAM (`retained_bytes + worker_scratch_bytes + digest_bytes`) and
//!    reserves it from [`ParallelReadBudget`] (`ShardBudget` with cancellation-safe RAII drop
//!    guard, or explicit caller cap) **before** cloning extra FDs or allocating any output slabs.
//! 4. Executes [`read_and_verify_extent`] concurrently across all parked `BulkPool` helpers via
//!    [`crate::bulk_pool::run_batch_with_state`], automatically degrading to A-783 paced inline
//!    execution when `workers == 0` or TLS is absent (R8 single unified path), returning verified
//!    slabs (and optional fused L1-hot plain BLAKE3 window digests) in deterministic input order.

use core::fmt;
use core::ops::{Deref, Range};
use core::sync::atomic::{AtomicU64, Ordering};
use std::thread::ThreadId;

use slates_machine::{Derived, derived};
use slates_mem::budget::Reservation;
use slates_store::owner::{OwnerError, StoreHandle};
use slates_store::staging::Identity;
use slates_store::store::{PIECE_BYTES, StoreError};
use slates_store::texts::{FlatChunks, Place};
use slates_store::verify::{
  ExtentCopy, ImmutableLogReader, InlineSpan, VerifiedExtent, VerifiedReadPlan,
  read_and_verify_extent,
};

/// Cache-line-padded atomic counter (`#[repr(align(128))]`, `AGENTS.md` §3) updated at most once
/// per parallel read batch (never per block or per item).
#[repr(align(128))]
pub(crate) struct PaddedAtomicU64(AtomicU64);

impl PaddedAtomicU64 {
  const fn new() -> Self {
    Self(AtomicU64::new(0))
  }
}

impl Deref for PaddedAtomicU64 {
  type Target = AtomicU64;

  fn deref(&self) -> &Self::Target {
    &self.0
  }
}

/// Non-vacuity counter: total verified extent bytes read through `parallel_read`.
pub(crate) static STORE_PARALLEL_EXTENT_BYTES: PaddedAtomicU64 = PaddedAtomicU64::new();
/// Non-vacuity counter: parallel verified extent batches completed through `parallel_read`.
pub(crate) static STORE_PARALLEL_EXTENT_BATCHES: PaddedAtomicU64 = PaddedAtomicU64::new();
/// Non-vacuity counter: peak distinct `BulkPool` helper OS threads used in one `parallel_read`
/// batch.
pub(crate) static STORE_PARALLEL_HELPERS_MAX: PaddedAtomicU64 = PaddedAtomicU64::new();

/// Typed refusal returned by the parallel verified extent reader.
#[derive(Debug)]
pub(crate) enum ParallelReadError {
  /// The store owner rejected planning or was unavailable.
  Owner(OwnerError),
  /// Extent verification, bounds validation, or positional `pread` failed.
  Store(StoreError),
  /// Peak buffer demand exceeded admitted [`ParallelReadBudget`] room before any allocation.
  OverBudget {
    /// Total worst-case bytes required for this batch.
    needed: u64,
    /// Bytes currently admittable under the caller's budget.
    available: u64,
  },
}

impl fmt::Display for ParallelReadError {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::Owner(error) => write!(f, "store owner error: {error}"),
      Self::Store(error) => write!(f, "store verification error: {error}"),
      Self::OverBudget { needed, available } => {
        write!(
          f,
          "parallel extent read over budget: needed {needed} B, available {available} B"
        )
      }
    }
  }
}

impl From<OwnerError> for ParallelReadError {
  fn from(error: OwnerError) -> Self {
    Self::Owner(error)
  }
}

impl From<StoreError> for ParallelReadError {
  fn from(error: StoreError) -> Self {
    Self::Store(error)
  }
}

/// Admission authority charged before allocating worker scratch or output slabs (§4.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ParallelReadBudget {
  /// Reserve directly from the active shard's `ShardState::store.budget` with an RAII drop guard
  /// that releases the reservation on completion, error, or mid-await cancellation.
  Shard,
  /// Enforce an explicit caller-admitted byte ceiling (used off-shard or when the caller already
  /// holds a `ShardBudget` / `Admission` reservation).
  Cap(u64),
}

/// Optional tuning knobs for [`read_verified_spans`] and [`execute_verified_plan`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ParallelReadOptions {
  /// Optional per-extent cap in bytes (`None` derives from [`derived_extent_bytes`]).
  pub(crate) max_extent_bytes: Option<usize>,
  /// Optional fused L1-hot plain 256-bit BLAKE3 window size computed inside
  /// [`read_and_verify_extent`] during the keyed-verification pass.
  pub(crate) plain_window_bytes: Option<usize>,
}

/// Verified bytes and span mappings produced by one [`VerifiedExtent`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VerifiedSlab {
  /// Verified bytes for this extent (tight full extent bytes with zero extra copy when aligned,
  /// or compact extracted span bytes when unaligned/gapped).
  pub(crate) bytes: Vec<u8>,
  /// Mapping from byte offsets inside `self.bytes` into caller `flat_offset` positions.
  pub(crate) copies: Vec<ExtentCopy>,
  /// Fused plain BLAKE3 window digests over the extent when `plain_window_bytes` was requested.
  pub(crate) plain_digests: Vec<Identity>,
}

/// Verified output of [`read_verified_spans`] / [`execute_verified_plan`] in deterministic extent
/// and input-span order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VerifiedBatch {
  /// Verified slabs in exact `0..plan.extents.len()` order.
  pub(crate) slabs: Vec<VerifiedSlab>,
  /// Spans satisfied inline from staging (empty for landed `StoreOwner` reads).
  pub(crate) inline: Vec<InlineSpan>,
  /// Per-input-span `[start..end)` ranges inside the contiguous flat output buffer.
  pub(crate) span_ranges: Vec<Range<u32>>,
  /// Total requested output bytes across all input spans (`sum(place.len)`).
  pub(crate) total_bytes: usize,
}

impl VerifiedBatch {
  /// Packs all verified slabs and inline spans into one contiguous [`FlatChunks`] buffer in exact
  /// input-span order, avoiding copies on single-slab tight batches and avoiding pre-zero-fill on
  /// ordered monotonic batches.
  pub(crate) fn into_flat_chunks(mut self) -> Result<FlatChunks, ParallelReadError> {
    if self.inline.is_empty()
      && self.slabs.len() == 1
      && let Some(slab) = self.slabs.first()
      && slab_is_flat_identity(slab, self.total_bytes)
      && let Some(only) = self.slabs.pop()
    {
      return Ok(FlatChunks {
        data: only.bytes,
        ranges: self.span_ranges,
      });
    }
    if self.inline.is_empty() && slabs_tile_flat_in_order(&self.slabs, self.total_bytes) {
      let mut data = Vec::new();
      data
        .try_reserve_exact(self.total_bytes)
        .map_err(|_| StoreError::Sizing("parallel flat output past memory"))?;
      for slab in self.slabs {
        data.extend_from_slice(&slab.bytes);
      }
      return Ok(FlatChunks {
        data,
        ranges: self.span_ranges,
      });
    }
    scatter_into_flat_chunks(self)
  }
}

/// Returns whether a single slab's `copies` map `0..total_bytes` identically with zero reordering.
fn slab_is_flat_identity(slab: &VerifiedSlab, total_bytes: usize) -> bool {
  if slab.bytes.len() != total_bytes {
    return false;
  }
  let mut cursor = 0usize;
  for copy in &slab.copies {
    if copy.extent_offset != cursor || copy.flat_offset != cursor {
      return false;
    }
    let Some(next) = cursor.checked_add(copy.len) else {
      return false;
    };
    cursor = next;
  }
  cursor == total_bytes
}

/// Returns whether `slabs` cover `0..total_bytes` sequentially with zero gaps or reordering.
fn slabs_tile_flat_in_order(slabs: &[VerifiedSlab], total_bytes: usize) -> bool {
  let mut flat_cursor = 0usize;
  for slab in slabs {
    let mut slab_cursor = 0usize;
    for copy in &slab.copies {
      if copy.extent_offset != slab_cursor || copy.flat_offset != flat_cursor {
        return false;
      }
      let Some(next_slab) = slab_cursor.checked_add(copy.len) else {
        return false;
      };
      let Some(next_flat) = flat_cursor.checked_add(copy.len) else {
        return false;
      };
      slab_cursor = next_slab;
      flat_cursor = next_flat;
    }
    if slab_cursor != slab.bytes.len() {
      return false;
    }
  }
  flat_cursor == total_bytes
}

/// General scatter assembly for out-of-order, overlapping, or staging-mixed batches.
fn scatter_into_flat_chunks(batch: VerifiedBatch) -> Result<FlatChunks, ParallelReadError> {
  let mut data = Vec::new();
  data
    .try_reserve_exact(batch.total_bytes)
    .map_err(|_| StoreError::Sizing("parallel flat output past memory"))?;
  data.resize(batch.total_bytes, 0);
  for span in batch.inline {
    let end = span
      .flat_offset
      .checked_add(span.bytes.len())
      .ok_or(StoreError::BadRow)?;
    let dst = data
      .get_mut(span.flat_offset..end)
      .ok_or(StoreError::BadRow)?;
    dst.copy_from_slice(&span.bytes);
  }
  for slab in batch.slabs {
    for copy in slab.copies {
      let src_end = copy
        .extent_offset
        .checked_add(copy.len)
        .ok_or(StoreError::BadRow)?;
      let dst_end = copy
        .flat_offset
        .checked_add(copy.len)
        .ok_or(StoreError::BadRow)?;
      let src = slab
        .bytes
        .get(copy.extent_offset..src_end)
        .ok_or(StoreError::BadRow)?;
      let dst = data
        .get_mut(copy.flat_offset..dst_end)
        .ok_or(StoreError::BadRow)?;
      dst.copy_from_slice(src);
    }
  }
  Ok(FlatChunks {
    data,
    ranges: batch.span_ranges,
  })
}

/// Derived per-extent coalesced `pread` ceiling: rounds `slates_mem::large::floor() * INBOX_SLOTS`
/// (`2 MiB` on 16 KiB Apple silicon pages) to a multiple of [`PIECE_BYTES`], subdividing across
/// active `BulkPool` helpers so smaller multi-block batches also fan out cleanly across workers
/// (R3).
pub(crate) fn derived_extent_bytes(total_bytes: u64, workers: usize) -> Derived<usize> {
  derived!(
    {
      let align = PIECE_BYTES.max(1);
      let max_extent = slates_mem::large::floor()
        .saturating_mul(crate::bulk_pool::INBOX_SLOTS)
        .max(align)
        .div_ceil(align)
        .saturating_mul(align);
      if workers <= 1 || total_bytes == 0 {
        max_extent
      } else {
        let total_usize = usize::try_from(total_bytes).unwrap_or(usize::MAX);
        let target = total_usize
          .div_ceil(workers)
          .div_ceil(align)
          .saturating_mul(align)
          .max(align);
        target.min(max_extent)
      }
    },
    "min(ceil_to(ceil(total_bytes / workers), PIECE_BYTES), ceil_to(large::floor * INBOX_SLOTS, PIECE_BYTES))",
    [
      "slates_mem::large::floor",
      "bulk_pool::INBOX_SLOTS",
      "slates_store::store::PIECE_BYTES",
      "bulk_pool::worker_count",
    ]
  )
}

/// Cancellation-safe RAII guard releasing a `ShardBudget::reserve` credit on normal exit, error,
/// or future drop mid-`.await` (`AGENTS.md` §3).
struct ShardBudgetGuard {
  reservation: Option<Reservation>,
}

impl ShardBudgetGuard {
  /// Acquires `bytes` against `budget` before any buffer allocation occurs.
  fn acquire(budget: ParallelReadBudget, bytes: u64) -> Result<Self, ParallelReadError> {
    if bytes == 0 {
      return Ok(Self { reservation: None });
    }
    match budget {
      ParallelReadBudget::Cap(available) => {
        if bytes > available {
          return Err(ParallelReadError::OverBudget {
            needed: bytes,
            available,
          });
        }
        Ok(Self { reservation: None })
      }
      ParallelReadBudget::Shard => {
        let outcome = crate::state::with_state(|state| match state.store.reserve(bytes) {
          Ok(reservation) => Ok(reservation),
          Err(_) => Err(ParallelReadError::OverBudget {
            needed: bytes,
            available: state.store.admittable(),
          }),
        });
        match outcome {
          Some(Ok(reservation)) => Ok(Self {
            reservation: Some(reservation),
          }),
          Some(Err(over)) => Err(over),
          None => Err(ParallelReadError::OverBudget {
            needed: bytes,
            available: 0,
          }),
        }
      }
    }
  }
}

impl Drop for ShardBudgetGuard {
  fn drop(&mut self) {
    if let Some(reservation) = self.reservation.take() {
      let _ = crate::state::with_state(|state| {
        state.store.budget.release(reservation);
      });
    }
  }
}

/// One balanced contiguous bucket of `(extent_idx, VerifiedExtent)` dispatched to a `BulkPool`
/// worker together with one owned [`ImmutableLogReader`] (closed immediately on task drop).
struct ExtentTask {
  reader: ImmutableLogReader,
  seal: [u8; slates_store::log::SEAL_BYTES],
  durable_end: u64,
  plain_window_bytes: Option<usize>,
  extents: Vec<(usize, VerifiedExtent)>,
}

/// Reusable per-worker scratch buffer held across extents inside `BulkPool::run_batch_with_state`
/// and dropped automatically when the batch finishes.
#[derive(Default)]
struct WorkerReadScratch {
  read_buf: Vec<u8>,
}

/// Output of one [`ExtentTask`] returned from a helper OS thread (or inline fallback) to the
/// coordinator shard.
struct ExtentTaskResult {
  ran_on: ThreadId,
  verified_bytes: u64,
  slabs: Result<Vec<(usize, VerifiedSlab)>, StoreError>,
}

/// Computes worst-case peak RAM bytes required across all partitioned `buckets`, inline spans,
/// fused plain digests, and optional `extra_flat_bytes` before any allocation occurs.
fn estimate_peak_bytes(
  plan: &VerifiedReadPlan,
  buckets: &[Vec<(usize, VerifiedExtent)>],
  plain_window_bytes: Option<usize>,
  extra_flat_bytes: usize,
) -> Result<u64, ParallelReadError> {
  let mut total = u64::try_from(extra_flat_bytes).map_err(|_| StoreError::BadRow)?;
  for span in &plan.inline {
    let len = u64::try_from(span.bytes.len()).map_err(|_| StoreError::BadRow)?;
    total = total.checked_add(len).ok_or(StoreError::BadRow)?;
  }
  let digest_size =
    u64::try_from(core::mem::size_of::<Identity>()).map_err(|_| StoreError::BadRow)?;
  for bucket in buckets {
    let mut bucket_scratch = 0usize;
    for (_, extent) in bucket {
      let tight = extent.is_tight_contiguous();
      let retained = if tight {
        extent.read_len
      } else {
        bucket_scratch = bucket_scratch.max(extent.read_len);
        extent.requested_bytes()
      };
      let retained_u64 = u64::try_from(retained).map_err(|_| StoreError::BadRow)?;
      total = total.checked_add(retained_u64).ok_or(StoreError::BadRow)?;
      if let Some(window_bytes) = plain_window_bytes {
        if window_bytes == 0 {
          return Err(StoreError::BadRow.into());
        }
        let windows =
          u64::try_from(extent.read_len.div_ceil(window_bytes)).map_err(|_| StoreError::BadRow)?;
        let digest_bytes = windows.checked_mul(digest_size).ok_or(StoreError::BadRow)?;
        total = total.checked_add(digest_bytes).ok_or(StoreError::BadRow)?;
      }
    }
    let scratch_u64 = u64::try_from(bucket_scratch).map_err(|_| StoreError::BadRow)?;
    total = total.checked_add(scratch_u64).ok_or(StoreError::BadRow)?;
  }
  Ok(total)
}

/// Partitions `extents` into at most `target_tasks` contiguous byte-balanced buckets so each
/// helper reads sequential log offsets with balanced BLAKE3 work and at most `target_tasks`
/// duplicated file descriptors.
fn partition_extents_contiguous(
  extents: Vec<VerifiedExtent>,
  target_tasks: usize,
) -> Vec<Vec<(usize, VerifiedExtent)>> {
  let count = extents.len();
  if count == 0 {
    return Vec::new();
  }
  let buckets_cap = count.min(target_tasks.max(1));
  let mut remaining_bytes: u64 = extents.iter().fold(0u64, |acc, ext| {
    acc.saturating_add(u64::try_from(ext.read_len).unwrap_or(u64::MAX))
  });
  let mut remaining_extents = count;
  let mut buckets = Vec::with_capacity(buckets_cap);
  let mut current = Vec::new();
  let mut current_bytes = 0u64;
  let mut buckets_left = buckets_cap;

  for (idx, extent) in extents.into_iter().enumerate() {
    let ext_bytes = u64::try_from(extent.read_len).unwrap_or(u64::MAX);
    let target = if buckets_left <= 1 {
      u64::MAX
    } else {
      let denom = u64::try_from(buckets_left).unwrap_or(1).max(1);
      remaining_bytes.div_ceil(denom)
    };
    current.push((idx, extent));
    current_bytes = current_bytes.saturating_add(ext_bytes);
    remaining_bytes = remaining_bytes.saturating_sub(ext_bytes);
    remaining_extents = remaining_extents.saturating_sub(1);
    let must_close = buckets_left > 1 && remaining_extents == buckets_left.saturating_sub(1);
    if buckets_left > 1 && (current_bytes >= target || must_close) {
      buckets.push(core::mem::take(&mut current));
      current_bytes = 0;
      buckets_left = buckets_left.saturating_sub(1);
    }
  }
  if !current.is_empty() {
    buckets.push(current);
  }
  buckets
}

/// Attaches one owned [`ImmutableLogReader`] per bucket, moving `base_reader` into bucket 0 and
/// calling `try_clone()` at most `buckets.len() - 1` times.
fn build_extent_tasks(
  base_reader: ImmutableLogReader,
  seal: [u8; slates_store::log::SEAL_BYTES],
  durable_end: u64,
  plain_window_bytes: Option<usize>,
  buckets: Vec<Vec<(usize, VerifiedExtent)>>,
) -> Result<Vec<ExtentTask>, ParallelReadError> {
  let mut tasks = Vec::with_capacity(buckets.len());
  let mut iter = buckets.into_iter();
  let Some(first_bucket) = iter.next() else {
    return Ok(tasks);
  };
  for bucket in iter {
    let reader = base_reader.try_clone()?;
    tasks.push(ExtentTask {
      reader,
      seal,
      durable_end,
      plain_window_bytes,
      extents: bucket,
    });
  }
  tasks.insert(
    0,
    ExtentTask {
      reader: base_reader,
      seal,
      durable_end,
      plain_window_bytes,
      extents: first_bucket,
    },
  );
  Ok(tasks)
}

/// Executes one verified extent into a tight zero-copy slab (when `extent.is_tight_contiguous()`)
/// or through reusable `scratch.read_buf` followed by compact copy extraction.
fn verify_one_extent_into_slab(
  reader: &ImmutableLogReader,
  seal: &[u8; slates_store::log::SEAL_BYTES],
  durable_end: u64,
  plain_window_bytes: Option<usize>,
  extent: VerifiedExtent,
  scratch: &mut WorkerReadScratch,
) -> Result<(u64, VerifiedSlab), StoreError> {
  let read_bytes = u64::try_from(extent.read_len).map_err(|_| StoreError::BadRow)?;
  let mut plain_digests = Vec::new();
  let plain_arg = plain_window_bytes.map(|win| (win, &mut plain_digests));
  if extent.is_tight_contiguous() {
    let mut bytes = Vec::new();
    bytes
      .try_reserve_exact(extent.read_len)
      .map_err(|_| StoreError::Sizing("parallel extent slab past memory"))?;
    bytes.resize(extent.read_len, 0);
    read_and_verify_extent(reader, seal, durable_end, &extent, &mut bytes, plain_arg)?;
    return Ok((
      read_bytes,
      VerifiedSlab {
        bytes,
        copies: extent.copies,
        plain_digests,
      },
    ));
  }
  if scratch.read_buf.len() < extent.read_len {
    scratch
      .read_buf
      .try_reserve(extent.read_len.saturating_sub(scratch.read_buf.len()))
      .map_err(|_| StoreError::Sizing("parallel extent scratch past memory"))?;
    scratch.read_buf.resize(extent.read_len, 0);
  }
  let target = scratch
    .read_buf
    .get_mut(..extent.read_len)
    .ok_or(StoreError::BadRow)?;
  read_and_verify_extent(reader, seal, durable_end, &extent, target, plain_arg)?;
  let compact = compact_extent_copies(target, &extent.copies)?;
  Ok((
    read_bytes,
    VerifiedSlab {
      bytes: compact.0,
      copies: compact.1,
      plain_digests,
    },
  ))
}

/// Extracts only the requested `copies` slices from `verified_buf` into one compact buffer with
/// rewritten slab-local `extent_offset` positions.
fn compact_extent_copies(
  verified_buf: &[u8],
  copies: &[ExtentCopy],
) -> Result<(Vec<u8>, Vec<ExtentCopy>), StoreError> {
  let total = copies
    .iter()
    .try_fold(0usize, |acc, copy| acc.checked_add(copy.len))
    .ok_or(StoreError::BadRow)?;
  let mut out = Vec::new();
  out
    .try_reserve_exact(total)
    .map_err(|_| StoreError::Sizing("parallel compact slab past memory"))?;
  let mut rewritten = Vec::new();
  rewritten
    .try_reserve_exact(copies.len())
    .map_err(|_| StoreError::Sizing("parallel compact copies past memory"))?;
  for copy in copies {
    let end = copy
      .extent_offset
      .checked_add(copy.len)
      .ok_or(StoreError::BadRow)?;
    let slice = verified_buf
      .get(copy.extent_offset..end)
      .ok_or(StoreError::BadRow)?;
    let local_offset = out.len();
    out.extend_from_slice(slice);
    rewritten.push(ExtentCopy {
      span_index: copy.span_index,
      extent_offset: local_offset,
      flat_offset: copy.flat_offset,
      len: copy.len,
    });
  }
  Ok((out, rewritten))
}

/// Worker closure passed to [`crate::bulk_pool::run_batch_with_state`]: verifies every assigned
/// extent in sequence and drops `task.reader` immediately on return.
fn run_extent_task(scratch: &mut WorkerReadScratch, task: ExtentTask) -> ExtentTaskResult {
  let ran_on = std::thread::current().id();
  let mut verified_bytes = 0u64;
  let mut out = Vec::with_capacity(task.extents.len());
  for (extent_idx, extent) in task.extents {
    match verify_one_extent_into_slab(
      &task.reader,
      &task.seal,
      task.durable_end,
      task.plain_window_bytes,
      extent,
      scratch,
    ) {
      Ok((bytes, slab)) => {
        verified_bytes = verified_bytes.saturating_add(bytes);
        out.push((extent_idx, slab));
      }
      Err(error) => {
        return ExtentTaskResult {
          ran_on,
          verified_bytes,
          slabs: Err(error),
        };
      }
    }
  }
  ExtentTaskResult {
    ran_on,
    verified_bytes,
    slabs: Ok(out),
  }
}

/// Updates cache-line-padded batch non-vacuity counters once after a completed parallel batch.
fn record_batch_metrics(
  verified_bytes: u64,
  coordinator_thread: ThreadId,
  worker_threads: &[ThreadId],
) {
  STORE_PARALLEL_EXTENT_BYTES.fetch_add(verified_bytes, Ordering::Relaxed);
  STORE_PARALLEL_EXTENT_BATCHES.fetch_add(1, Ordering::Relaxed);
  let mut distinct: Vec<ThreadId> = Vec::with_capacity(worker_threads.len());
  for &tid in worker_threads {
    if tid != coordinator_thread && !distinct.contains(&tid) {
      distinct.push(tid);
    }
  }
  let helpers = u64::try_from(distinct.len()).unwrap_or(u64::MAX);
  if helpers > 0 {
    STORE_PARALLEL_HELPERS_MAX.fetch_max(helpers, Ordering::Relaxed);
  }
}

/// Executes an already-planned [`VerifiedReadPlan`] across [`crate::bulk_pool`] helpers under
/// `budget` admission (charging peak memory before cloning extra FDs or allocating slabs),
/// returning verified slabs in deterministic `0..plan.extents.len()` order together with the
/// active budget guard so callers flattening slabs keep peak RAM reserved until flattening ends.
async fn execute_verified_plan_guarded(
  plan: VerifiedReadPlan,
  options: ParallelReadOptions,
  budget: ParallelReadBudget,
  extra_flat_bytes: usize,
) -> Result<(VerifiedBatch, ShardBudgetGuard), ParallelReadError> {
  if plan.extents.is_empty() {
    let inline_bytes: u64 = plan.inline.iter().fold(0u64, |acc, span| {
      acc.saturating_add(u64::try_from(span.bytes.len()).unwrap_or(u64::MAX))
    });
    let guard = ShardBudgetGuard::acquire(budget, inline_bytes)?;
    return Ok((
      VerifiedBatch {
        slabs: Vec::new(),
        inline: plan.inline,
        span_ranges: plan.span_ranges,
        total_bytes: plan.total_bytes,
      },
      guard,
    ));
  }
  let extent_count = plan.extents.len();
  let workers = crate::bulk_pool::worker_count();
  let target_tasks = if workers == 0 {
    1
  } else {
    extent_count.min(workers)
  };
  let buckets = partition_extents_contiguous(plan.extents, target_tasks);
  let peak_bytes = estimate_peak_bytes(
    &VerifiedReadPlan {
      durable_end: plan.durable_end,
      seal: plan.seal,
      extents: Vec::new(),
      inline: plan.inline.clone(),
      span_ranges: Vec::new(),
      total_bytes: plan.total_bytes,
      reader: None,
    },
    &buckets,
    options.plain_window_bytes,
    extra_flat_bytes,
  )?;
  let guard = ShardBudgetGuard::acquire(budget, peak_bytes)?;
  let base_reader = plan.reader.ok_or(StoreError::BadRow)?;
  let tasks = build_extent_tasks(
    base_reader,
    plan.seal,
    plan.durable_end,
    options.plain_window_bytes,
    buckets,
  )?;
  let coordinator_tid = std::thread::current().id();
  let results = crate::bulk_pool::run_batch_with_state(tasks, run_extent_task).await;
  let batch = collect_verified_batch(
    results,
    extent_count,
    coordinator_tid,
    (plan.inline, plan.span_ranges, plan.total_bytes),
  )?;
  Ok((batch, guard))
}

/// Executes an already-planned [`VerifiedReadPlan`] across [`crate::bulk_pool`] helpers under
/// `budget` admission (charging peak memory before cloning extra FDs or allocating slabs),
/// returning verified slabs in deterministic `0..plan.extents.len()` order.
pub(crate) async fn execute_verified_plan(
  plan: VerifiedReadPlan,
  options: ParallelReadOptions,
  budget: ParallelReadBudget,
  extra_flat_bytes: usize,
) -> Result<VerifiedBatch, ParallelReadError> {
  execute_verified_plan_guarded(plan, options, budget, extra_flat_bytes)
    .await
    .map(|(batch, _guard)| batch)
}

/// Reassembles completed [`ExtentTaskResult`] entries into deterministic `0..extent_count` slab
/// order, failing closed on the first verification error and recording batch non-vacuity counters.
fn collect_verified_batch(
  results: Vec<ExtentTaskResult>,
  extent_count: usize,
  coordinator_tid: ThreadId,
  (inline, span_ranges, total_bytes): (Vec<InlineSpan>, Vec<Range<u32>>, usize),
) -> Result<VerifiedBatch, ParallelReadError> {
  let mut slots: Vec<Option<VerifiedSlab>> = Vec::with_capacity(extent_count);
  slots.resize_with(extent_count, || None);
  let mut verified_bytes = 0u64;
  let mut worker_tids = Vec::with_capacity(results.len());
  for result in results {
    worker_tids.push(result.ran_on);
    verified_bytes = verified_bytes.saturating_add(result.verified_bytes);
    let slabs = result.slabs?;
    for (idx, slab) in slabs {
      let slot = slots.get_mut(idx).ok_or(StoreError::BadRow)?;
      *slot = Some(slab);
    }
  }
  let mut ordered = Vec::with_capacity(extent_count);
  for slot in slots {
    ordered.push(slot.ok_or(StoreError::BadRow)?);
  }
  record_batch_metrics(verified_bytes, coordinator_tid, &worker_tids);
  Ok(VerifiedBatch {
    slabs: ordered,
    inline,
    span_ranges,
    total_bytes,
  })
}

/// Plans `places` on `disk` (`StoreHandle::plan_verified_spans`) and executes all extent reads and
/// keyed BLAKE3 verifications in parallel across [`crate::bulk_pool`] under `budget`.
pub(crate) async fn read_verified_spans(
  disk: &StoreHandle,
  places: Vec<Place>,
  max_bytes: u64,
  options: ParallelReadOptions,
  budget: ParallelReadBudget,
) -> Result<VerifiedBatch, ParallelReadError> {
  let requested_total: u64 = places
    .iter()
    .fold(0u64, |acc, place| acc.saturating_add(place.len));
  let max_extent = options.max_extent_bytes.unwrap_or_else(|| {
    derived_extent_bytes(requested_total, crate::bulk_pool::worker_count()).get()
  });
  let plan = disk
    .plan_verified_spans(places, max_bytes, max_extent)
    .await?;
  execute_verified_plan(plan, options, budget, 0).await
}

/// Drop-in parallel replacement for [`StoreHandle::places_flat`]: plans on `StoreOwner`, verifies
/// extents in parallel across [`crate::bulk_pool`] under `budget`, and returns contiguous
/// [`FlatChunks`] in exact input order.
pub(crate) async fn read_places_flat(
  disk: &StoreHandle,
  places: Vec<Place>,
  max_bytes: u64,
  options: ParallelReadOptions,
  budget: ParallelReadBudget,
) -> Result<FlatChunks, ParallelReadError> {
  let requested_total: u64 = places
    .iter()
    .fold(0u64, |acc, place| acc.saturating_add(place.len));
  let max_extent = options.max_extent_bytes.unwrap_or_else(|| {
    derived_extent_bytes(requested_total, crate::bulk_pool::worker_count()).get()
  });
  let plan = disk
    .plan_verified_spans(places, max_bytes, max_extent)
    .await?;
  let extra_flat = if plan.extents.len() <= 1 && plan.inline.is_empty() {
    0
  } else {
    plan.total_bytes
  };
  let (batch, _guard) = execute_verified_plan_guarded(plan, options, budget, extra_flat).await?;
  batch.into_flat_chunks()
}

/// Reads an entire landed payload `(identity, len)` through the parallel verified extent reader
/// and confirms its whole-payload 256-bit plain BLAKE3 matches `identity` (`vcs_store::keyed_bytes`
/// production caller).
pub(crate) async fn read_keyed_payload(
  disk: &StoreHandle,
  identity: Identity,
  len: u64,
) -> Option<Vec<u8>> {
  if len == 0 {
    return (*blake3::hash(&[]).as_bytes() == identity).then_some(Vec::new());
  }
  let len_usize = usize::try_from(len).ok()?;
  let workers = crate::bulk_pool::worker_count();
  let max_extent = derived_extent_bytes(len, workers).get();
  let place = Place {
    payload: identity,
    offset: 0,
    len,
  };
  let on_shard = crate::state::with_state(|_| ()).is_some();
  let budget = if on_shard {
    ParallelReadBudget::Shard
  } else {
    ParallelReadBudget::Cap(u64::MAX)
  };
  if len_usize <= max_extent {
    let options = ParallelReadOptions {
      max_extent_bytes: Some(max_extent),
      plain_window_bytes: Some(len_usize),
    };
    let batch = read_verified_spans(disk, vec![place], len, options, budget)
      .await
      .ok()?;
    let fused_digest = batch
      .slabs
      .first()
      .and_then(|slab| slab.plain_digests.first().copied());
    let flat = batch.into_flat_chunks().ok()?;
    if flat.data.len() != len_usize {
      return None;
    }
    let actual = fused_digest.unwrap_or_else(|| *blake3::hash(&flat.data).as_bytes());
    return (actual == identity).then_some(flat.data);
  }
  let options = ParallelReadOptions {
    max_extent_bytes: Some(max_extent),
    plain_window_bytes: None,
  };
  let flat = read_places_flat(disk, vec![place], len, options, budget)
    .await
    .ok()?;
  if flat.data.len() != len_usize {
    return None;
  }
  (*blake3::hash(&flat.data).as_bytes() == identity).then_some(flat.data)
}

#[cfg(test)]
mod tests {
  use std::path::Path;
  use std::sync::atomic::Ordering;
  use std::time::Instant;

  use hyper_block::buf::Alignment;
  use hyper_block::file::{CachingRequest, DeviceFile};
  use slates_machine::derived;
  use slates_rt::runtime::{Runtime, RuntimeConfig};
  use slates_store::log::{Header, LogError, SectionKind, Tool};
  use slates_store::store::{LOG_FILE, PIECE_BYTES, Sizing, StoreError};
  use slates_store::texts::Place;

  use super::*;
  use crate::bulk_pool::{BulkPool, BulkPoolEnd};
  use crate::test_store::TestStore;

  fn test_runtime(shards: u16) -> Runtime {
    Runtime::start(&RuntimeConfig {
      shards,
      tasks_per_shard: 32,
      timers_per_shard: 32,
      ring_entries: 128,
      step_budget_ns: 1_000_000,
      timer_tick_ns: 100_000,
      batch: 16,
      pin: false,
      cores: Vec::new(),
      page_bytes: 4096,
      spin_ns: 0,
      wake_tracking: None,
    })
    .expect("test runtime starts")
  }

  fn run_on_shard<R, F, Fut>(runtime: &Runtime, pool_end: Option<BulkPoolEnd>, body: F) -> R
  where
    R: Send + 'static,
    F: FnOnce() -> Fut + Send + 'static,
    Fut: core::future::Future<Output = R> + Send + 'static,
  {
    let shard = runtime.shard_ids()[0];
    let (tx, rx) = std::sync::mpsc::channel();
    runtime
      .spawn_on(shard, async move {
        crate::bulk_pool::install(pool_end);
        let result = body().await;
        crate::bulk_pool::install(None);
        let _ = tx.send(result);
      })
      .expect("spawn task on shard 0");
    rx.recv().expect("shard task completes")
  }

  fn deterministic_payload(len: usize, seed: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    let mut state = seed ^ 0x9E37_79B9_7F4A_7C15;
    let mut produced = 0usize;
    while produced < len {
      state = state
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1);
      let chunk = state.to_le_bytes();
      let take = (len - produced).min(chunk.len());
      out.extend_from_slice(&chunk[..take]);
      produced += take;
    }
    out
  }

  fn test_header(sequence: u64, sections: u16) -> Header {
    Header {
      tool: Tool::Git,
      repository: 77,
      sequence,
      judged_over: sequence.saturating_sub(1),
      grant: 0,
      work: sequence,
      time_ns: sequence,
      sections,
    }
  }

  async fn land_payload(disk: &StoreHandle, sequence: u64, bytes: Vec<u8>) -> Identity {
    let id = *blake3::hash(&bytes).as_bytes();
    let mut header = test_header(sequence, 1);
    header.grant = disk.grant();
    disk
      .land(header, vec![(SectionKind::Payload, bytes)])
      .await
      .expect("payload lands durably");
    id
  }

  async fn land_large_sliced_payload(
    disk: &StoreHandle,
    sequence: u64,
    total_len: usize,
    seed: u64,
  ) -> (Identity, Vec<Identity>) {
    let window_bytes = PIECE_BYTES * 4;
    let mut header = test_header(sequence, 1);
    header.grant = disk.grant();
    let mut landing = disk.begin(header).await.expect("begin sliced landing");
    landing
      .section(SectionKind::Payload, u64::try_from(total_len).unwrap())
      .await
      .expect("open payload section");
    let mut whole_hasher = blake3::Hasher::new();
    let mut window_hasher = blake3::Hasher::new();
    let mut window_done = 0usize;
    let mut window_digests = Vec::with_capacity(total_len.div_ceil(window_bytes));
    let mut state = seed ^ 0x9E37_79B9_7F4A_7C15;
    let mut part = Vec::with_capacity(PIECE_BYTES);
    let mut written = 0usize;
    while written < total_len {
      let step = (total_len - written).min(PIECE_BYTES);
      part.clear();
      let mut filled = 0usize;
      while filled < step {
        state = state
          .wrapping_mul(6_364_136_223_846_793_005)
          .wrapping_add(1);
        let word = state.to_le_bytes();
        let take = (step - filled).min(word.len());
        part.extend_from_slice(&word[..take]);
        filled += take;
      }
      whole_hasher.update(&part);
      let mut slice = part.as_slice();
      while !slice.is_empty() {
        let take = slice.len().min(window_bytes - window_done);
        window_hasher.update(&slice[..take]);
        window_done += take;
        slice = &slice[take..];
        if window_done == window_bytes {
          window_digests.push(*window_hasher.finalize().as_bytes());
          window_hasher.reset();
          window_done = 0;
        }
      }
      part = landing.part(part).await.expect("write payload part");
      written += step;
    }
    if window_done > 0 {
      window_digests.push(*window_hasher.finalize().as_bytes());
    }
    landing.commit().await.expect("commit large payload");
    (*whole_hasher.finalize().as_bytes(), window_digests)
  }

  fn flip_bit_on_disk(log_path: &Path, offset: u64) -> u8 {
    let file =
      DeviceFile::open(log_path, false, CachingRequest::Buffered, Alignment::BYTE).unwrap();
    let mut byte = [0u8; 1];
    file.read_exact_at(&mut byte, offset).unwrap();
    let original = byte[0];
    file.write_all_at(&[original ^ 0x01], offset).unwrap();
    original
  }

  fn restore_byte_on_disk(log_path: &Path, offset: u64, original: u8) {
    let file =
      DeviceFile::open(log_path, false, CachingRequest::Buffered, Alignment::BYTE).unwrap();
    file.write_all_at(&[original], offset).unwrap();
  }

  #[cfg(unix)]
  fn open_fd_count() -> usize {
    #[cfg(target_os = "linux")]
    let dir = "/proc/self/fd";
    #[cfg(not(target_os = "linux"))]
    let dir = "/dev/fd";
    std::fs::read_dir(dir)
      .expect("read process fd directory")
      .count()
  }

  /// W13-1 Done-When #1 (Differential Oracle): Do: land a single-piece payload (`<= 64 KiB`),
  /// a multi-piece payload with a partial tail block (`4.5 * 64 KiB + 777`), and an empty payload,
  /// then compare `plan_verified_spans` + `read_verified_spans` + `read_places_flat` against
  /// `StoreHandle::places_flat` and `StoreHandle::piece` across unaligned offsets, multi-extent
  /// spans, partial tail blocks, empty spans, empty input, out-of-order/overlapping places, missing
  /// and out-of-bounds refusals, and fused 256 KiB plain BLAKE3 window digests.
  /// Expect: 100% byte-for-byte payload, range, digest, and error-variant parity.
  #[test]
  fn differential_oracle_matches_piece_and_places_flat_across_shapes() {
    let store = TestStore::start("w13-diff-oracle");
    let disk = store.handle();
    let mut pool = BulkPool::start_with(
      derived!(4usize, "test worker count", ["test"]),
      derived!(32usize, "test waiter bound", ["test"]),
    );
    let runtime = test_runtime(1);

    run_on_shard(&runtime, pool.end(), move || async move {
      let empty_id = land_payload(&disk, 1, Vec::new()).await;
      let small_bytes = deterministic_payload(19_123, 11);
      let small_id = land_payload(&disk, 2, small_bytes.clone()).await;
      let big_len = PIECE_BYTES * 7 + 13_999;
      let big_bytes = deterministic_payload(big_len, 29);
      let big_id = land_payload(&disk, 3, big_bytes.clone()).await;

      // 1. Empty input.
      let empty_serial = disk.places_flat(Vec::new(), 1024).await.unwrap();
      let empty_parallel = read_places_flat(
        &disk,
        Vec::new(),
        1024,
        ParallelReadOptions::default(),
        ParallelReadBudget::Cap(1024),
      )
      .await
      .unwrap();
      assert_eq!(empty_parallel, empty_serial);

      // 2. Mixed shapes: unaligned offsets, multi-extent crossing 64 KiB boundaries, partial tail
      //    block, single-piece payload, empty span, out-of-order & overlapping spans.
      let places = vec![
        Place {
          payload: big_id,
          offset: 17,
          len: PIECE_BYTES as u64 * 2 + 503,
        },
        Place {
          payload: big_id,
          offset: PIECE_BYTES as u64 * 2 + 700,
          len: PIECE_BYTES as u64 * 2 + 1_111,
        },
        Place {
          payload: big_id,
          offset: (big_len - 19_000) as u64,
          len: 19_000,
        },
        Place {
          payload: small_id,
          offset: 333,
          len: 7_777,
        },
        Place {
          payload: empty_id,
          offset: 0,
          len: 0,
        },
        // Out-of-order & overlapping earlier region in `big_id`.
        Place {
          payload: big_id,
          offset: 5,
          len: 4_096,
        },
        // Zero-length slice inside non-empty payload.
        Place {
          payload: small_id,
          offset: 100,
          len: 0,
        },
      ];
      let cap = 16 * 1024 * 1024;
      let serial_flat = disk.places_flat(places.clone(), cap).await.unwrap();
      let parallel_flat = read_places_flat(
        &disk,
        places.clone(),
        cap,
        ParallelReadOptions {
          max_extent_bytes: Some(PIECE_BYTES * 2),
          plain_window_bytes: None,
        },
        ParallelReadBudget::Cap(cap),
      )
      .await
      .unwrap();
      assert_eq!(parallel_flat, serial_flat);

      // 3. Cross-check against `StoreHandle::piece` on unaligned offsets & partial tail.
      for &(id, total, offset) in &[
        (small_id, small_bytes.len() as u64, 0u64),
        (small_id, small_bytes.len() as u64, 9_999u64),
        (big_id, big_len as u64, 0u64),
        (big_id, big_len as u64, (PIECE_BYTES * 3 + 123) as u64),
        (big_id, big_len as u64, (big_len - 5_000) as u64),
      ] {
        let serial_piece = disk.piece(id, total, offset).await.unwrap().unwrap();
        let plan = disk
          .plan_payload_span(id, total, (offset, PIECE_BYTES as u64), PIECE_BYTES)
          .await
          .unwrap()
          .unwrap();
        let batch = execute_verified_plan(
          plan,
          ParallelReadOptions::default(),
          ParallelReadBudget::Cap(cap),
          0,
        )
        .await
        .unwrap();
        let flat = batch.into_flat_chunks().unwrap();
        assert_eq!(flat.data, serial_piece);
      }

      // 4. Fused 256 KiB plain BLAKE3 window digests over whole multi-piece payload.
      let window_bytes = PIECE_BYTES * 4;
      let batch = read_verified_spans(
        &disk,
        vec![Place {
          payload: big_id,
          offset: 0,
          len: big_len as u64,
        }],
        cap,
        ParallelReadOptions {
          max_extent_bytes: Some(window_bytes),
          plain_window_bytes: Some(window_bytes),
        },
        ParallelReadBudget::Cap(cap),
      )
      .await
      .unwrap();
      let got_digests: Vec<Identity> = batch
        .slabs
        .iter()
        .flat_map(|slab| slab.plain_digests.iter().copied())
        .collect();
      let expected_digests: Vec<Identity> = big_bytes
        .chunks(window_bytes)
        .map(|chunk| *blake3::hash(chunk).as_bytes())
        .collect();
      assert_eq!(got_digests, expected_digests);
      let flat = batch.into_flat_chunks().unwrap();
      assert_eq!(flat.data, big_bytes);

      // 5. Missing payload & out-of-bounds error parity.
      let missing_id = [0xEEu8; 32];
      let serial_missing = disk
        .places_flat(
          vec![Place {
            payload: missing_id,
            offset: 0,
            len: 16,
          }],
          cap,
        )
        .await
        .unwrap_err();
      let parallel_missing = read_places_flat(
        &disk,
        vec![Place {
          payload: missing_id,
          offset: 0,
          len: 16,
        }],
        cap,
        ParallelReadOptions::default(),
        ParallelReadBudget::Cap(cap),
      )
      .await
      .unwrap_err();
      assert!(matches!(
        serial_missing,
        OwnerError::Store(StoreError::BadRow)
      ));
      assert!(matches!(
        parallel_missing,
        ParallelReadError::Owner(OwnerError::Store(StoreError::BadRow))
      ));

      // `plan_payload_span` returns `Ok(None)` on missing or wrong length (exact `piece` parity).
      assert!(
        disk
          .plan_payload_span(missing_id, 16, (0, 16), PIECE_BYTES)
          .await
          .unwrap()
          .is_none()
      );
      assert!(
        disk
          .plan_payload_span(big_id, (big_len + 1) as u64, (0, 16), PIECE_BYTES)
          .await
          .unwrap()
          .is_none()
      );
      assert!(
        disk
          .plan_payload_span(big_id, big_len as u64, (big_len as u64, 16), PIECE_BYTES)
          .await
          .unwrap()
          .is_none()
      );

      // 6. Production `read_keyed_payload` caller parity.
      assert_eq!(
        read_keyed_payload(&disk, big_id, big_len as u64).await,
        Some(big_bytes)
      );
      assert_eq!(
        read_keyed_payload(&disk, small_id, small_bytes.len() as u64).await,
        Some(small_bytes)
      );
      assert_eq!(
        read_keyed_payload(&disk, empty_id, 0).await,
        Some(Vec::new())
      );
      assert_eq!(read_keyed_payload(&disk, missing_id, 16).await, None);
    });

    runtime.shutdown().expect("test runtime shuts down");
    pool.stop();
  }

  /// W13-1 Done-When #2 (Hostile Bit-Flip Oracle): Do: land a multi-piece payload spanning 6 full
  /// 64 KiB blocks plus a partial 9,123-byte tail block (7 blocks) AND a single-piece payload into
  /// a real on-disk `LOG_FILE`, then flip 1 bit in EVERY single 64 KiB block (first, every middle
  /// block, partial tail block, and single-piece payload).
  /// Expect: every single bit-flip returns `ParallelReadError::Store(StoreError::Log(
  /// LogError::Corrupt("a payload's bytes")))`, and restoring the bit restores exact equality.
  #[test]
  fn hostile_bit_flip_every_block_in_log_file_refuses_corrupt() {
    let store = TestStore::start("w13-hostile-flip");
    let log_path = store.dir().join(LOG_FILE);
    let disk = store.handle();
    let mut pool = BulkPool::start_with(
      derived!(4usize, "test worker count", ["test"]),
      derived!(32usize, "test waiter bound", ["test"]),
    );
    let runtime = test_runtime(1);

    run_on_shard(&runtime, pool.end(), move || async move {
      let multi_len = PIECE_BYTES * 6 + 9_123;
      let multi_bytes = deterministic_payload(multi_len, 101);
      let multi_id = land_payload(&disk, 1, multi_bytes.clone()).await;

      let single_bytes = deterministic_payload(12_345, 202);
      let single_id = land_payload(&disk, 2, single_bytes.clone()).await;

      let cap = 16 * 1024 * 1024;
      let multi_plan = disk
        .plan_verified_spans(
          vec![Place {
            payload: multi_id,
            offset: 0,
            len: multi_len as u64,
          }],
          cap,
          PIECE_BYTES * 2,
        )
        .await
        .unwrap();
      let multi_base = multi_plan.extents[0].payload_offset;
      let block_count = multi_len.div_ceil(PIECE_BYTES);
      assert_eq!(block_count, 7);
      drop(multi_plan);

      for block_idx in 0..block_count {
        let offset_in_payload = block_idx * PIECE_BYTES + 37;
        assert!(offset_in_payload < multi_len);
        let disk_offset = multi_base + u64::try_from(offset_in_payload).unwrap();
        let original = flip_bit_on_disk(&log_path, disk_offset);

        let err = read_places_flat(
          &disk,
          vec![Place {
            payload: multi_id,
            offset: 0,
            len: multi_len as u64,
          }],
          cap,
          ParallelReadOptions {
            max_extent_bytes: Some(PIECE_BYTES * 2),
            plain_window_bytes: Some(PIECE_BYTES * 2),
          },
          ParallelReadBudget::Cap(cap),
        )
        .await
        .unwrap_err();
        assert!(
          matches!(
            err,
            ParallelReadError::Store(StoreError::Log(LogError::Corrupt("a payload's bytes")))
          ),
          "bit-flip in block {block_idx} must refuse Corrupt, got {err:?}"
        );

        restore_byte_on_disk(&log_path, disk_offset, original);
      }

      // Confirm clean read succeeds after restoring every bit.
      let restored = read_places_flat(
        &disk,
        vec![Place {
          payload: multi_id,
          offset: 0,
          len: multi_len as u64,
        }],
        cap,
        ParallelReadOptions::default(),
        ParallelReadBudget::Cap(cap),
      )
      .await
      .unwrap();
      assert_eq!(restored.data, multi_bytes);

      // Single-piece payload bit-flip.
      let single_plan = disk
        .plan_verified_spans(
          vec![Place {
            payload: single_id,
            offset: 0,
            len: single_bytes.len() as u64,
          }],
          cap,
          PIECE_BYTES,
        )
        .await
        .unwrap();
      let single_base = single_plan.extents[0].payload_offset;
      drop(single_plan);
      let orig = flip_bit_on_disk(&log_path, single_base + 555);
      let err = read_places_flat(
        &disk,
        vec![Place {
          payload: single_id,
          offset: 0,
          len: single_bytes.len() as u64,
        }],
        cap,
        ParallelReadOptions::default(),
        ParallelReadBudget::Cap(cap),
      )
      .await
      .unwrap_err();
      assert!(matches!(
        err,
        ParallelReadError::Store(StoreError::Log(LogError::Corrupt("a payload's bytes")))
      ));
      restore_byte_on_disk(&log_path, single_base + 555, orig);
    });

    runtime.shutdown().expect("test runtime shuts down");
    pool.stop();
  }

  /// W13-1 Done-When #3 (Non-Vacuity & FD Hygiene): Do: run 16 repeated multi-extent parallel
  /// batches over a real `StoreOwner` + 4-helper `BulkPool`.
  /// Expect: `STORE_PARALLEL_EXTENT_BYTES > 0`, `STORE_PARALLEL_EXTENT_BATCHES >= 16`,
  /// `STORE_PARALLEL_HELPERS_MAX >= 2`, and zero leaked file descriptors (`fds_after == fds_before`).
  #[test]
  fn non_vacuity_counters_and_zero_fd_leaks_across_repeated_batches() {
    let store = TestStore::start("w13-fd-hygiene");
    let disk = store.handle();
    let mut pool = BulkPool::start_with(
      derived!(6usize, "test worker count", ["test"]),
      derived!(32usize, "test waiter bound", ["test"]),
    );
    let runtime = test_runtime(1);

    let (bytes_delta, batches_delta, helpers_max, fd_before, fd_after) =
      run_on_shard(&runtime, pool.end(), move || async move {
        let len = PIECE_BYTES * 48; // 3 MiB across 48 blocks -> 12+ extents across 6 helpers.
        let bytes = deterministic_payload(len, 303);
        let id = land_payload(&disk, 1, bytes).await;
        let cap = 32 * 1024 * 1024;
        let opts = ParallelReadOptions {
          max_extent_bytes: Some(PIECE_BYTES * 4),
          plain_window_bytes: Some(PIECE_BYTES * 4),
        };
        // Warm one batch so any lazy thread-local structures settle before FD baseline.
        let _ = read_verified_spans(
          &disk,
          vec![Place {
            payload: id,
            offset: 0,
            len: len as u64,
          }],
          cap,
          opts,
          ParallelReadBudget::Cap(cap),
        )
        .await
        .unwrap();

        #[cfg(unix)]
        let fd_before = open_fd_count();
        #[cfg(not(unix))]
        let fd_before = 0usize;

        let bytes_before = STORE_PARALLEL_EXTENT_BYTES.load(Ordering::Relaxed);
        let batches_before = STORE_PARALLEL_EXTENT_BATCHES.load(Ordering::Relaxed);

        for _ in 0..16 {
          let batch = read_verified_spans(
            &disk,
            vec![Place {
              payload: id,
              offset: 0,
              len: len as u64,
            }],
            cap,
            opts,
            ParallelReadBudget::Cap(cap),
          )
          .await
          .unwrap();
          assert_eq!(batch.total_bytes, len);
        }

        #[cfg(unix)]
        let fd_after = open_fd_count();
        #[cfg(not(unix))]
        let fd_after = 0usize;

        let bytes_after = STORE_PARALLEL_EXTENT_BYTES.load(Ordering::Relaxed);
        let batches_after = STORE_PARALLEL_EXTENT_BATCHES.load(Ordering::Relaxed);
        let helpers_max = STORE_PARALLEL_HELPERS_MAX.load(Ordering::Relaxed);
        (
          bytes_after.saturating_sub(bytes_before),
          batches_after.saturating_sub(batches_before),
          helpers_max,
          fd_before,
          fd_after,
        )
      });

    runtime.shutdown().expect("test runtime shuts down");
    pool.stop();

    assert!(
      bytes_delta >= (PIECE_BYTES * 48 * 16) as u64,
      "STORE_PARALLEL_EXTENT_BYTES must advance across all 16 batches (delta={bytes_delta})"
    );
    assert!(
      batches_delta >= 16,
      "STORE_PARALLEL_EXTENT_BATCHES must advance (delta={batches_delta})"
    );
    assert!(
      helpers_max >= 2,
      "STORE_PARALLEL_HELPERS_MAX must prove real multi-helper concurrency (got {helpers_max})"
    );
    assert_eq!(
      fd_after, fd_before,
      "zero leaked file descriptors across 16 repeated 6-helper parallel batches"
    );
  }

  /// W13-1 R8 inline fallback & `ShardBudget` admission/refusal test: Do: execute a multi-extent
  /// read with `BulkPool` disabled (`workers == 0`), verify exact output parity, and verify
  /// `OverBudget` refusal before allocation when `budget < needed`.
  #[test]
  fn r8_inline_fallback_and_over_budget_refusal_before_alloc() {
    let store = TestStore::start("w13-inline-budget");
    let disk = store.handle();
    let runtime = test_runtime(1);

    run_on_shard(&runtime, None, move || async move {
      let len = PIECE_BYTES * 5 + 123;
      let bytes = deterministic_payload(len, 404);
      let id = land_payload(&disk, 1, bytes.clone()).await;
      let cap = 16 * 1024 * 1024;

      // Inline fallback (`BulkPool` TLS absent == 0 workers) returns byte-identical data.
      let inline_flat = read_places_flat(
        &disk,
        vec![Place {
          payload: id,
          offset: 0,
          len: len as u64,
        }],
        cap,
        ParallelReadOptions {
          max_extent_bytes: Some(PIECE_BYTES * 2),
          plain_window_bytes: None,
        },
        ParallelReadBudget::Cap(cap),
      )
      .await
      .unwrap();
      assert_eq!(inline_flat.data, bytes);

      // Budget smaller than payload refuses `OverBudget` before allocating output slabs.
      let tight_cap = (PIECE_BYTES / 2) as u64;
      let err = read_verified_spans(
        &disk,
        vec![Place {
          payload: id,
          offset: 0,
          len: len as u64,
        }],
        cap,
        ParallelReadOptions {
          max_extent_bytes: Some(PIECE_BYTES * 2),
          plain_window_bytes: None,
        },
        ParallelReadBudget::Cap(tight_cap),
      )
      .await
      .unwrap_err();
      assert!(
        matches!(
          err,
          ParallelReadError::OverBudget {
            needed,
            available
          } if needed >= len as u64 && available == tight_cap
        ),
        "must refuse OverBudget before allocating, got {err:?}"
      );
    });

    runtime.shutdown().expect("test runtime shuts down");
  }

  /// W13-1 Live `ShardBudget` admission & cancellation safety: Do: run against a real daemon shard
  /// holding `ShardState::store.budget` and `state.vcs_disk`, verify `ParallelReadBudget::Shard`
  /// admits a live read and restores exact `budget.admittable()`, refuses `OverBudget` when the
  /// shard budget is temporarily reserved below `needed`, and restores exact `budget.admittable()`
  /// when an in-flight `execute_verified_plan` future is dropped mid-execution (cancellation).
  #[test]
  fn live_shard_budget_admission_refusal_and_cancellation_restore_exact_credit() {
    let (_store, daemon) = crate::test_store::audit_daemon_stored();
    let completed = crate::test_store::run_on_first(
      &daemon,
      || async move {
        let disk = crate::state::with_state(|state| state.vcs_disk.clone())
          .flatten()
          .expect("daemon has vcs_disk");
        let len = PIECE_BYTES * 4 + 512;
        let bytes = deterministic_payload(len, 707);
        let id = land_payload(&disk, 1, bytes.clone()).await;

        let before = crate::state::with_state(|state| state.store.admittable()).unwrap();
        let flat = read_places_flat(
          &disk,
          vec![Place {
            payload: id,
            offset: 0,
            len: len as u64,
          }],
          len as u64,
          ParallelReadOptions {
            max_extent_bytes: Some(PIECE_BYTES * 2),
            plain_window_bytes: Some(PIECE_BYTES * 2),
          },
          ParallelReadBudget::Shard,
        )
        .await
        .expect("live shard budget admits read");
        assert_eq!(flat.data, bytes);
        let after_ok = crate::state::with_state(|state| state.store.admittable()).unwrap();
        assert_eq!(after_ok, before, "budget must return cleanly after success");

        // Reserve nearly all shard budget so the next parallel read must refuse `OverBudget`.
        let drain_bytes = before.saturating_sub((PIECE_BYTES / 2) as u64);
        let held = crate::state::with_state(|state| state.store.reserve(drain_bytes))
          .unwrap()
          .expect("reserve drain");
        let err = read_verified_spans(
          &disk,
          vec![Place {
            payload: id,
            offset: 0,
            len: len as u64,
          }],
          len as u64,
          ParallelReadOptions {
            max_extent_bytes: Some(PIECE_BYTES * 2),
            plain_window_bytes: None,
          },
          ParallelReadBudget::Shard,
        )
        .await
        .unwrap_err();
        assert!(
          matches!(err, ParallelReadError::OverBudget { .. }),
          "tight shard budget must refuse OverBudget, got {err:?}"
        );
        let _ = crate::state::with_state(|state| state.store.budget.release(held));
        let after_refusal = crate::state::with_state(|state| state.store.admittable()).unwrap();
        assert_eq!(
          after_refusal, before,
          "budget must stay exact after OverBudget refusal"
        );

        // Cancellation safety: start executing a planned read, poll it once, then drop it before
        // completion and confirm `ShardBudget::admittable()` returns to `before` immediately.
        let plan = disk
          .plan_verified_spans(
            vec![Place {
              payload: id,
              offset: 0,
              len: len as u64,
            }],
            len as u64,
            PIECE_BYTES,
          )
          .await
          .unwrap();
        {
          let mut fut = Box::pin(execute_verified_plan(
            plan,
            ParallelReadOptions::default(),
            ParallelReadBudget::Shard,
            0,
          ));
          let waker = core::task::Waker::noop();
          let mut cx = core::task::Context::from_waker(waker);
          let _ = fut.as_mut().poll(&mut cx);
          // Drop `fut` immediately (whether Pending or Ready).
        }
        let after_cancel = crate::state::with_state(|state| state.store.admittable()).unwrap();
        assert_eq!(
          after_cancel, before,
          "budget must return cleanly after future cancellation"
        );
        true
      },
      std::time::Duration::from_nanos(10 * crate::daemon::LIVENESS_BUDGET_NS),
    );
    assert!(completed, "live shard budget test completed");
  }

  /// W13-1 Done-When #4 (Release-mode 153 MiB benchmark): Do: land a real 153 MiB payload into an
  /// on-disk `TestStore` (`LOG_FILE`), then compare best-of-5 interleaved timings of serial
  /// `StoreHandle::places_flat` vs 13-helper `BulkPool` `read_verified_spans` (keyed-only and
  /// fused keyed + 256 KiB plain BLAKE3), `read_places_flat`, `plan_verified_spans` metadata time,
  /// and process open FD delta.
  /// Expect: byte-for-byte + digest parity, zero FD leaks, and `>= 5x` parallel speedup in release
  /// builds (`cargo test --release -p slates-server --lib vcs_store::parallel_read::tests::bench_153mib_parallel_vs_serial -- --ignored --nocapture`).
  #[test]
  #[ignore = "153 MiB release-mode performance benchmark (run with --release -- --ignored --nocapture)"]
  fn bench_153mib_parallel_vs_serial() {
    let sizing = Sizing {
      memory: 64 << 20,
      disk: 4 << 30,
      extent_bytes: 128 << 10,
      fanout: 8,
    };
    let store = TestStore::start_sized("w13-bench-153mib", sizing);
    let disk = store.handle();
    let workers = 13usize;
    let mut pool = BulkPool::start_with(
      derived!(workers, "M5 Max BulkPool 13 helpers", ["bench"]),
      derived!(64usize, "bench waiter bound", ["bench"]),
    );
    let runtime = test_runtime(1);

    let total_len: usize = 153 * 1024 * 1024;
    let window_bytes: usize = PIECE_BYTES * 4; // 256 KiB Git pack window
    let max_bytes = u64::try_from(total_len).unwrap();

    run_on_shard(&runtime, pool.end(), move || async move {
      let (payload_id, expected_window_digests) =
        land_large_sliced_payload(&disk, 1, total_len, 9_001).await;

      let mut window_places = Vec::with_capacity(total_len / window_bytes);
      let mut off = 0u64;
      while off < max_bytes {
        let len = (max_bytes - off).min(window_bytes as u64);
        window_places.push(Place {
          payload: payload_id,
          offset: off,
          len,
        });
        off += len;
      }

      // Warm page cache once so both serial and parallel compare identical page-cache residency.
      let warm = disk
        .places_flat(window_places.clone(), max_bytes)
        .await
        .unwrap();
      assert_eq!(warm.data.len(), total_len);
      drop(warm);

      #[cfg(unix)]
      let fd_before = open_fd_count();
      #[cfg(not(unix))]
      let fd_before = 0usize;

      let rounds = 5usize;
      let mut plan_us_samples = Vec::with_capacity(rounds);
      let mut serial_keyed_ms = Vec::with_capacity(rounds);
      let mut serial_keyed_plus_plain_ms = Vec::with_capacity(rounds);
      let mut par_slabs_keyed_ms = Vec::with_capacity(rounds);
      let mut par_slabs_fused_ms = Vec::with_capacity(rounds);
      let mut par_flat_keyed_ms = Vec::with_capacity(rounds);

      let cap = max_bytes * 4;
      let extent_cap = derived_extent_bytes(max_bytes, workers).get();

      for round in 0..rounds {
        // 1. Metadata planning latency alone.
        let t_plan = Instant::now();
        let plan = disk
          .plan_verified_spans(window_places.clone(), max_bytes, extent_cap)
          .await
          .unwrap();
        let plan_us = t_plan.elapsed().as_secs_f64() * 1_000_000.0;
        plan_us_samples.push(plan_us);
        drop(plan);

        // 2. Serial `StoreOwner::places_flat` (+ serial 256 KiB plain BLAKE3 modeling Git).
        let t_ser = Instant::now();
        let ser_flat = disk
          .places_flat(window_places.clone(), max_bytes)
          .await
          .unwrap();
        let ser_keyed = t_ser.elapsed().as_secs_f64() * 1_000.0;
        let ser_plain_digests: Vec<Identity> = ser_flat
          .data
          .chunks(window_bytes)
          .map(|c| *blake3::hash(c).as_bytes())
          .collect();
        let ser_both = t_ser.elapsed().as_secs_f64() * 1_000.0;
        if round == 0 {
          assert_eq!(ser_plain_digests, expected_window_digests);
        }
        serial_keyed_ms.push(ser_keyed);
        serial_keyed_plus_plain_ms.push(ser_both);

        // 3. Parallel 13-helper verified slabs (keyed BLAKE3 only).
        let t_par_k = Instant::now();
        let batch_k = read_verified_spans(
          &disk,
          window_places.clone(),
          max_bytes,
          ParallelReadOptions {
            max_extent_bytes: Some(extent_cap),
            plain_window_bytes: None,
          },
          ParallelReadBudget::Cap(cap),
        )
        .await
        .unwrap();
        let par_k = t_par_k.elapsed().as_secs_f64() * 1_000.0;
        assert_eq!(batch_k.total_bytes, total_len);
        par_slabs_keyed_ms.push(par_k);
        drop(batch_k);

        // 4. Parallel 13-helper verified slabs (fused keyed + 256 KiB plain BLAKE3).
        let t_par_f = Instant::now();
        let batch_f = read_verified_spans(
          &disk,
          window_places.clone(),
          max_bytes,
          ParallelReadOptions {
            max_extent_bytes: Some(extent_cap),
            plain_window_bytes: Some(window_bytes),
          },
          ParallelReadBudget::Cap(cap),
        )
        .await
        .unwrap();
        let par_f = t_par_f.elapsed().as_secs_f64() * 1_000.0;
        if round == 0 {
          let got_digests: Vec<Identity> = batch_f
            .slabs
            .iter()
            .flat_map(|s| s.plain_digests.iter().copied())
            .collect();
          assert_eq!(got_digests, expected_window_digests);
        }
        par_slabs_fused_ms.push(par_f);
        drop(batch_f);

        // 5. Parallel 13-helper contiguous `FlatChunks` (`read_places_flat`).
        let t_par_flat = Instant::now();
        let par_flat = read_places_flat(
          &disk,
          window_places.clone(),
          max_bytes,
          ParallelReadOptions {
            max_extent_bytes: Some(extent_cap),
            plain_window_bytes: None,
          },
          ParallelReadBudget::Cap(cap),
        )
        .await
        .unwrap();
        let par_flat_ms_val = t_par_flat.elapsed().as_secs_f64() * 1_000.0;
        if round == 0 {
          assert_eq!(par_flat, ser_flat);
        }
        par_flat_keyed_ms.push(par_flat_ms_val);
        drop(par_flat);
        drop(ser_flat);
      }

      #[cfg(unix)]
      let fd_after = open_fd_count();
      #[cfg(not(unix))]
      let fd_after = 0usize;

      let best = |v: &[f64]| v.iter().copied().fold(f64::INFINITY, f64::min);
      let median = |v: &mut Vec<f64>| {
        v.sort_by(f64::total_cmp);
        v[v.len() / 2]
      };
      let plan_med_us = median(&mut plan_us_samples.clone());
      let ser_k_med = median(&mut serial_keyed_ms.clone());
      let ser_b_med = median(&mut serial_keyed_plus_plain_ms.clone());
      let par_k_med = median(&mut par_slabs_keyed_ms.clone());
      let par_f_med = median(&mut par_slabs_fused_ms.clone());
      let par_flat_med = median(&mut par_flat_keyed_ms.clone());

      let speedup_keyed = ser_k_med / par_k_med;
      let speedup_fused = ser_b_med / par_f_med;
      let speedup_flat = ser_k_med / par_flat_med;
      let helpers_max = STORE_PARALLEL_HELPERS_MAX.load(Ordering::Relaxed);

      eprintln!(
        "W13-1 153 MiB benchmark (workers={workers}, extent_cap={extent_cap}, rounds={rounds}):\n\
         plan_verified_spans:       median={plan_med_us:.1} us, best={:.1} us, all={plan_us_samples:.1?}\n\
         serial places_flat(keyed): median={ser_k_med:.2} ms, best={:.2} ms, all={serial_keyed_ms:.2?}\n\
         serial keyed+plain(256K):  median={ser_b_med:.2} ms, best={:.2} ms, all={serial_keyed_plus_plain_ms:.2?}\n\
         parallel slabs(keyed):     median={par_k_med:.2} ms, best={:.2} ms, speedup={speedup_keyed:.2}x, all={par_slabs_keyed_ms:.2?}\n\
         parallel slabs(fused):     median={par_f_med:.2} ms, best={:.2} ms, speedup={speedup_fused:.2}x, all={par_slabs_fused_ms:.2?}\n\
         parallel flat(keyed):      median={par_flat_med:.2} ms, best={:.2} ms, speedup={speedup_flat:.2}x, all={par_flat_keyed_ms:.2?}\n\
         helpers_max={helpers_max}, fd_before={fd_before}, fd_after={fd_after}",
        best(&plan_us_samples),
        best(&serial_keyed_ms),
        best(&serial_keyed_plus_plain_ms),
        best(&par_slabs_keyed_ms),
        best(&par_slabs_fused_ms),
        best(&par_flat_keyed_ms),
      );

      assert_eq!(
        fd_after, fd_before,
        "zero FD leaks across 153 MiB benchmark"
      );
      assert!(
        helpers_max >= 2,
        "must use >= 2 helpers (got {helpers_max})"
      );
      assert!(
        speedup_keyed >= 5.0,
        "parallel slabs keyed speedup must be >= 5x (got {speedup_keyed:.2}x)"
      );
      assert!(
        speedup_fused >= 5.0,
        "parallel slabs fused speedup must be >= 5x (got {speedup_fused:.2}x)"
      );
    });

    runtime.shutdown().expect("test runtime shuts down");
    pool.stop();
  }
}
