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
//! socket/connection, [`record_owned_slab`] moves dense owned `Vec<u8>` slabs (`len >=
//! BULK_ZERO_COPY_FLOOR` and `capacity <= len + slab_slack_bytes(len)`) directly into
//! [`BulkRecorder::push_slab`] with zero byte copies (shrinking oversized or final large slabs
//! before pushing so permanent cached RSS stays within `~1.0x–1.15x` of payload length), falling
//! back to [`BulkRecorder::extend`] and returning the buffer to the caller's scratch for tiny
//! framing headers/tails or contended partial turns.

use core::future::Future;
use core::pin::Pin;

use slates_hg::render::StoredPlace;
use slates_store::owner::StoreHandle;

use super::super::hg_cache::{BulkRecorder, slab_slack_bytes};
use crate::vcs_store::parallel_read::{ParallelReadError, VerifiedBatch};

/// Derived: minimum owned reply slab payload length (`slates_store::store::PIECE_BYTES` =
/// `64 KiB`, one store log I/O piece) eligible for zero-copy [`BulkRecorder::push_slab`] handoff:
/// coalesces tiny framing headers (`20–110 B`) and contended sub-piece turns into `slab_cap` slabs
/// via [`BulkRecorder::extend`] instead of fragmenting warm `BulkLease` serving into small slabs
/// (R3, W13.2-B).
pub(crate) const BULK_ZERO_COPY_FLOOR: usize = slates_store::store::PIECE_BYTES;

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

/// Whether an owned framed reply `slab` is large enough (`>= BULK_ZERO_COPY_FLOOR`) and tightly
/// packed (`capacity <= len + slab_slack_bytes(len)`) to move zero-copy directly into
/// [`BulkRecorder::push_slab`] without shrinking or copying (R3, W13.2-B).
pub(crate) fn should_push_zero_copy_slab(slab: &Vec<u8>) -> bool {
  slab.len() >= BULK_ZERO_COPY_FLOOR
    && slab.capacity() <= slab.len().saturating_add(slab_slack_bytes(slab.len()))
}

/// Whether a large (`>= BULK_ZERO_COPY_FLOOR`) slab carrying excess capacity should be shrunk in
/// place and moved into [`BulkRecorder::push_slab`] rather than copied via `extend`: true at EOF
/// (`done`, where no future turn needs `scratch`) or when `slab` already outgrew the reusable
/// `[target_cap, target_cap + slack]` window (including `target_cap == 0` on `ParallelZlibStream`).
fn should_shrink_and_push(slab: &Vec<u8>, target_cap: usize, done: bool) -> bool {
  if slab.len() < BULK_ZERO_COPY_FLOOR {
    return false;
  }
  done
    || target_cap == 0
    || slab.capacity() > target_cap.saturating_add(slab_slack_bytes(target_cap))
}

/// Acquires an owned turn framing buffer from `scratch`: when `recording_target` is `Some(target)`,
/// reuses `scratch` whenever its capacity lies within `[target, target + slab_slack_bytes(target)]`
/// (zero allocations) and otherwise drops any mismatched/oversized `scratch` and reserves exact
/// `target` bytes via `try_reserve_exact` (`0` for `ParallelZlibStream`, which calls
/// `try_reserve_exact(total_compressed)` directly; R3). When `recording_target` is `None`, reuses
/// `scratch` unconditionally with zero allocation.
pub(crate) fn take_stream_slab(scratch: &mut Vec<u8>, recording_target: Option<usize>) -> Vec<u8> {
  let Some(target) = recording_target else {
    let mut slab = core::mem::take(scratch);
    slab.clear();
    return slab;
  };
  let max_reusable = target.saturating_add(slab_slack_bytes(target));
  if (target..=max_reusable).contains(&scratch.capacity()) {
    let mut owned = core::mem::take(scratch);
    owned.clear();
    return owned;
  }
  *scratch = Vec::new();
  let mut slab = Vec::new();
  if target > 0 {
    let _ = slab.try_reserve_exact(target);
  }
  slab
}

/// Restores `leftover` into `scratch` whenever `leftover` holds at least as much reusable capacity
/// as `scratch` (avoiding overwriting an untouched larger keep-alive buffer left in `scratch`).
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

/// Pushes an owned `slab` into `active`, completing or restoring `recorder` on success.
fn push_owned_slab(
  recorder: &mut Option<BulkRecorder>,
  mut active: BulkRecorder,
  slab: Vec<u8>,
  done: bool,
) {
  if active.push_slab(slab) {
    finish_or_restore(recorder, active, done);
  }
}

/// Records an owned emitted reply `slab` into `recorder`, moving dense large slabs zero-copy via
/// [`BulkRecorder::push_slab`], shrinking final or oversized large slabs before pushing so cached
/// RSS stays tight, and falling back to [`BulkRecorder::extend`] (without `reserve_hint`, so Turn
/// 1's tiny `20–110 B` header never pre-allocates a `1 MiB` `slabs[0]`) for tiny framing tails or
/// reusable partial turns. Returns `Some(slab)` whenever the caller retains ownership of `slab`
/// for scratch reuse, or `None` when `slab` was moved into `recorder`.
pub(crate) fn record_owned_slab(
  recorder: &mut Option<BulkRecorder>,
  target_cap: usize,
  mut slab: Vec<u8>,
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
    push_owned_slab(recorder, active, slab, done);
    return None;
  }
  if should_shrink_and_push(&slab, target_cap, done) {
    slab.shrink_to_fit();
    push_owned_slab(recorder, active, slab, done);
    return None;
  }
  if active.extend(&slab) {
    finish_or_restore(recorder, active, done);
  }
  Some(slab)
}
