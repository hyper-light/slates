//! Parallel multi-MiB [`PreDigestedSlab`] landing writer for Git pushes (Wave 13.2 `W13.2-C1`,
//! §4.17.1).
//!
//! **Why this exists.** [`super::landed_in_pieces`] previously streamed pack payloads to
//! `StoreOwner` one `64 KiB` (`PIECE_BYTES`) piece at a time, forcing `StoreOwner` to compute
//! plain BLAKE3, per-`64 KiB` keyed BLAKE3 `B`-rows, and CRC-32C serially on one thread across
//! thousands of IPC round-trips.
//!
//! **How it works.**
//! 1. Before opening `SectionKind::Payload`, derives a fair per-landing budget share
//!    ([`derived_landing_budget`]) from live `state.store.admittable()`, queries live `BulkPool`
//!    worker availability (`batch_worker_slots`), and reserves exact worst-case slab RAM under the
//!    shared `state.rs`-hooked [`ShardBudgetGuard`] (`parallel_read`). If `ShardBudget` cannot
//!    admit even one [`PIECE_BYTES`] slab, falls back cleanly to plain `open.section` +
//!    [`stream_piecewise_fallback`] without minting an unused [`PreDigestContext`].
//! 2. When `workers >= 1` and `len > PIECE_BYTES`, pipelines `1..=workers + 1` slabs across
//!    `BulkPool` via [`crate::bulk_pool::spawn_job`] (overlapping 1 `StoreOwner` write with all
//!    live `BulkPool` workers, including `workers == 1` 2-core hosts and `<= slab_cap` single-slab
//!    pushes), recycling returned buffers and yielding cooperatively via
//!    `slates_rt::futures::others_waiting()` / `STEP_QUANTUM_CEILING_NS` so Shard 0 never faults
//!    multiple multi-MiB slabs synchronously in one poll (R9).
//! 3. Arms [`InFlightBatchGuard`] across all offloaded jobs with [`HelperCancelGuard`] as the LAST
//!    field of both [`SlabTask`] and [`SlabTaskOutput`] so `Vec<u8>` and `PreDigestedSlab` always
//!    drop strictly before `in_flight` reaches `0`; on mid-flight cancellation or error, helpers
//!    stop between `64 KiB` chunks (`digest_slab_cancellable`) and `ShardBudget` release is
//!    deferred until helpers settle. When `workers == 0`, `len <= PIECE_BYTES`, or all helpers are
//!    transiently busy (`!job.is_offloaded()`), runs R9-paced [`PIECE_BYTES`] inline slabs (R8).

use core::future::Future;
use core::pin::Pin;
use core::task::{Context, Poll};
use std::collections::VecDeque;

use slates_machine::{Derived, derived};
use slates_store::digest::{PreDigestContext, PreDigestedSlab, predigest_slab_cap};
use slates_store::log::SectionKind;
use slates_store::owner::{OwnerError, SlicedLanding};
use slates_store::staging::Identity;
use slates_store::store::{PIECE_BYTES, StoreError};
use slates_vcs::content::{HashedWindows, ParallelWindowHasher, WindowDigest, WindowWork};
use slates_vcs::index::{HelperAnswer, HelperJob, Helpers, Taken};

use crate::bulk_pool::JobHandle;
use crate::vcs_store::parallel_read::{
  BatchCancelHandle, HelperCancelGuard, InFlightBatchGuard, ShardBudgetGuard,
};

#[cfg(test)]
std::thread_local! {
  /// Test-only per-thread mirror of pre-digested slab bytes sent through `open.part_predigested`
  /// on the calling shard so piecewise-fallback tests are immune to concurrent pre-digested writes
  /// on other test threads.
  static SHARD_PREDIGESTED_SLAB_BYTES: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
}

/// Returns pre-digested slab bytes sent through `open.part_predigested` on the calling shard
/// thread (tests only).
#[cfg(test)]
pub(crate) fn shard_predigested_slab_bytes() -> u64 {
  SHARD_PREDIGESTED_SLAB_BYTES.with(core::cell::Cell::get)
}

/// Records `bytes` sent via `open.part_predigested` into this shard's test-only counter (no-op in
/// non-test builds).
#[inline]
fn record_shard_predigested_slab_bytes(bytes: usize) {
  #[cfg(test)]
  {
    let delta = u64::try_from(bytes).unwrap_or(u64::MAX);
    let _ =
      SHARD_PREDIGESTED_SLAB_BYTES.try_with(|cell| cell.set(cell.get().saturating_add(delta)));
  }
  #[cfg(not(test))]
  let _ = bytes;
}

/// Sends one [`PreDigestedSlab`] through `open.part_predigested` and updates the calling shard's
/// test-only byte counter after acceptance.
async fn send_predigested_slab(
  open: &mut SlicedLanding,
  slab: PreDigestedSlab,
) -> Result<Vec<u8>, OwnerError> {
  let slab_len = slab.len();
  let returned = open.part_predigested(slab).await?;
  record_shard_predigested_slab_bytes(slab_len);
  Ok(returned)
}

/// Execution strategy selected by [`plan_slab_geometry`]: offloaded onto `BulkPool` helpers
/// whenever `workers >= 1` and `len > PIECE_BYTES`, or R9-paced [`PIECE_BYTES`] inline slabs when
/// `workers == 0` or `len <= PIECE_BYTES` (R8, R9).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WriteMode {
  Inline,
  Offload,
}

/// Pure R3/R8 sizing output returned by [`plan_slab_geometry`], upholding the strict invariant
/// `slab_memory_charge(slab_bytes) * max_in_flight == total_charge`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SlabGeometry {
  mode: WriteMode,
  slab_bytes: usize,
  max_in_flight: usize,
  total_charge: u64,
}

/// Admitted slab sizing and pipeline depth backed by a live `state.rs`-hooked [`ShardBudgetGuard`].
struct SlabWritePlan {
  guard: ShardBudgetGuard,
  geometry: SlabGeometry,
}

