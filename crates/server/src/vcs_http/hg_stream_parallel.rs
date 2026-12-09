//! Active overlapped parallel prefetch handle and zero-copy bulk-cache slab handoff for
//! Mercurial HTTP streams (§4.17.1, §4.17.3, R2, R3, R4, R8, W13.2-B).
//!
//! **Active prefetch overlap.** [`ChunkPrefetch::Parallel`] holds a boxed `!Send` future driving
//! [`crate::vcs_store::parallel_read::execute_verified_plan`] that is polled once immediately upon
//! launch (`ServedViews::begin_chunks_prefetch`) so `ShardBudgetGuard` reserves,
//! `BatchCancelHandle` arms, and `BulkPool::run_batch` dispatches all extent verification buckets
//! to helper OS threads BEFORE `Streamed::step`, `decode_batch_parallel`, `ParallelZlibStream`,
//! and TCP socket writes execute. Dropping [`ChunkPrefetch`] at any point (normal EOF, error, or
//! `ClientGone`) synchronously cancels in-flight helpers via `InFlightBatchGuard::drop` while
//! deferring `ShardBudget` credit release until every helper drops.
//!
//! **Zero-copy bulk recording.** After `HgExchange::reply_into` emits a framed reply slab to the
//! socket/connection, [`record_owned_slab`] moves dense owned `Vec<u8>` slabs (`len >= MAX_LINE`
//! and `capacity <= len * BULK_GROWTH_FACTOR`) directly into [`BulkRecorder::push_slab`] with zero
//! byte copies, falling back to [`BulkRecorder::extend`] and returning the buffer to the caller's
//! scratch for tiny framing tails or sparse partial turns.

use core::future::Future;
use core::pin::Pin;

use slates_hg::render::StoredPlace;
use slates_store::owner::StoreHandle;

use super::super::hg_cache::{BULK_GROWTH_FACTOR, BulkRecorder};
use crate::vcs_store::parallel_read::{ParallelReadError, VerifiedBatch};

/// Boxed `!Send` future executing a pre-planned `VerifiedReadPlan` across `BulkPool` helpers
/// while keeping its `ShardBudgetGuard` and `InFlightBatchGuard` live until completion or
/// cancellation-safe drop.
pub(crate) type ParallelChunksFuture =
  Pin<Box<dyn Future<Output = Result<VerifiedBatch, ParallelReadError>>>>;

/// Execution state of an active parallel [`ChunkPrefetch`].
pub(crate) enum ParallelPrefetchState {
  /// Polled at least once on the shard task so `BulkPool` helpers are already executing extent
  /// reads and keyed BLAKE3 verification in parallel.
  InFlight(ParallelChunksFuture),
  /// Completed during launch or non-blocking progress polling; keeps `VerifiedBatch` (and its
  /// live `ShardBudgetGuard`) intact until consumed or dropped.
  Ready(Result<VerifiedBatch, ParallelReadError>),
}

/// 1-deep in-flight flat chunk prefetch owned by `HgExchange`, strictly bounded to `<= 1 x
/// turn_room` and cancellation-safe on drop (`ClientGone`).
pub(crate) enum ChunkPrefetch {
  /// Actively executing or ready parallel verified extent batch over `BulkPool`
  /// (`parallel_read::execute_verified_plan`), retaining `disk` and `cap` strictly for clean
  /// `OverBudget` fallback if flattening ever meets tight budget.
  Parallel {
    places: Vec<StoredPlace>,
    state: ParallelPrefetchState,
    disk: StoreHandle,
    cap: u64,
    asked_at: u64,
    step_bytes: u64,
  },
  /// Pre-resolved flat chunk batch (for in-process mock/test `HgStores` implementations).
  #[cfg(test)]
  Ready {
    places: Vec<StoredPlace>,
    chunks: slates_hg::render::FlatChunks,
  },
}

impl ChunkPrefetch {
  /// Places requested by this in-flight prefetch.
  pub(crate) fn places(&self) -> &[StoredPlace] {
    match self {
      Self::Parallel { places, .. } => places.as_slice(),
      #[cfg(test)]
      Self::Ready { places, .. } => places.as_slice(),
    }
  }

