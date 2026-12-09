//! Parallel multi-MiB [`PreDigestedSlab`] landing writer for Git pushes (Wave 13.2 `W13.2-C1`,
//! §4.17.1).
//!
//! **Why this exists.** [`super::landed_in_pieces`] previously streamed pack payloads to
//! `StoreOwner` one `64 KiB` (`PIECE_BYTES`) piece at a time, forcing `StoreOwner` to compute
//! plain BLAKE3, per-`64 KiB` keyed BLAKE3 `B`-rows, and CRC-32C serially on one thread across
//! thousands of IPC round-trips.
//!
//! **How it works.**
//! 1. Opens `SectionKind::Payload` with [`SlicedLanding::section_predigest`], obtaining a sealed
//!    [`PreDigestContext`] carrying the store's R3 derived multi-MiB [`predigest_slab_cap`].
//! 2. Queries live `BulkPool` worker availability (`batch_worker_slots`) and active `ShardBudget`
//!    headroom (`state.store.admittable()`) to derive both `slab_bytes` (largest power-of-two
//!    [`PIECE_BYTES`]-aligned size `<= ctx.slab_cap()` that fits budget) and `max_in_flight`
//!    (`1..=workers`, bounded by `ShardBudget`), acquiring an RAII [`WriteBudgetGuard`] before
//!    allocating any slab buffer (`fail-safely`).
//! 3. When `max_in_flight <= 1` (`BulkPool` has 0 idle helpers or payload fits in one slab), runs
//!    the unified inline [`PreDigestContext::digest_slab`] + [`SlicedLanding::part_predigested`]
//!    loop with one recycled buffer (R8). When `max_in_flight >= 2`, pipelines up to
//!    `max_in_flight` slabs across `BulkPool` via [`crate::bulk_pool::spawn_job`] while
//!    overlapping `StoreOwner` disk writes and recycling returned buffers with zero `mmap` churn.

use core::marker::PhantomData;
use std::collections::VecDeque;

use slates_mem::budget::Reservation;
use slates_store::digest::{PreDigestContext, PreDigestedSlab};
use slates_store::log::SectionKind;
use slates_store::owner::{OwnerError, SlicedLanding};
use slates_store::staging::Identity;
use slates_store::store::{PIECE_BYTES, StoreError};

use crate::bulk_pool::JobHandle;

/// Cancellation-safe RAII guard releasing a `ShardBudget` reservation back to its exact owning
/// `(shard, state_generation)` once all slab buffers and in-flight handles have dropped.
struct WriteBudgetGuard {
  reservation: Option<Reservation>,
  owner: Option<(u16, u64)>,
  _local: PhantomData<*const ()>,
}

impl Drop for WriteBudgetGuard {
  fn drop(&mut self) {
    let Some(reservation) = self.reservation.take() else {
      return;
    };
    let Some((shard, generation)) = self.owner.take() else {
      return;
    };
    if crate::state::current_generation() != Some(generation) {
      return;
    }
    let mut held = Some(reservation);
    let _ = crate::state::try_with_state(|state| {
      if crate::state::current_generation() == Some(generation)
        && state.shard == shard
        && let Some(credit) = held.take()
      {
        state.store.budget.release(credit);
      }
    });
  }
}

/// Admitted slab sizing and pipeline depth backed by a live [`WriteBudgetGuard`].
struct SlabWritePlan {
  guard: WriteBudgetGuard,
  slab_bytes: usize,
  max_in_flight: usize,
}

impl SlabWritePlan {
  fn into_parts(self) -> (WriteBudgetGuard, usize, usize) {
    (self.guard, self.slab_bytes, self.max_in_flight)
  }
}