/// Owned slab payload and cancel token moved into a `BulkPool` pre-digest job.
///
/// Field declaration order is load-bearing for `Drop`: `buffer` frees its heap memory strictly
/// before `cancel` decrements `in_flight`.
struct SlabTask {
  ctx: PreDigestContext,
  slab_offset: u64,
  buffer: Vec<u8>,
  cancel: HelperCancelGuard,
}

/// Output of one `BulkPool` pre-digest job returned to the coordinator shard.
///
/// Field declaration order is load-bearing for `Drop`: `result` (holding `PreDigestedSlab` and its
/// `Vec<u8>`) frees its heap memory strictly before `_cancel` decrements `in_flight`.
struct SlabTaskOutput {
  result: Result<Option<PreDigestedSlab>, StoreError>,
  _cancel: HelperCancelGuard,
}

impl SlabTask {
  fn run(self) -> SlabTaskOutput {
    let Self {
      ctx,
      slab_offset,
      buffer,
      cancel,
    } = self;
    let result = ctx.digest_slab_cancellable(slab_offset, buffer, || cancel.is_cancelled());
    SlabTaskOutput {
      result,
      _cancel: cancel,
    }
  }
}

/// Result of attempting to refill the offloaded pre-digest pipeline in [`enqueue_predigest_jobs`].
enum EnqueueOutcome {
  /// Pipeline reached `max_in_flight` or end-of-payload (`*at == len`).
  Ready,
  /// All `BulkPool` helpers are transiently busy while earlier slabs are already in flight: drain
  /// the front offloaded slab before retrying offload.
  DrainInFlight,
  /// All `BulkPool` helpers are transiently busy/dedicated with zero slabs in flight: stream
  /// `[start..end)` inline in R9-paced [`PIECE_BYTES`] sub-slabs to restore slab alignment.
  RunPacedInline { start: u64, end: u64 },
}

/// Streams a Git push's `SectionKind::Payload` (`(identity, len)` in the origin shard's content
/// store) into `open` via multi-MiB [`PreDigestedSlab`]s pre-digested across `BulkPool` helpers
/// (falling back to R9-paced [`PIECE_BYTES`] inline slabs when `BulkPool` has 0 live helpers,
/// `len <= PIECE_BYTES`, or all helpers are busy; falling back to plain `open.section` +
/// [`stream_piecewise_fallback`] only when `ShardBudget` cannot admit even one [`PIECE_BYTES`]
/// slab).
pub(super) async fn land_payload_parallel(
  open: &mut SlicedLanding,
  pack: (slates_vcs::ContentId, u64),
) -> Result<(), OwnerError> {
  let (identity, len) = pack;
  if len == 0 {
    open.section(SectionKind::Payload, 0).await?;
    return Ok(());
  }
  let slab_cap = predigest_slab_cap().get();
  let Some(plan) = acquire_write_plan(slab_cap, len) else {
    open.section(SectionKind::Payload, len).await?;
    return stream_piecewise_fallback(open, (identity, len)).await;
  };
  let ctx = open.section_predigest(SectionKind::Payload, len).await?;
  stream_predigested_slabs(open, ctx, (identity, len), plan).await
}

/// Computes worst-case RAM charge for one slab of `slab_bytes` bytes plus its per-[`PIECE_BYTES`]
/// `B`-row digest vector.
fn slab_memory_charge(slab_bytes: usize) -> Option<u64> {
  let payload = u64::try_from(slab_bytes).ok()?;
  let blocks = u64::try_from(slab_bytes.div_ceil(PIECE_BYTES)).ok()?;
  let digest_width = u64::try_from(core::mem::size_of::<Identity>()).ok()?;
  let digests = blocks.checked_mul(digest_width)?;
  payload.checked_add(digests)
}

/// Derived fair per-landing byte share of `admittable` `ShardBudget`: claims at most
/// `admittable / bulk_pool::INBOX_SLOTS` (half of free headroom) so concurrent pushes never starve
/// peers into uncharged piecewise fallback, falling back to `admittable` only when free headroom is
/// below two [`PIECE_BYTES`] slabs so a lone push can still admit one slab (R3).
fn derived_landing_budget(admittable: u64) -> Derived<u64> {
  derived!(
    {
      let divisor = u64::try_from(crate::bulk_pool::INBOX_SLOTS)
        .unwrap_or(1)
        .max(1);
      let share = admittable.checked_div(divisor).unwrap_or(0);
      let min_slab = slab_memory_charge(PIECE_BYTES).unwrap_or(u64::MAX);
      if share >= min_slab { share } else { admittable }
    },
    "admittable / bulk_pool::INBOX_SLOTS when >= slab_memory_charge(PIECE_BYTES), else admittable",
    [
      "state.store.admittable",
      "bulk_pool::INBOX_SLOTS",
      "slates_store::store::PIECE_BYTES",
    ]
  )
}

/// Derived maximum concurrent in-flight pre-digested slabs for `workers` live `BulkPool` helpers:
/// `1` when `workers == 0` (inline), else `workers + 1` (one slab writing on `StoreOwner`
/// overlapped with `workers` slabs digesting on `BulkPool`, strictly `<= workers * INBOX_SLOTS`
/// for all `workers >= 1`; R3).
fn derived_pipeline_depth(workers: usize) -> Derived<usize> {
  derived!(
    if workers == 0 {
      1
    } else {
      workers.saturating_add(1)
    },
    "1 when workers == 0 (inline), else workers + 1 (StoreOwner + BulkPool overlap <= workers * INBOX_SLOTS)",
    ["bulk_pool::batch_worker_slots", "bulk_pool::INBOX_SLOTS"]
  )
}

/// Largest power-of-two [`PIECE_BYTES`]-aligned slab length `<= cap` whose [`slab_memory_charge`]
/// fits within `budget`, or `None` if not even one [`PIECE_BYTES`] slab fits.
fn fit_slab_bytes(cap: usize, budget: u64) -> Option<usize> {
  let mut size = cap;
  while size >= PIECE_BYTES {
    if let Some(charge) = slab_memory_charge(size)
      && charge <= budget
    {
      return Some(size);
    }
    size >>= 1;
  }
  None
}