  /// Advances an in-flight parallel prefetch non-blockingly by one poll on the shard task context,
  /// feeding any newly free `BulkPool` helpers or transitioning completed work to
  /// [`ParallelPrefetchState::Ready`] (releasing its `BatchCancelHandle` early).
  pub(crate) async fn poll_progress(&mut self) {
    let state = match self {
      Self::Parallel { state, .. } => state,
      #[cfg(test)]
      Self::Ready { .. } => return,
    };
    let ParallelPrefetchState::InFlight(future) = state else {
      return;
    };
    let ready = core::future::poll_fn(|cx| {
      core::task::Poll::Ready(match future.as_mut().poll(cx) {
        core::task::Poll::Pending => None,
        core::task::Poll::Ready(outcome) => Some(outcome),
      })
    })
    .await;
    if let Some(outcome) = ready {
      *state = ParallelPrefetchState::Ready(outcome);
    }
  }
}

/// Whether an owned framed reply `slab` should move zero-copy into [`BulkRecorder::push_slab`]
/// instead of appending into the trailing slab: requires at least one RFC 9112 §3 HTTP line frame
/// (`slates_http::MAX_LINE`, avoiding slab-directory bloat on tiny tails) and allocation density
/// within CLRS geometric growth (`capacity <= len * BULK_GROWTH_FACTOR`, preventing sparse
/// over-provisioned buffers from consuming unshrinkable cache capacity; R3).
pub(crate) fn should_push_zero_copy_slab(slab: &Vec<u8>) -> bool {
  slab.len() >= slates_http::MAX_LINE
    && slab.capacity() <= slab.len().saturating_mul(BULK_GROWTH_FACTOR)
}

/// Acquires an owned turn framing buffer from `scratch`: when `recording` is true, guarantees the
/// initial capacity is at most [`slates_http::MAX_LINE`] (either taking a small/empty `scratch`
/// or opening a fresh `MAX_LINE`-reserved `Vec`) so geometric `Vec` growth satisfies
/// `capacity <= len * BULK_GROWTH_FACTOR` for every turn producing `>= MAX_LINE` bytes regardless
/// of `request_room` or keep-alive `scratch` history (R3). When `recording` is false, reuses
/// `scratch` unconditionally with zero allocation.
pub(crate) fn take_stream_slab(scratch: &mut Vec<u8>, recording: bool) -> Vec<u8> {
  if !recording {
    let mut slab = core::mem::take(scratch);
    slab.clear();
    return slab;
  }
  let mut slab = if scratch.capacity() <= slates_http::MAX_LINE {
    let mut owned = core::mem::take(scratch);
    owned.clear();
    owned
  } else {
    Vec::new()
  };
  if slab.capacity() == 0 {
    let _ = slab.try_reserve_exact(slates_http::MAX_LINE);
  }
  slab
}

/// Restores `leftover` into `scratch` whenever `leftover` holds strictly more reusable capacity
/// (avoiding overwriting an untouched larger keep-alive buffer left in `scratch`).
pub(crate) fn restore_stream_slab(scratch: &mut Vec<u8>, mut leftover: Vec<u8>) {
  if leftover.capacity() >= scratch.capacity() {
    leftover.clear();
    *scratch = leftover;
  }
}

/// Completes `active` when `done` holds, or restores it into `recorder` for the next turn.
fn finish_or_restore(recorder: &mut Option<BulkRecorder>, active: BulkRecorder, done: bool) {
  if done {
    let _cached = active.finish();
  } else {
    *recorder = Some(active);
  }
}

/// Records an owned emitted reply `slab` into `recorder`, moving dense large slabs zero-copy via
/// [`BulkRecorder::push_slab`] and falling back to [`BulkRecorder::extend`] for tiny framing
/// tails or sparse partial turns. Returns `Some(slab)` whenever the caller retains ownership of
/// `slab` for scratch reuse, or `None` when `slab` was moved into `recorder`.
pub(crate) fn record_owned_slab(
  recorder: &mut Option<BulkRecorder>,
  byte_hint: Option<u64>,
  slab: Vec<u8>,
  done: bool,
) -> Option<Vec<u8>> {
  let Some(mut active) = recorder.take() else {
    return Some(slab);
  };
  if slab.is_empty() {
    finish_or_restore(recorder, active, done);
    return Some(slab);
  }
  if should_push_zero_copy_slab(&slab) {
    if active.push_slab(slab) {
      finish_or_restore(recorder, active, done);
    }
    return None;
  }
  if let Some(hint) = byte_hint
    && let Ok(hint_bytes) = usize::try_from(hint)
  {
    active.reserve_hint(hint_bytes);
  }
  if active.extend(&slab) {
    finish_or_restore(recorder, active, done);
  }
  Some(slab)
}