/// Streams a Git push's `SectionKind::Payload` (`(identity, len)` in the origin shard's content
/// store) into `open` via multi-MiB [`PreDigestedSlab`]s pre-digested across `BulkPool` helpers
/// (falling back inline when `BulkPool` has 0 helpers or `len <= slab_bytes`, R8; falling back to
/// single-piece `open.part` only when `ShardBudget` cannot admit even one [`PIECE_BYTES`] slab).
pub(super) async fn land_payload_parallel(
  open: &mut SlicedLanding,
  pack: (slates_vcs::ContentId, u64),
) -> Result<(), OwnerError> {
  let (identity, len) = pack;
  if len == 0 {
    open.section(SectionKind::Payload, 0).await?;
    return Ok(());
  }
  let ctx = open.section_predigest(SectionKind::Payload, len).await?;
  let Some(plan) = acquire_write_plan(&ctx, len) else {
    return stream_piecewise_fallback(open, (identity, len)).await;
  };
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

/// Largest power-of-two [`PIECE_BYTES`]-aligned slab length `<= cap` whose [`slab_memory_charge`]
/// fits within `admittable`, or `None` if not even one [`PIECE_BYTES`] slab fits.
fn fit_slab_bytes(cap: usize, admittable: u64) -> Option<usize> {
  let mut size = cap;
  while size >= PIECE_BYTES {
    if let Some(charge) = slab_memory_charge(size)
      && charge <= admittable
    {
      return Some(size);
    }
    size >>= 1;
  }
  None
}

/// Reserves `ShardBudget` room for a derived `(slab_bytes, max_in_flight)` plan bounded by
/// `ctx.slab_cap()`, live `BulkPool` workers, and `state.store.admittable()`.
fn acquire_write_plan(ctx: &PreDigestContext, len: u64) -> Option<SlabWritePlan> {
  let workers = crate::bulk_pool::batch_worker_slots();
  crate::state::with_state(|state| {
    let generation = crate::state::current_generation()?;
    let admittable = state.store.admittable();
    let (slab_bytes, max_in_flight, total_charge) =
      plan_slab_geometry(ctx.slab_cap(), len, workers, admittable)?;
    let reservation = state.store.reserve(total_charge).ok()?;
    Some(SlabWritePlan {
      guard: WriteBudgetGuard {
        reservation: Some(reservation),
        owner: Some((state.shard, generation)),
        _local: PhantomData,
      },
      slab_bytes,
      max_in_flight,
    })
  })
  .flatten()
}

/// Pure R3/R8 slab-size and concurrency sizing: shrinks `slab_bytes` to fit `admittable`, uses a
/// single inline slab when `workers == 0` or `len <= slab_bytes`, and otherwise caps
/// `max_in_flight` by `min(workers, total_slabs, admittable / slab_charge)`.
fn plan_slab_geometry(
  cap: usize,
  len: u64,
  workers: usize,
  admittable: u64,
) -> Option<(usize, usize, u64)> {
  if len == 0 {
    return None;
  }
  let cap_u64 = u64::try_from(cap).ok()?;
  if len <= cap_u64 {
    let single = usize::try_from(len).ok()?;
    let charge = slab_memory_charge(single)?;
    if charge <= admittable {
      return Some((cap, 1, charge));
    }
  }
  let slab_bytes = fit_slab_bytes(cap, admittable)?;
  let slab_u64 = u64::try_from(slab_bytes).ok()?;
  let one_charge = slab_memory_charge(slab_bytes)?;
  let total_slabs = usize::try_from(len.div_ceil(slab_u64)).unwrap_or(usize::MAX);
  let desired = if workers == 0 || total_slabs <= 1 {
    1
  } else {
    workers.min(total_slabs)
  };
  let by_budget = usize::try_from(admittable.checked_div(one_charge)?).unwrap_or(usize::MAX);
  let max_in_flight = desired.min(by_budget).max(1);
  let total_charge = one_charge.checked_mul(u64::try_from(max_in_flight).ok()?)?;
  Some((slab_bytes, max_in_flight, total_charge))
}

/// Computes the byte length of the next slab starting at `at` (strictly `1..=slab_bytes_u64`).
fn next_slab_len(len: u64, at: u64, slab_bytes_u64: u64) -> Result<usize, OwnerError> {
  let remaining = len.saturating_sub(at);
  usize::try_from(remaining.min(slab_bytes_u64)).map_err(|_| OwnerError::Store(StoreError::BadRow))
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

/// Streams slabs inline (`max_in_flight == 1`, R8 fallback) reusing one buffer across slabs.
async fn stream_inline_slabs(
  open: &mut SlicedLanding,
  ctx: PreDigestContext,
  pack: (slates_vcs::ContentId, u64),
  slab_bytes_u64: u64,
  recorded_cap: &mut u64,
) -> Result<(), OwnerError> {
  let len = pack.1;
  let mut at = 0u64;
  let mut buffer = Vec::new();
  while at < len {
    let slab_offset = at;
    let take = next_slab_len(len, at, slab_bytes_u64)?;
    fill_landing_slab(pack, &mut at, take, &mut buffer, recorded_cap)?;
    let slab = ctx
      .digest_slab(slab_offset, buffer)
      .map_err(OwnerError::Store)?;
    buffer = open.part_predigested(slab).await?;
  }
  Ok(())
}

/// Fills `in_flight` up to `max_in_flight` by reading slabs from the origin shard's content store
/// and dispatching [`PreDigestContext::digest_slab`] onto `BulkPool` helpers.
fn enqueue_predigest_jobs(
  ctx: PreDigestContext,
  pack: (slates_vcs::ContentId, u64),
  (slab_bytes_u64, max_in_flight): (u64, usize),
  (at, recorded_cap): (&mut u64, &mut u64),
  (recycled, in_flight): (
    &mut Vec<Vec<u8>>,
    &mut VecDeque<JobHandle<Result<PreDigestedSlab, StoreError>>>,
  ),
) -> Result<(), OwnerError> {
  let len = pack.1;
  while *at < len && in_flight.len() < max_in_flight {
    let slab_offset = *at;
    let take = next_slab_len(len, slab_offset, slab_bytes_u64)?;
    let mut buffer = recycled.pop().unwrap_or_default();
    fill_landing_slab(pack, at, take, &mut buffer, recorded_cap)?;
    in_flight.push_back(crate::bulk_pool::spawn_job(move || {
      ctx.digest_slab(slab_offset, buffer)
    }));
  }
  Ok(())
}

/// Pipelines up to `max_in_flight` slabs across `BulkPool` helpers while overlapping `StoreOwner`
/// writes and recycling returned buffers. `_budget_guard` is bound first so buffers and handles
/// always drop before releasing `ShardBudget` credit.
async fn stream_predigested_slabs(
  open: &mut SlicedLanding,
  ctx: PreDigestContext,
  pack: (slates_vcs::ContentId, u64),
  plan: SlabWritePlan,
) -> Result<(), OwnerError> {
  let (_budget_guard, slab_bytes, max_in_flight) = plan.into_parts();
  let slab_bytes_u64 = u64::try_from(slab_bytes).unwrap_or(u64::MAX);
  let mut recorded_cap = 0u64;
  if max_in_flight <= 1 {
    return stream_inline_slabs(open, ctx, pack, slab_bytes_u64, &mut recorded_cap).await;
  }
  let len = pack.1;
  let mut at = 0u64;
  let mut recycled: Vec<Vec<u8>> = Vec::new();
  let mut in_flight: VecDeque<JobHandle<Result<PreDigestedSlab, StoreError>>> = VecDeque::new();
  while at < len || !in_flight.is_empty() {
    enqueue_predigest_jobs(
      ctx,
      pack,
      (slab_bytes_u64, max_in_flight),
      (&mut at, &mut recorded_cap),
      (&mut recycled, &mut in_flight),
    )?;
    if let Some(job) = in_flight.pop_front() {
      let slab = job
        .join()
        .await
        .ok_or(OwnerError::Gone)?
        .map_err(OwnerError::Store)?;
      let returned = open.part_predigested(slab).await?;
      if recycled.len() < max_in_flight {
        recycled.push(returned);
      }
    }
  }
  Ok(())
}

/// Tight-budget fallback when `ShardBudget` cannot admit even one [`PIECE_BYTES`] reservation:
/// streams one reused [`PIECE_BYTES`] buffer via [`SlicedLanding::part`] on the open section.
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

#[cfg(test)]
mod tests {
  use super::*;
  use slates_store::digest::predigest_slab_cap;

  /// Do: size slab geometry across zero-worker, single-slab, multi-slab, and tight-budget inputs.
  /// Expect: R8 inline (`max_in_flight == 1`) when `workers == 0` or `len <= cap`, bounded
  /// parallel `max_in_flight <= min(workers, total_slabs, admittable / charge)`, shrinking
  /// `slab_bytes` cleanly to power-of-two `PIECE_BYTES` multiples under tight budget, and `None`
  /// when not even one `PIECE_BYTES` slab fits.
  #[test]
  fn slab_geometry_obeys_workers_payload_size_and_budget() {
    let cap = predigest_slab_cap().get();
    let cap_u64 = u64::try_from(cap).unwrap();
    let plenty = cap_u64 * 64;

    // Single-slab payload uses 1 inline slab regardless of worker count.
    let (slab, inflight, charge) = plan_slab_geometry(cap, 12_345, 16, plenty).unwrap();
    assert_eq!(slab, cap);
    assert_eq!(inflight, 1);
    assert!(charge >= 12_345 && charge < cap_u64);

    // Zero workers (R8 fallback) keeps max_in_flight == 1 even on multi-slab payloads.
    let (slab, inflight, _) = plan_slab_geometry(cap, cap_u64 * 5, 0, plenty).unwrap();
    assert_eq!(slab, cap);
    assert_eq!(inflight, 1);

    // Parallel workers cap at min(workers, total_slabs).
    let (slab, inflight, _) = plan_slab_geometry(cap, cap_u64 * 3 + 17, 13, plenty).unwrap();
    assert_eq!(slab, cap);
    assert_eq!(inflight, 4);

    let (slab, inflight, _) = plan_slab_geometry(cap, cap_u64 * 20, 8, plenty).unwrap();
    assert_eq!(slab, cap);
    assert_eq!(inflight, 8);

    // Tight budget shrinks slab_bytes down to a power-of-two PIECE_BYTES multiple.
    let tight = u64::try_from(PIECE_BYTES * 3).unwrap();
    let (slab, inflight, charge) = plan_slab_geometry(cap, cap_u64 * 4, 8, tight).unwrap();
    assert!(slab >= PIECE_BYTES && slab.is_power_of_two());
    assert!(charge <= tight);
    assert!(inflight >= 1);

    // Below one PIECE_BYTES slab returns None so caller falls back cleanly to piecewise `part`.
    assert!(plan_slab_geometry(cap, cap_u64 * 2, 8, 1024).is_none());
  }
}