/// Reserves `ShardBudget` room under a shared `state.rs`-hooked [`ShardBudgetGuard`] for a derived
/// [`SlabGeometry`] bounded by `slab_cap`, live `BulkPool` workers, and fair `admittable` headroom.
fn acquire_write_plan(slab_cap: usize, len: u64) -> Option<SlabWritePlan> {
  let workers = crate::bulk_pool::batch_worker_slots();
  crate::state::with_state(|state| {
    let owner = crate::state::current_owner()?;
    let admittable = state.store.admittable();
    let geometry = plan_slab_geometry(slab_cap, len, workers, admittable)?;
    let reservation = state.store.reserve(geometry.total_charge).ok()?;
    Some(SlabWritePlan {
      guard: ShardBudgetGuard::from_reservation(owner, reservation),
      geometry,
    })
  })
  .flatten()
}

/// Pure R3/R8/R9 slab-size, concurrency, and execution-mode sizing bounded by a fair share of
/// `admittable`:
/// - Uses R9-paced [`WriteMode::Inline`] capped at [`PIECE_BYTES`] when `workers == 0` or
///   `len <= PIECE_BYTES`.
/// - Uses [`WriteMode::Offload`] whenever `workers >= 1` and `len > PIECE_BYTES`, offloading
///   `<= cap` single-slab payloads with exact `slab_bytes == len` and allowing pipeline depth
///   `<= workers + 1` (so `workers == 1` overlaps 1 helper with `StoreOwner` on `total_slabs >= 2`).
fn plan_slab_geometry(
  cap: usize,
  len: u64,
  workers: usize,
  admittable: u64,
) -> Option<SlabGeometry> {
  if len == 0 {
    return None;
  }
  let fair_budget = derived_landing_budget(admittable).get();
  let piece_u64 = u64::try_from(PIECE_BYTES).ok()?;
  if workers == 0 || len <= piece_u64 {
    let slab_bytes = usize::try_from(len.min(piece_u64)).ok()?.min(cap);
    let total_charge = slab_memory_charge(slab_bytes)?;
    return (total_charge <= fair_budget).then_some(SlabGeometry {
      mode: WriteMode::Inline,
      slab_bytes,
      max_in_flight: 1,
      total_charge,
    });
  }
  plan_offload_geometry(cap, len, workers, fair_budget)
}

/// Sizes an offloaded (`workers >= 1 && len > PIECE_BYTES`) multi-slab or single-slab plan against
/// `fair_budget`, upholding `slab_memory_charge(slab_bytes) * max_in_flight == total_charge`.
fn plan_offload_geometry(
  cap: usize,
  len: u64,
  workers: usize,
  fair_budget: u64,
) -> Option<SlabGeometry> {
  let cap_u64 = u64::try_from(cap).ok()?;
  if len <= cap_u64 {
    let single = usize::try_from(len).ok()?;
    let charge = slab_memory_charge(single)?;
    if charge <= fair_budget {
      return Some(SlabGeometry {
        mode: WriteMode::Offload,
        slab_bytes: single,
        max_in_flight: 1,
        total_charge: charge,
      });
    }
  }
  let slab_bytes = fit_slab_bytes(cap, fair_budget)?;
  let slab_u64 = u64::try_from(slab_bytes).ok()?;
  let one_charge = slab_memory_charge(slab_bytes)?;
  let total_slabs = usize::try_from(len.div_ceil(slab_u64)).unwrap_or(usize::MAX);
  let desired = derived_pipeline_depth(workers)
    .get()
    .min(total_slabs)
    .max(1);
  let by_budget = usize::try_from(fair_budget.checked_div(one_charge)?).unwrap_or(usize::MAX);
  let max_in_flight = desired.min(by_budget).max(1);
  let total_charge = one_charge.checked_mul(u64::try_from(max_in_flight).ok()?)?;
  Some(SlabGeometry {
    mode: WriteMode::Offload,
    slab_bytes,
    max_in_flight,
    total_charge,
  })
}

/// Computes the byte length of the next slab starting at `at` (strictly `1..=slab_bytes_u64`).
fn next_slab_len(len: u64, at: u64, slab_bytes_u64: u64) -> Result<usize, OwnerError> {
  let remaining = len.saturating_sub(at);
  usize::try_from(remaining.min(slab_bytes_u64)).map_err(|_| OwnerError::Store(StoreError::BadRow))
}

/// Yields cooperatively on the shard when a sibling task is waiting or elapsed work reached
/// `STEP_QUANTUM_CEILING_NS`, then resets `*step_start` (R9).
async fn yield_if_quantum_spent(step_start: &mut u64) {
  let elapsed = slates_rt::futures::now_ns().saturating_sub(*step_start);
  if slates_rt::futures::others_waiting() || elapsed >= crate::config::STEP_QUANTUM_CEILING_NS {
    slates_rt::futures::yield_now().await;
    *step_start = slates_rt::futures::now_ns();
  }
}

/// Fills `buffer` with exact `take` bytes starting at `*at` from the origin shard's content store
/// in one `with_state` borrow, recording `buffer.capacity()` into [`super::LAND_BUFFER_MOST`].
fn fill_landing_slab(
  (identity, len): (slates_vcs::ContentId, u64),
  at: &mut u64,
  take: usize,
  buffer: &mut Vec<u8>,
  recorded_cap: &mut u64,
) -> Result<(), OwnerError> {
  buffer.clear();
  if buffer.capacity() < take {
    buffer
      .try_reserve_exact(take)
      .map_err(|_| OwnerError::Store(StoreError::Sizing("landing slab buffer past memory")))?;
  }
  let mut cursor = *at;
  let filled = crate::state::with_state(|state| {
    while cursor < len && buffer.len() < take {
      let want = take.saturating_sub(buffer.len());
      let before = buffer.len();
      if !crate::vcs_store::homes::held_piece_into(state, (identity, len, cursor), (want, buffer))
        || buffer.len() == before
      {
        return false;
      }
      let added = u64::try_from(buffer.len().saturating_sub(before)).unwrap_or(u64::MAX);
      cursor = cursor.saturating_add(added);
    }
    let cap = u64::try_from(buffer.capacity()).unwrap_or(u64::MAX);
    if cap > *recorded_cap {
      state.count_max(super::LAND_BUFFER_MOST, cap);
      *recorded_cap = cap;
    }
    buffer.len() == take
  })
  .unwrap_or(false);
  if !filled {
    return Err(OwnerError::Store(StoreError::NotStaged));
  }
  *at = cursor;
  Ok(())
}

/// Streams `[start..end)` inline in R9-paced [`PIECE_BYTES`] (`64 KiB`) slabs, yielding between
/// slabs whenever `others_waiting()` or elapsed time reaches `STEP_QUANTUM_CEILING_NS`, reusing
/// `*buffer` across every sub-slab.
async fn stream_inline_range(
  open: &mut SlicedLanding,
  ctx: PreDigestContext,
  pack: (slates_vcs::ContentId, u64),
  (start, end): (u64, u64),
  (buffer, recorded_cap): (&mut Vec<u8>, &mut u64),
) -> Result<(), OwnerError> {
  let piece_u64 = u64::try_from(PIECE_BYTES).unwrap_or(u64::MAX);
  let mut at = start;
  let mut step_start = slates_rt::futures::now_ns();
  while at < end {
    if at > start {
      yield_if_quantum_spent(&mut step_start).await;
    }
    let slab_offset = at;
    let take = next_slab_len(end, at, piece_u64)?;
    fill_landing_slab(pack, &mut at, take, buffer, recorded_cap)?;
    let owned = core::mem::take(buffer);
    let slab = ctx
      .digest_slab(slab_offset, owned)
      .map_err(OwnerError::Store)?;
    *buffer = send_predigested_slab(open, slab).await?;
  }
  Ok(())
}

/// Fills and attempts to offload the next slab onto `BulkPool`, returning `Ok(None)` when
/// offloaded into `in_flight` or `Ok(Some(outcome))` when helpers are transiently busy/dedicated.
fn try_dispatch_next_slab(
  ctx: PreDigestContext,
  pack: (slates_vcs::ContentId, u64),
  slab_bytes_u64: u64,
  (at, recorded_cap): (&mut u64, &mut u64),
  in_flight_guard: &InFlightBatchGuard,
  (recycled, in_flight): (&mut Vec<Vec<u8>>, &mut VecDeque<JobHandle<SlabTaskOutput>>),
) -> Result<Option<EnqueueOutcome>, OwnerError> {
  let slab_offset = *at;
  let take = next_slab_len(pack.1, slab_offset, slab_bytes_u64)?;
  let mut buffer = recycled.pop().unwrap_or_default();
  fill_landing_slab(pack, at, take, &mut buffer, recorded_cap)?;
  let cancel = in_flight_guard
    .spawn_guard()
    .ok_or(OwnerError::Store(StoreError::BadRow))?;
  let task = SlabTask {
    ctx,
    slab_offset,
    buffer,
    cancel,
  };
  let job = crate::bulk_pool::spawn_job(move || task.run());
  if job.is_offloaded() {
    in_flight.push_back(job);
    return Ok(None);
  }
  // Helpers are transiently saturated/dedicated: drop the unrun inline closure (freeing its
  // buffer and cancel token) and rewind the cursor instead of running an unpaced multi-MiB hash.
  drop(job);
  *at = slab_offset;
  if !in_flight.is_empty() {
    return Ok(Some(EnqueueOutcome::DrainInFlight));
  }
  let take_u64 = u64::try_from(take).unwrap_or(u64::MAX);
  Ok(Some(EnqueueOutcome::RunPacedInline {
    start: slab_offset,
    end: slab_offset.saturating_add(take_u64),
  }))
}

/// Refills `in_flight` up to `max_in_flight` by reading slabs from the origin shard's content
/// store and dispatching [`SlabTask`] onto `BulkPool` helpers, yielding cooperatively on
/// `others_waiting()` / `STEP_QUANTUM_CEILING_NS` so Shard 0 never faults multiple multi-MiB slabs
/// synchronously in a single poll (R9).
async fn enqueue_predigest_jobs(
  ctx: PreDigestContext,
  pack: (slates_vcs::ContentId, u64),
  (slab_bytes_u64, max_in_flight): (u64, usize),
  (at, recorded_cap): (&mut u64, &mut u64),
  in_flight_guard: &InFlightBatchGuard,
  (recycled, in_flight): (&mut Vec<Vec<u8>>, &mut VecDeque<JobHandle<SlabTaskOutput>>),
) -> Result<EnqueueOutcome, OwnerError> {
  let len = pack.1;
  let mut step_start = slates_rt::futures::now_ns();
  while *at < len && in_flight.len() < max_in_flight {
    if !in_flight.is_empty() {
      yield_if_quantum_spent(&mut step_start).await;
    }
    if let Some(outcome) = try_dispatch_next_slab(
      ctx,
      pack,
      slab_bytes_u64,
      (at, recorded_cap),
      in_flight_guard,
      (recycled, in_flight),
    )? {
      return Ok(outcome);
    }
    if slates_rt::futures::others_waiting() {
      slates_rt::futures::yield_now().await;
      step_start = slates_rt::futures::now_ns();
    }
  }
  Ok(EnqueueOutcome::Ready)
}

/// Joins the oldest offloaded slab job, writes it through `open.part_predigested`, and returns its
/// cleared buffer into `recycled`.
async fn drain_one_in_flight(
  open: &mut SlicedLanding,
  in_flight: &mut VecDeque<JobHandle<SlabTaskOutput>>,
  recycled: &mut Vec<Vec<u8>>,
  max_in_flight: usize,
) -> Result<(), OwnerError> {
  let Some(job) = in_flight.pop_front() else {
    return Ok(());
  };
  let SlabTaskOutput { result, _cancel } = job.join().await.ok_or(OwnerError::Gone)?;
  drop(_cancel);
  let slab = result.map_err(OwnerError::Store)?.ok_or(OwnerError::Gone)?;
  let returned = send_predigested_slab(open, slab).await?;
  if recycled.len() < max_in_flight {
    recycled.push(returned);
  }
  Ok(())
}

/// Pipelines slabs across `BulkPool` helpers (or runs R9-paced inline slabs when `WriteMode::Inline`),
/// overlapping `StoreOwner` disk writes and recycling returned buffers. The budget/cancellation
/// guard is declared strictly BEFORE `recycled` and `in_flight` so buffers and job handles always
/// drop first and cancellation defers `ShardBudget` release until all `BulkPool` helpers settle.
async fn stream_predigested_slabs(
  open: &mut SlicedLanding,
  ctx: PreDigestContext,
  pack: (slates_vcs::ContentId, u64),
  plan: SlabWritePlan,
) -> Result<(), OwnerError> {
  let SlabWritePlan { guard, geometry } = plan;
  let mut recorded_cap = 0u64;
  if geometry.mode == WriteMode::Inline {
    let _budget_guard = guard;
    let mut buffer = Vec::new();
    return stream_inline_range(
      open,
      ctx,
      pack,
      (0, pack.1),
      (&mut buffer, &mut recorded_cap),
    )
    .await;
  }
  let cancel_handle = BatchCancelHandle::new()
    .map_err(|_| OwnerError::Store(StoreError::Sizing("parallel write cancel slots exhausted")))?;
  let in_flight_guard = InFlightBatchGuard::new(guard, cancel_handle);
  let slab_bytes_u64 = u64::try_from(geometry.slab_bytes).unwrap_or(u64::MAX);
  let max_in_flight = geometry.max_in_flight;
  let len = pack.1;
  let mut at = 0u64;
  let mut recycled: Vec<Vec<u8>> = Vec::new();
  let mut in_flight: VecDeque<JobHandle<SlabTaskOutput>> = VecDeque::new();
  while at < len || !in_flight.is_empty() {
    match enqueue_predigest_jobs(
      ctx,
      pack,
      (slab_bytes_u64, max_in_flight),
      (&mut at, &mut recorded_cap),
      &in_flight_guard,
      (&mut recycled, &mut in_flight),
    )
    .await?
    {
      EnqueueOutcome::Ready | EnqueueOutcome::DrainInFlight => {
        drain_one_in_flight(open, &mut in_flight, &mut recycled, max_in_flight).await?;
      }
      EnqueueOutcome::RunPacedInline { start, end } => {
        let mut buf = recycled.pop().unwrap_or_default();
        stream_inline_range(open, ctx, pack, (start, end), (&mut buf, &mut recorded_cap)).await?;
        at = end;
        if recycled.len() < max_in_flight {
          recycled.push(buf);
        }
      }
    }
  }
  drop(in_flight);
  drop(recycled);
  let _budget_guard = in_flight_guard
    .disarm()
    .map_err(|_| OwnerError::Store(StoreError::BadRow))?;
  Ok(())
}

/// Tight-budget fallback when `ShardBudget` cannot admit even one [`PIECE_BYTES`] reservation:
/// streams one reused [`PIECE_BYTES`] buffer via [`SlicedLanding::part`] on a plain section.
async fn stream_piecewise_fallback(
  open: &mut SlicedLanding,
  pack: (slates_vcs::ContentId, u64),
) -> Result<(), OwnerError> {
  let len = pack.1;
  let mut at = 0u64;
  let mut recorded_cap = 0u64;
  let mut buffer = Vec::with_capacity(PIECE_BYTES);
  while at < len {
    super::fill_landing_piece(pack, &mut at, &mut buffer, &mut recorded_cap)?;
    buffer = open.part(buffer).await?;
  }
  Ok(())
}

/// `bytes`, longer than one `window`, with the identity of each of its windows and of the whole, hashed on the bulk
/// helpers a window an item and joined without reading them again ([`ParallelWindowHasher`]). The helpers hash copies,
/// charged to the shard's budget a wave at a time ([`WindowWave`]); where no helper runs, or the budget has no room for
/// a copy, the next window is hashed in this task where it lies, a window a turn. None only where they hold no window to
/// hash.
pub(super) async fn hash_windows(bytes: Vec<u8>, window: usize) -> Option<HashedWindows> {
  let mut hasher = ParallelWindowHasher::new(bytes, window).ok()?;
  while hasher.remaining_windows() > 0 {
    match WindowWave::admitted(window, hasher.remaining_windows()) {
      Some(wave) => wave.hash_next(&mut hasher).await?,
      None => {
        hasher.hash_next_in_place()?;
        slates_rt::futures::yield_now().await;
      }
    }
  }
  hasher.finish().ok()
}

/// The windows of one wave of [`hash_windows`], and the shard's budget held for the copies of them the helpers hash:
/// given back once every copy is let go, a wave dropped as it hashes too ([`InFlightBatchGuard`]).
struct WindowWave {
  /// How many.
  windows: usize,
  /// What is held for their copies.
  copies: InFlightBatchGuard,
}

/// A window's copy to hash, and the token that holds its wave's budget.
///
/// Field declaration order is load-bearing for `Drop`: `work` frees its copy strictly before `cancel` lets the budget
/// go.
struct WindowTask {
  work: WindowWork,
  cancel: HelperCancelGuard,
}

impl WindowTask {
  /// The window's hash, its copy let go before its token; none where the wave was dropped before it was hashed.
  fn run(self) -> Option<WindowDigest> {
    let WindowTask { work, cancel } = self;
    if cancel.is_cancelled() {
      drop(work);
      return None;
    }
    Some(work.hash())
  }
}

impl WindowWave {
  /// A wave of up to `left` windows of `window` bytes, as many as the helpers take at once and the shard's budget has
  /// room for copies of, this caller's share of it ([`derived_landing_budget`]). None where no helper runs, or where
  /// there is room for no copy.
  fn admitted(window: usize, left: usize) -> Option<WindowWave> {
    if crate::bulk_pool::batch_worker_slots() == 0 {
      return None;
    }
    let cancel = BatchCancelHandle::new().ok()?;
    let width = u64::try_from(window).ok()?;
    let most = u64::try_from(left.min(jobs_at_once().get())).ok()?;
    let (windows, guard) = crate::state::with_state(|state| {
      let owner = crate::state::current_owner()?;
      let room = derived_landing_budget(state.store.admittable()).get();
      let windows = room.checked_div(width)?.min(most);
      if windows == 0 {
        return None;
      }
      let reservation = state.store.reserve(windows.checked_mul(width)?).ok()?;
      let guard = ShardBudgetGuard::from_reservation(owner, reservation);
      Some((usize::try_from(windows).ok()?, guard))
    })
    .flatten()?;
    Some(WindowWave {
      windows,
      copies: InFlightBatchGuard::new(guard, cancel),
    })
  }

  /// Hashes `hasher`'s next windows, the wave's, on the helpers.
  async fn hash_next(self, hasher: &mut ParallelWindowHasher) -> Option<()> {
    let WindowWave { windows, copies } = self;
    let tasks = hasher
      .next_batch(windows)?
      .into_iter()
      .map(|work| {
        let cancel = copies.spawn_guard()?;
        Some(WindowTask { work, cancel })
      })
      .collect::<Option<Vec<WindowTask>>>()?;
    let digests = crate::bulk_pool::run_batch(tasks, WindowTask::run).await;
    hasher.commit_batch(digests.into_iter().collect::<Option<Vec<WindowDigest>>>()?)?;
    copies.disarm().ok().map(drop)
  }
}

/// A wave of a pack's windows hashing on the bulk helpers, and how many it holds.
type Wave = (
  usize,
  Pin<Box<dyn Future<Output = Vec<WindowDigest>> + Send>>,
);

/// A push's pack windows on their way through the bulk helpers while the push reads on: those filled and not yet
/// handed over, and the one wave of them under way. One wave at a time keeps their hashes in the pack's order, which is
/// the order the content store keeps them in; what fills meanwhile makes the next.
#[derive(Default)]
pub(super) struct PackHashing {
  /// The windows filled since the wave under way began, in order.
  filled: Vec<WindowWork>,
  /// The wave under way.
  wave: Option<Wave>,
}

impl PackHashing {
  /// Takes `works`, the windows the push just filled.
  pub(super) fn take_in(&mut self, works: impl IntoIterator<Item = WindowWork>) {
    self.filled.extend(works);
  }

  /// Begins a wave of the windows filled where none is under way, and answers one that has ended, its hashes in order;
  /// none where none has. Waits for the wave only where the push needs every hash now (`all`), or where as many windows
  /// wait as every helper's inbox holds, which bounds the copies a push has in flight whatever its client's speed.
  pub(super) async fn turn(&mut self, all: bool) -> Option<Vec<WindowDigest>> {
    if self.wave.is_none() && !self.filled.is_empty() {
      let works = core::mem::take(&mut self.filled);
      let windows = works.len();
      let hashing = crate::bulk_pool::run_batch(works, WindowWork::hash);
      self.wave = Some((windows, Box::pin(hashing)));
    }
    let (windows, wave) = self.wave.as_mut()?;
    let held = windows.saturating_add(self.filled.len());
    let waits = all || held >= jobs_at_once().get();
    let ended = core::future::poll_fn(|cx| match wave.as_mut().poll(cx) {
      Poll::Ready(digests) => Poll::Ready(Some(digests)),
      Poll::Pending if waits => Poll::Pending,
      Poll::Pending => Poll::Ready(None),
    })
    .await?;
    self.wave = None;
    Some(ended)
  }
}

/// What the bulk helpers did for seals.
#[derive(Clone, Copy, Default)]
struct SealedBeside {
  /// Objects sorted.
  sorted: u64,
  /// Index tables built.
  tables: u64,
  /// Object rows encoded for those tables.
  rows: u64,
}

std::thread_local! {
  /// What this shard's helpers did for seals since it was last counted ([`count_sealed_beside`]). Kept here because a
  /// seal takes its jobs' answers with the shard's state lent.
  static SEALED_BESIDE: core::cell::Cell<SealedBeside> =
    const { core::cell::Cell::new(SealedBeside { sorted: 0, tables: 0, rows: 0 }) };
}

/// Counts on `state` what the bulk helpers did for seals on this shard since it was last counted
/// ([`super::PARALLEL_SORTED_ENTRIES`], [`super::PARALLEL_INDEX_TABLES`], [`super::HELPER_ENCODED_OBJECT_ROWS`]).
pub(super) fn count_sealed_beside(state: &mut crate::state::ShardState) {
  let SealedBeside {
    sorted,
    tables,
    rows,
  } = SEALED_BESIDE.take();
  state.count(super::PARALLEL_SORTED_ENTRIES, sorted);
  state.count(super::PARALLEL_INDEX_TABLES, tables);
  state.count(super::HELPER_ENCODED_OBJECT_ROWS, rows);
}

/// Lets go what the bulk helpers did for seals on this shard since it was last counted ([`count_sealed_beside`]): the
/// shard it would be counted on has ended ([`super::drain_on_shard_take`]).
pub(super) fn drain_sealed_beside() {
  let _ = SEALED_BESIDE.try_with(core::cell::Cell::take);
}

/// A job of a push's seal that answers an `A`, from its handing to its answer's taking.
enum SealJob<A> {
  /// Handed: on a helper, or to run as its answer is taken where none had room for it.
  Handed(JobHandle<A>),
  /// On a helper, the seal's task to be woken by its end.
  Awaited(Pin<Box<dyn Future<Output = Option<A>> + Send>>),
  /// Ended on its helper while the seal's task awaited it: its answer, none where its helper ended without one.
  Ended(Option<A>),
}

impl<A: Send + 'static> SealJob<A> {
  /// Moves a job on a helper on to how it stands, `waiting` to be woken by its end: ready once it has ended, or where
  /// it runs only as its answer is taken.
  fn poll_ended(&mut self, waiting: &mut Context<'_>) -> Poll<()> {
    if let SealJob::Handed(job) = self {
      if !job.is_offloaded() {
        return Poll::Ready(());
      }
      let SealJob::Handed(job) = core::mem::replace(self, SealJob::Ended(None)) else {
        return Poll::Ready(());
      };
      *self = SealJob::Awaited(Box::pin(job.join()));
    }
    let SealJob::Awaited(ending) = self else {
      return Poll::Ready(());
    };
    ending.as_mut().poll(waiting).map(|answer| {
      *self = SealJob::Ended(answer);
    })
  }
}

impl SealJob<HelperAnswer> {
  /// How it stands now, and whether a helper ran it.
  fn taken(&mut self) -> (Taken, bool) {
    match self {
      SealJob::Handed(job) => {
        let beside = job.is_offloaded();
        let taken = match job.try_recv() {
          Ok(Some(answer)) => Taken::Answered(answer),
          Ok(None) => Taken::Running,
          Err(crate::bulk_pool::JobAborted) => Taken::Lost,
        };
        (taken, beside)
      }
      SealJob::Awaited(_) => {
        // Asked before its end was awaited whole (the push's edge stepped it for another reason): looked at, the
        // seal's task woken by the next wait.
        let _ = self.poll_ended(&mut Context::from_waker(core::task::Waker::noop()));
        match self {
          SealJob::Ended(_) => self.taken(),
          _ => (Taken::Running, true),
        }
      }
      SealJob::Ended(answer) => (answer.take().map_or(Taken::Lost, Taken::Answered), true),
    }
  }
}

/// The bulk helpers as a push's seal uses them (`slates_git::store::Staging::helped_by`): each job on whichever helper
/// is free, its answer taken in the order the jobs were handed. A job no helper had room for runs as its answer is
/// taken, in the seal's turn, as it would have run there without them.
#[derive(Default)]
pub(super) struct SealHelpers {
  /// The jobs out, oldest first.
  jobs: VecDeque<SealJob<HelperAnswer>>,
}

impl core::fmt::Debug for SealHelpers {
  fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
    f.debug_struct("SealHelpers")
      .field("jobs", &self.jobs.len())
      .finish()
  }
}

impl Helpers for SealHelpers {
  /// What every helper's inbox holds; one where every helper has gone since the seal began, its jobs then run in its
  /// turns one after another.
  fn width(&self) -> usize {
    jobs_at_once().get()
  }

  fn hand(&mut self, job: HelperJob) {
    let job = SealJob::Handed(crate::bulk_pool::spawn_job(job));
    self.jobs.push_back(job);
  }

  fn take(&mut self) -> Taken {
    let Some(oldest) = self.jobs.front_mut() else {
      return Taken::Running;
    };
    let (taken, beside) = oldest.taken();
    if let Taken::Answered(answer) = &taken {
      self.jobs.pop_front();
      if beside {
        note_sealed_beside(answer);
      }
    }
    taken
  }

  fn poll_ended(&mut self, waiting: &mut Context<'_>) -> Poll<()> {
    match self.jobs.front_mut() {
      Some(oldest) => oldest.poll_ended(waiting),
      None => Poll::Ready(()),
    }
  }
}

/// Notes `answer`, a helper's, for [`count_sealed_beside`].
pub(super) fn note_sealed_beside(answer: &HelperAnswer) {
  let of = |len: usize| u64::try_from(len).unwrap_or(u64::MAX);
  let SealedBeside {
    mut sorted,
    mut tables,
    mut rows,
  } = SEALED_BESIDE.get();
  match answer {
    HelperAnswer::Sorted(places) => sorted = sorted.saturating_add(of(places.len())),
    HelperAnswer::Tables(Ok(built), encoded) => {
      tables = tables.saturating_add(of(built.len()));
      rows = rows.saturating_add(of(encoded.len()));
    }
    HelperAnswer::Tables(Err(_), _) => {}
  }
  SEALED_BESIDE.set(SealedBeside {
    sorted,
    tables,
    rows,
  });
}

/// A job that answers nothing here: what it made it sends itself.
type Silent = Box<dyn FnOnce() + Send>;

/// A push's commits being numbered on a bulk helper beside its seal's turns
/// (`slates_git::store::Staging::take_numbering`): what the seal awaits where its turns reach the first row that needs a
/// number before the helper ends.
pub(crate) struct NumberedBeside {
  /// The job.
  job: SealJob<()>,
}

impl NumberedBeside {
  /// Gives a bulk helper the job `take` answers, taken only once a helper has room for it: the numbering of every commit
  /// is one job, which no turn of the shard's could run whole, so where no helper has room nothing is taken and the
  /// seal's turns number the commits a few at a time.
  pub(crate) fn begun(take: impl FnOnce() -> Option<Silent>) -> Option<NumberedBeside> {
    let (give, given) = std::sync::mpsc::sync_channel::<Silent>(ONE_JOB);
    let job = crate::bulk_pool::spawn_job(move || {
      // Nothing is given where the push turned out to have nothing to number.
      if let Ok(numbering) = given.recv() {
        numbering();
      }
    });
    if !job.is_offloaded() {
      return None;
    }
    // A helper that died since lets the job go with the commits it took, and the seal is refused for it.
    let _ = give.try_send(take()?);
    Some(NumberedBeside {
      job: SealJob::Handed(job),
    })
  }

  /// Ready once the helper has ended the job.
  pub(crate) fn poll_ended(&mut self, waiting: &mut Context<'_>) -> Poll<()> {
    self.job.poll_ended(waiting)
  }
}

/// Shape: one push's numbering is one job.
const ONE_JOB: usize = 1;

/// The bulk helpers for a push's seal, where this shard has any.
pub(crate) fn seal_helpers() -> Option<Box<dyn Helpers>> {
  (crate::bulk_pool::batch_worker_slots() > 0)
    .then(|| Box::new(SealHelpers::default()) as Box<dyn Helpers>)
}

/// Derived: the jobs one push has on the bulk helpers or waiting for one at once (a pack's windows hashing, past which
/// its push waits for them; its seal's sorts and tables): what every bulk helper's inbox holds, one at least.
fn jobs_at_once() -> Derived<usize> {
  derived!(
    crate::bulk_pool::batch_worker_slots()
      .saturating_mul(crate::bulk_pool::INBOX_SLOTS)
      .max(1),
    "batch_worker_slots * INBOX_SLOTS, 1 at least",
    ["bulk_pool::batch_worker_slots", "bulk_pool::INBOX_SLOTS"]
  )
}

#[cfg(test)]
mod tests {
  use super::*;
  use slates_store::digest::predigest_slab_cap;

  fn assert_charge_invariant(geom: SlabGeometry) {
    let one = slab_memory_charge(geom.slab_bytes).unwrap();
    let expected = one * u64::try_from(geom.max_in_flight).unwrap();
    assert_eq!(
      geom.total_charge, expected,
      "charge invariant failed for {geom:?}"
    );
  }

  fn assert_planned_geometry(
    geom: SlabGeometry,
    mode: WriteMode,
    slab_bytes: usize,
    max_in_flight: usize,
  ) {
    assert_eq!(geom.mode, mode);
    assert_eq!(geom.slab_bytes, slab_bytes);
    assert_eq!(geom.max_in_flight, max_in_flight);
    assert_charge_invariant(geom);
  }

  fn assert_fair_share_geometry(cap: usize, cap_u64: u64) {
    let shared_room = cap_u64 * 8;
    let peer_a = plan_slab_geometry(cap, cap_u64 * 20, 13, shared_room).unwrap();
    assert!(peer_a.total_charge <= shared_room / 2);
    assert_charge_invariant(peer_a);
    let peer_b =
      plan_slab_geometry(cap, cap_u64 * 20, 13, shared_room - peer_a.total_charge).unwrap();
    assert_eq!(peer_b.mode, WriteMode::Offload);
    assert_charge_invariant(peer_b);
  }

  fn assert_tight_budget_geometry(cap: usize, cap_u64: u64) {
    let tight = u64::try_from(PIECE_BYTES * 5).unwrap();
    let shrunk = plan_slab_geometry(cap, cap_u64 * 4, 8, tight).unwrap();
    assert_eq!(shrunk.mode, WriteMode::Offload);
    assert!(shrunk.slab_bytes >= PIECE_BYTES && shrunk.slab_bytes.is_power_of_two());
    assert!(shrunk.total_charge <= tight);
    assert_charge_invariant(shrunk);
  }

  /// Do: size slab geometry across quantum-sized payloads, single-slab `<= cap` payloads, 2-core
  /// (`workers == 1`), multi-worker, zero-worker (R8), fair-share concurrency, and tight budgets.
  /// Expect: exact `slab_memory_charge(slab_bytes) * max_in_flight == total_charge`, `BulkPool`
  /// offload for `workers >= 1 && len > PIECE_BYTES`, `max_in_flight == 2` when `workers == 1` and
  /// `total_slabs >= 2`, R9 `PIECE_BYTES`-capped inline on `workers == 0`, fair budget share
  /// leaving room for concurrent peers, and `None` below one `PIECE_BYTES` slab.
  #[test]
  fn slab_geometry_obeys_workers_payload_size_and_budget() {
    let cap = predigest_slab_cap().get();
    let cap_u64 = u64::try_from(cap).unwrap();
    let plenty = cap_u64 * 64;

    // <= PIECE_BYTES payload runs inline without BulkPool hop, exact charge.
    assert_planned_geometry(
      plan_slab_geometry(cap, 12_345, 16, plenty).unwrap(),
      WriteMode::Inline,
      12_345,
      1,
    );

    // PIECE_BYTES < len <= cap offloads to BulkPool with exact `slab_bytes == len` (not `cap`).
    let single_len = PIECE_BYTES * 3 + 777;
    assert_planned_geometry(
      plan_slab_geometry(cap, u64::try_from(single_len).unwrap(), 1, plenty).unwrap(),
      WriteMode::Offload,
      single_len,
      1,
    );

    // 2-core (`workers == 1`) with >= 2 slabs gets `max_in_flight == 2` (overlapping 1 helper + StoreOwner).
    assert_planned_geometry(
      plan_slab_geometry(cap, cap_u64 * 3, 1, plenty).unwrap(),
      WriteMode::Offload,
      cap,
      2,
    );

    // Zero workers (R8 inline) caps inline slab to PIECE_BYTES (R9 quantum slice).
    assert_planned_geometry(
      plan_slab_geometry(cap, cap_u64 * 5, 0, plenty).unwrap(),
      WriteMode::Inline,
      PIECE_BYTES,
      1,
    );

    // Multi-worker caps at min(workers + 1, total_slabs) and fair share of admittable.
    assert_planned_geometry(
      plan_slab_geometry(cap, cap_u64 * 3 + 17, 13, plenty).unwrap(),
      WriteMode::Offload,
      cap,
      4,
    );

    assert_fair_share_geometry(cap, cap_u64);
    assert_tight_budget_geometry(cap, cap_u64);

    // Below one PIECE_BYTES slab returns None so caller falls back cleanly to piecewise `part`.
    assert!(plan_slab_geometry(cap, cap_u64 * 2, 8, 1024).is_none());
  }
}
