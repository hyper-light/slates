//! `BulkPool` parallel verified extent read coordinator over `slates-store` (§4.17.1, Wave-13
//! Card 1).
//!
//! **Why this exists.** Every cold Git pack window (`read_through.rs`), Mercurial
//! `places_bytes_flat` batch, and Subversion `disk.texts` span previously serialized `pread` and
//! single-core per-64 KiB keyed BLAKE3 hashing on the single `StoreOwner` OS thread (`~38 ms` for
//! 153 MiB, plus `~38 ms` for Git's second single-core plain BLAKE3 pass).
//!
//! **How it works.**
//! 1. Calls [`StoreHandle::plan_verified_spans`] (or [`StoreHandle::plan_payload_span`]) once on
//!    `StoreOwner` (`< 0.25 ms`, zero payload disk reads or hashing) to obtain an immutable
//!    [`VerifiedReadPlan`] plus an API-enforced read-only [`ImmutableLogReader`] (R1, R2, zero
//!    `unsafe`).
//! 2. Acquires bounded daemon-wide transient cloned-FD permits (`derived_parallel_fd_budget`,
//!    degrading smoothly down to 1 FD = `base_reader` under heavy concurrency, zero `EMFILE`) and
//!    partitions extents into contiguous byte-balanced worker buckets — each bucket allocates ONE
//!    contiguous output buffer (`<= worker_count` allocations instead of per-extent `mmap`/`munmap`
//!    churn under macOS `vm_map`).
//! 3. Computes worst-case peak RAM (`retained_bytes + exact_worker_scratch + digest_bytes`) and
//!    reserves it from [`ParallelReadBudget`] (`ShardBudget` with cancellation-safe settled-helper
//!    release deferral, or explicit caller cap) **before** cloning extra FDs or allocating slabs.
//! 4. Executes [`read_and_verify_extent`] concurrently across all parked `BulkPool` helpers via
//!    [`crate::bulk_pool::run_batch`] with cooperative generational cancel checks before every
//!    allocation and `pread`, automatically degrading to A-783 paced inline execution when
//!    `workers == 0` or TLS is absent (R8 single unified path), and returns a `!Send`
//!    [`VerifiedBatch`] carrying its live `ShardBudget` guard until dropped.

use core::cell::{Cell, RefCell};
use core::fmt;
use core::ops::{Deref, Range};
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::thread::ThreadId;

use slates_machine::{Derived, derived};
use slates_mem::budget::Reservation;
use slates_store::owner::{OwnerError, StoreHandle};
use slates_store::staging::Identity;
use slates_store::store::{PIECE_BYTES, StoreError};
use slates_store::texts::{FlatChunks, Place};
use slates_store::verify::{
  ExtentCopy, ImmutableLogReader, InlineSpan, VerifiedExtent, VerifiedReadPlan,
  read_and_verify_extent, validate_plain_window,
};

/// Cache-line-padded `u64` atomic counter (`#[repr(align(128))]`, `AGENTS.md` §3) updated at most
/// once per parallel read batch (never per block or per item).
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

/// Cache-line-padded `usize` atomic counter (`#[repr(align(128))]`, `AGENTS.md` §3) used for
/// daemon-wide FD permit accounting and cancel-slot cursor rotation.
#[repr(align(128))]
pub(crate) struct PaddedAtomicUsize(AtomicUsize);

impl PaddedAtomicUsize {
  /// Constructs a zero-initialized cache-line-padded atomic `usize`.
  pub(crate) const fn new() -> Self {
    Self(AtomicUsize::new(0))
  }
}

impl Deref for PaddedAtomicUsize {
  type Target = AtomicUsize;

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
/// Non-vacuity counter: helper tasks that observed mid-await cancellation and aborted early before
/// reading remaining extents.
pub(crate) static STORE_PARALLEL_CANCELLED_ABORTS: PaddedAtomicU64 = PaddedAtomicU64::new();
/// Non-vacuity counter: `read_keyed_payload` calls that fell back piecewise via `StoreHandle::piece`
/// after meeting `OverBudget` admission refusal or `StoreError::Sizing`.
pub(crate) static STORE_PARALLEL_BUDGET_FALLBACKS: PaddedAtomicU64 = PaddedAtomicU64::new();
/// Non-vacuity counter: peak simultaneously held transient cloned `LOG_FILE` FD permits.
pub(crate) static STORE_PARALLEL_CLONED_FDS_PEAK: PaddedAtomicUsize = PaddedAtomicUsize::new();

/// Daemon-wide count of active transient cloned `LOG_FILE` descriptors held across all concurrent
/// `parallel_read` batches (strictly bounded by [`derived_parallel_fd_budget`]).
static ACTIVE_CLONED_FDS: PaddedAtomicUsize = PaddedAtomicUsize::new();

#[cfg(test)]
std::thread_local! {
  /// Test-only per-thread mirror of verified extent bytes updated beside
  /// [`STORE_PARALLEL_EXTENT_BYTES`] so wrong-length zero-IO tests are immune to concurrent
  /// `keyed_bytes` reads on other test threads.
  static THREAD_EXTENT_BYTES: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
  /// Test-only per-thread mirror of piecewise budget fallbacks updated beside
  /// [`STORE_PARALLEL_BUDGET_FALLBACKS`].
  static THREAD_BUDGET_FALLBACKS: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
  /// Test-only per-thread override for the FD permit counter consulted by [`FdPermitBatch`],
  /// isolating ceiling and zero-leak tests from concurrent `keyed_bytes` traffic on other threads
  /// while leaving production builds zero-overhead (`&ACTIVE_CLONED_FDS`).
  static TEST_ACTIVE_CLONED_FDS: core::cell::Cell<Option<&'static PaddedAtomicUsize>> =
    const { core::cell::Cell::new(None) };
}

/// Returns the active transient cloned-FD permit counter: always the process-global
/// [`ACTIVE_CLONED_FDS`] in production (zero overhead), or a per-test isolated counter when
/// installed on a test shard thread.
#[inline]
fn active_cloned_fds_counter() -> &'static PaddedAtomicUsize {
  #[cfg(test)]
  {
    TEST_ACTIVE_CLONED_FDS
      .try_with(core::cell::Cell::get)
      .ok()
      .flatten()
      .unwrap_or(&ACTIVE_CLONED_FDS)
  }
  #[cfg(not(test))]
  {
    &ACTIVE_CLONED_FDS
  }
}

/// Records one piecewise fallback from `read_keyed_payload` into the global (and test-local)
/// non-vacuity counter.
#[inline]
fn record_budget_fallback() {
  STORE_PARALLEL_BUDGET_FALLBACKS.fetch_add(1, Ordering::Relaxed);
  #[cfg(test)]
  let _ = THREAD_BUDGET_FALLBACKS.try_with(|cell| cell.set(cell.get().saturating_add(1)));
}

/// Shape: upper bound on concurrent live or draining cancelled `parallel_read` batches in one
/// process (4,096 slots x 128 B = 512 KiB static BSS, untouched pages unmapped; matching
/// `crate::bulk_pool::MAX_POOL_SLOTS`).
const MAX_CANCEL_SLOTS: usize = 4096;

/// Format: bit shift placing a cancel slot's 32-bit generation in the upper half of its packed
/// `AtomicU64` coordination word (even = free, odd = live).
const CANCEL_GEN_SHIFT: u32 = 32;

/// Format: bit 31 of a cancel slot's word; set when the awaiting batch future drops mid-flight so
/// active helpers abort before their next allocation or `pread`.
const CANCELLED_BIT: u64 = 1_u64 << 31;

/// Format: bit 30 of a cancel slot's word; set when a cancelled batch holds no `ShardBudget`
/// reservation (or during shard thread teardown) so the last exiting helper frees the slot.
const ORPHANED_BIT: u64 = 1_u64 << 30;

/// Format: low 30 bits of a cancel slot's word counting live [`HelperCancelGuard`] handles.
const IN_FLIGHT_MASK: u64 = ORPHANED_BIT - 1;

/// Format: highest even generation claimable from the 32-bit generation field.
const MAX_EVEN_CANCEL_GEN: u64 = 0xFFFF_FFFE;

/// Per-batch generational cancellation and in-flight helper tracker on its own 128-byte cache line
/// (`AGENTS.md` §3; zero `Arc`, zero `Mutex`, zero `unsafe`).
#[repr(align(128))]
struct BatchCancelSlot {
  /// Packed `(generation << 32) | CANCELLED_BIT | ORPHANED_BIT | in_flight_helpers`.
  word: AtomicU64,
}

impl BatchCancelSlot {
  const fn new() -> Self {
    Self {
      word: AtomicU64::new(0),
    }
  }
}

/// Process-wide table of cache-line-aligned generational cancel/in-flight slots for active
/// `parallel_read` batches (R2: generational handles instead of `Arc`).
static CANCEL_SLOTS: [BatchCancelSlot; MAX_CANCEL_SLOTS] =
  [const { BatchCancelSlot::new() }; MAX_CANCEL_SLOTS];

/// Rotating starting slot hint for O(1) uncontended [`BatchCancelHandle::claim`].
static NEXT_CANCEL_SLOT: PaddedAtomicUsize = PaddedAtomicUsize::new();

/// Derived daemon-wide ceiling on transient cloned `LOG_FILE` descriptors held simultaneously
/// across all concurrent `parallel_read` batches: `workers * INBOX_SLOTS` (e.g. `26` on a
/// 13-helper M5 Max), preventing `EMFILE` under macOS default `RLIMIT_NOFILE = 256` (R3).
pub(crate) fn derived_parallel_fd_budget(workers: usize) -> Derived<usize> {
  derived!(
    workers.saturating_mul(crate::bulk_pool::INBOX_SLOTS),
    "workers * bulk_pool::INBOX_SLOTS (bounded daemon-wide transient cloned LOG_FILE descriptors)",
    ["bulk_pool::worker_count", "bulk_pool::INBOX_SLOTS"]
  )
}

/// RAII permit for one transient cloned `LOG_FILE` descriptor; releases its permit strictly after
/// the sibling `ImmutableLogReader` closes its OS descriptor on drop.
pub(crate) struct FdPermit {
  counter: &'static PaddedAtomicUsize,
}

impl Drop for FdPermit {
  fn drop(&mut self) {
    self.counter.fetch_sub(1, Ordering::Release);
  }
}

/// RAII reservation of `0..=desired` transient cloned-FD permits claimed atomically against
/// [`derived_parallel_fd_budget`]; any unconsumed permits are returned immediately on drop.
pub(crate) struct FdPermitBatch {
  counter: &'static PaddedAtomicUsize,
  remaining: usize,
}

impl FdPermitBatch {
  /// Atomically reserves up to `desired` cloned-FD permits without exceeding `ceiling`.
  pub(crate) fn try_acquire_up_to(desired: usize, ceiling: usize) -> Self {
    Self::try_acquire_on(active_cloned_fds_counter(), desired, ceiling)
  }

  /// Atomically reserves up to `desired` cloned-FD permits on `counter` without exceeding `ceiling`.
  fn try_acquire_on(counter: &'static PaddedAtomicUsize, desired: usize, ceiling: usize) -> Self {
    if desired == 0 || ceiling == 0 {
      return Self {
        counter,
        remaining: 0,
      };
    }
    let mut granted = 0usize;
    let outcome = counter.fetch_update(Ordering::AcqRel, Ordering::Acquire, |current| {
      let avail = ceiling.saturating_sub(current);
      let take = desired.min(avail);
      if take == 0 {
        return None;
      }
      granted = take;
      current.checked_add(take)
    });
    match outcome {
      Ok(prev) => {
        let now = prev.saturating_add(granted);
        STORE_PARALLEL_CLONED_FDS_PEAK.fetch_max(now, Ordering::Relaxed);
        Self {
          counter,
          remaining: granted,
        }
      }
      Err(_) => Self {
        counter,
        remaining: 0,
      },
    }
  }

  /// Number of cloned-FD permits currently held in this batch.
  pub(crate) fn count(&self) -> usize {
    self.remaining
  }

  /// Transfers ownership of one cloned-FD permit into an [`ExtentTask`].
  pub(crate) fn take_one(&mut self) -> Option<FdPermit> {
    let next = self.remaining.checked_sub(1)?;
    self.remaining = next;
    Some(FdPermit {
      counter: self.counter,
    })
  }
}

impl Drop for FdPermitBatch {
  fn drop(&mut self) {
    if self.remaining > 0 {
      self.counter.fetch_sub(self.remaining, Ordering::Release);
      self.remaining = 0;
    }
  }
}

/// Helper-owned generational cancel token moved into one offloaded `BulkPool` task.
///
/// Checking [`Self::is_cancelled`] before every allocation, `pread`, or digest chunk lets helpers
/// abort immediately when the awaiting shard task cancels. Dropping decrements `in_flight`
/// (`AcqRel`) strictly after the helper's buffers and descriptors have dropped (keep this field
/// LAST in both task input and output structs), freeing the slot directly when `ORPHANED_BIT` is
/// set.
pub(crate) struct HelperCancelGuard {
  index: u16,
  generation: u64,
}

impl HelperCancelGuard {
  /// Returns `true` if the coordinator cancelled this batch.
  pub(crate) fn is_cancelled(&self) -> bool {
    CANCEL_SLOTS
      .get(usize::from(self.index))
      .is_none_or(|slot| {
        let word = slot.word.load(Ordering::Acquire);
        (word >> CANCEL_GEN_SHIFT) != self.generation || (word & CANCELLED_BIT) != 0
      })
  }
}

impl Drop for HelperCancelGuard {
  fn drop(&mut self) {
    let Some(slot) = CANCEL_SLOTS.get(usize::from(self.index)) else {
      return;
    };
    let _ = slot
      .word
      .fetch_update(Ordering::AcqRel, Ordering::Acquire, |word| {
        if (word >> CANCEL_GEN_SHIFT) != self.generation {
          return None;
        }
        let next_count = (word & IN_FLIGHT_MASK).checked_sub(1)?;
        if next_count == 0 && (word & ORPHANED_BIT) != 0 {
          let next_gen = self.generation.saturating_add(1);
          Some(next_gen << CANCEL_GEN_SHIFT)
        } else {
          Some((word & !IN_FLIGHT_MASK) | next_count)
        }
      });
  }
}

/// Coordinator-owned generational handle for one active or draining cancelled batch.
///
/// Tracks whether the slot is still `armed` and implements RAII `Drop` calling
/// [`Self::cancel_and_orphan`] so no early `?` error path can ever permanently strand a slot in
/// `(odd_live_gen << 32) | 0`.
pub(crate) struct BatchCancelHandle {
  index: u16,
  generation: u64,
  armed: bool,
}

impl BatchCancelHandle {
  /// Claims one free cancel slot initialized with `in_flight == 0` for streaming pipelines that
  /// mint [`HelperCancelGuard`] tokens dynamically via [`Self::spawn_guard`].
  pub(crate) fn new() -> Result<Self, ParallelReadError> {
    if let Some(handle) = Self::try_claim_raw(0) {
      return Ok(handle);
    }
    reclaim_settled_cancellations();
    Self::try_claim_raw(0)
      .ok_or_else(|| StoreError::Sizing("parallel read cancel slots exhausted").into())
  }

  /// Claims one free cancel slot initialized with `in_flight == task_count` and returns exact
  /// matching [`HelperCancelGuard`] tokens so every guard drop balances the count by construction.
  pub(crate) fn claim(
    task_count: usize,
  ) -> Result<(Self, Vec<HelperCancelGuard>), ParallelReadError> {
    let count_u64 = u64::try_from(task_count).map_err(|_| StoreError::BadRow)?;
    if count_u64 == 0 || count_u64 > IN_FLIGHT_MASK {
      return Err(StoreError::BadRow.into());
    }
    let Some(handle) = Self::try_claim_raw(count_u64) else {
      reclaim_settled_cancellations();
      let Some(retried) = Self::try_claim_raw(count_u64) else {
        return Err(StoreError::Sizing("parallel read cancel slots exhausted").into());
      };
      return Self::build_guards(retried, task_count);
    };
    Self::build_guards(handle, task_count)
  }

  /// Dynamically mints one [`HelperCancelGuard`] bound to this live, uncancelled batch slot,
  /// returning `None` if already cancelled, orphaned, disarmed, or at the in-flight count ceiling.
  pub(crate) fn spawn_guard(&self) -> Option<HelperCancelGuard> {
    if !self.armed {
      return None;
    }
    let slot = CANCEL_SLOTS.get(usize::from(self.index))?;
    slot
      .word
      .fetch_update(Ordering::AcqRel, Ordering::Acquire, |word| {
        if (word >> CANCEL_GEN_SHIFT) != self.generation
          || (word & (CANCELLED_BIT | ORPHANED_BIT)) != 0
        {
          return None;
        }
        let next_count = (word & IN_FLIGHT_MASK).checked_add(1)?;
        if next_count > IN_FLIGHT_MASK {
          return None;
        }
        Some((word & !IN_FLIGHT_MASK) | next_count)
      })
      .ok()?;
    Some(HelperCancelGuard {
      index: self.index,
      generation: self.generation,
    })
  }

  /// Attempts one lock-free sweep over [`CANCEL_SLOTS`] starting at [`NEXT_CANCEL_SLOT`].
  fn try_claim_raw(count_u64: u64) -> Option<Self> {
    let start = NEXT_CANCEL_SLOT
      .fetch_add(1, Ordering::Relaxed)
      .checked_rem(MAX_CANCEL_SLOTS)
      .unwrap_or(0);
    for offset in 0..MAX_CANCEL_SLOTS {
      let idx = start
        .saturating_add(offset)
        .checked_rem(MAX_CANCEL_SLOTS)
        .unwrap_or(0);
      let Some(slot_idx) = u16::try_from(idx).ok() else {
        continue;
      };
      let Some(slot) = CANCEL_SLOTS.get(idx) else {
        continue;
      };
      let current = slot.word.load(Ordering::Acquire);
      let generation = current >> CANCEL_GEN_SHIFT;
      if (generation & 1) != 0 || generation >= MAX_EVEN_CANCEL_GEN {
        continue;
      }
      let live_gen = generation.saturating_add(1);
      let desired = (live_gen << CANCEL_GEN_SHIFT) | count_u64;
      if slot
        .word
        .compare_exchange(current, desired, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
      {
        return Some(Self {
          index: slot_idx,
          generation: live_gen,
          armed: true,
        });
      }
    }
    None
  }

  /// Builds `task_count` matching [`HelperCancelGuard`] handles for a freshly claimed slot.
  fn build_guards(
    mut handle: Self,
    task_count: usize,
  ) -> Result<(Self, Vec<HelperCancelGuard>), ParallelReadError> {
    let mut guards = Vec::new();
    if guards.try_reserve_exact(task_count).is_err() {
      handle.force_release_unused();
      return Err(StoreError::Sizing("parallel read cancel guards past memory").into());
    }
    for _ in 0..task_count {
      guards.push(HelperCancelGuard {
        index: handle.index,
        generation: handle.generation,
      });
    }
    Ok((handle, guards))
  }

  /// Releases a freshly claimed slot before any [`HelperCancelGuard`] was constructed.
  fn force_release_unused(&mut self) {
    if !self.armed {
      return;
    }
    self.armed = false;
    if let Some(slot) = CANCEL_SLOTS.get(usize::from(self.index)) {
      let next_gen = self.generation.saturating_add(1);
      slot
        .word
        .store(next_gen << CANCEL_GEN_SHIFT, Ordering::Release);
    }
  }

  /// Marks this batch cancelled so helpers abort before their next allocation, `pread`, or chunk.
  pub(crate) fn mark_cancelled(&self) {
    if !self.armed {
      return;
    }
    let Some(slot) = CANCEL_SLOTS.get(usize::from(self.index)) else {
      return;
    };
    let _ = slot
      .word
      .fetch_update(Ordering::AcqRel, Ordering::Acquire, |word| {
        if (word >> CANCEL_GEN_SHIFT) != self.generation {
          return None;
        }
        Some(word | CANCELLED_BIT)
      });
  }

  /// Transitions the slot back to free (`live_gen + 1`) iff all helpers have dropped
  /// (`in_flight == 0`), synchronizing-with every helper's drop before returning `true`.
  pub(crate) fn try_release_if_settled(&mut self) -> bool {
    if !self.armed {
      return true;
    }
    let Some(slot) = CANCEL_SLOTS.get(usize::from(self.index)) else {
      self.armed = false;
      return true;
    };
    let released = slot
      .word
      .fetch_update(Ordering::AcqRel, Ordering::Acquire, |word| {
        if (word >> CANCEL_GEN_SHIFT) != self.generation || (word & IN_FLIGHT_MASK) != 0 {
          return None;
        }
        let next_gen = self.generation.saturating_add(1);
        Some(next_gen << CANCEL_GEN_SHIFT)
      })
      .is_ok();
    if released {
      self.armed = false;
    }
    released
  }

  /// Marks cancelled + orphaned; frees the slot immediately if `in_flight == 0`, otherwise hands
  /// slot reclamation to the last exiting helper.
  pub(crate) fn cancel_and_orphan(&mut self) {
    if !self.armed {
      return;
    }
    self.armed = false;
    let Some(slot) = CANCEL_SLOTS.get(usize::from(self.index)) else {
      return;
    };
    let _ = slot
      .word
      .fetch_update(Ordering::AcqRel, Ordering::Acquire, |word| {
        if (word >> CANCEL_GEN_SHIFT) != self.generation {
          return None;
        }
        if (word & IN_FLIGHT_MASK) == 0 {
          let next_gen = self.generation.saturating_add(1);
          Some(next_gen << CANCEL_GEN_SHIFT)
        } else {
          Some(word | CANCELLED_BIT | ORPHANED_BIT)
        }
      });
  }
}

impl Drop for BatchCancelHandle {
  fn drop(&mut self) {
    if self.armed {
      self.cancel_and_orphan();
    }
  }
}

/// Cancelled batch whose `ShardBudget` reservation is held on its owning shard thread until all
/// in-flight `BulkPool` helper tasks drop their buffers and descriptors.
///
/// `Drop` orphans any still-armed cancel slot and discards any un-drained `ShardBudgetGuard`
/// without borrowing TLS `STATE` — a strict no-op on normal drain paths (`try_release_if_settled`
/// followed by `release_into` or `discard_on_teardown`), while preventing premature `ShardBudget`
/// release and post-borrow hook firing during LIFO shard thread TLS teardown on `Daemon::stop()`.
struct PendingCancelledRelease {
  cancel: BatchCancelHandle,
  budget: ShardBudgetGuard,
}

impl Drop for PendingCancelledRelease {
  fn drop(&mut self) {
    self.cancel.cancel_and_orphan();
    self.budget.discard_on_teardown();
  }
}

/// Coalesced `ShardBudget` reservation whose guard(s) dropped synchronously while TLS `STATE` was
/// mutably borrowed on their owning `(shard, generation)`, drained immediately when
/// `state::try_with_state` exits (O(1) fixed storage, zero heap allocation, zero
/// `LOST_STEPS.borrowed`, zero leak; `AGENTS.md` §2 item 8).
#[derive(Clone, Copy)]
struct PendingDroppedCredit {
  owner: (u16, u64),
  reservation: Reservation,
}

std::thread_local! {
  /// Per-shard queue of cancelled `ShardBudget` reservations waiting for active `BulkPool` helpers
  /// to settle (`in_flight == 0`). Strictly bounded by [`MAX_CANCEL_SLOTS`] because each entry
  /// holds a unique live cancel slot, drained on every `state::try_with_state` (pre- and
  /// post-borrow, including `idle_sweep::idle_work`), `state::take`, `state::install`, and
  /// `reclaim_settled_cancellations`.
  static PENDING_CANCELLED_RELEASES: RefCell<Vec<PendingCancelledRelease>> =
    const { RefCell::new(Vec::new()) };
  /// Per-shard O(1) zero-allocation coalesced `ShardBudget` credit whose guard(s) dropped
  /// synchronously inside a mutable `STATE` borrow; unconditionally emptied at borrow exit in
  /// `state::try_with_state` (and on `state::take` / `state::install`).
  static PENDING_DROPPED_CREDITS: Cell<Option<PendingDroppedCredit>> = const { Cell::new(None) };
}

/// Fast-path TLS check for whether this thread holds any parked cancelled `parallel_read`
/// reservations or dropped-during-borrow credits (zero allocations, zero atomics).
#[inline]
fn has_pending_releases() -> bool {
  let has_cancelled = PENDING_CANCELLED_RELEASES
    .try_with(|cell| cell.try_borrow().is_ok_and(|pending| !pending.is_empty()))
    .unwrap_or(false);
  if has_cancelled {
    return true;
  }
  PENDING_DROPPED_CREDITS
    .try_with(|cell| cell.get().is_some())
    .unwrap_or(false)
}

/// Number of parked cancelled `parallel_read` reservations currently queued on this thread.
fn pending_cancelled_len() -> usize {
  PENDING_CANCELLED_RELEASES
    .try_with(|cell| cell.try_borrow().map_or(0, |pending| pending.len()))
    .unwrap_or(0)
}

/// Pops all entries from `PENDING_CANCELLED_RELEASES` whose helpers have settled (`in_flight == 0`)
/// and releases their cancel slots.
fn take_settled_pending_releases() -> Vec<PendingCancelledRelease> {
  let mut ready = Vec::new();
  let _ = PENDING_CANCELLED_RELEASES.try_with(|cell| {
    let Ok(mut pending) = cell.try_borrow_mut() else {
      return;
    };
    let mut idx = 0usize;
    while idx < pending.len() {
      let settled = pending
        .get_mut(idx)
        .is_some_and(|entry| entry.cancel.try_release_if_settled());
      if settled {
        ready.push(pending.swap_remove(idx));
      } else {
        idx = idx.saturating_add(1);
      }
    }
  });
  ready
}

/// Removes any coalesced dropped-during-borrow credit from this thread's
/// `PENDING_DROPPED_CREDITS` (O(1), zero heap allocation).
fn take_pending_dropped_credit() -> Option<PendingDroppedCredit> {
  PENDING_DROPPED_CREDITS.try_with(Cell::take).ok().flatten()
}

/// Reclaims every settled cancelled batch and any coalesced dropped-during-borrow `ShardBudget`
/// credit on the calling shard, releasing only reservations matching `(state.shard,
/// current_generation)` directly into `state` without re-borrowing TLS `STATE`.
///
/// Called from `state::try_with_state` (pre- and post-borrow, including `idle_sweep::idle_work`):
/// costs one TLS check on the common empty fast path.
pub(crate) fn reclaim_settled_cancellations_in(state: &mut crate::state::ShardState) -> usize {
  if !has_pending_releases() {
    return 0;
  }
  let Some(state_generation) = crate::state::current_generation() else {
    return 0;
  };
  let mut reclaimed = 0usize;
  if let Some(credit) = take_pending_dropped_credit()
    && credit.owner == (state.shard, state_generation)
  {
    state.store.budget.release(credit.reservation);
    reclaimed = reclaimed.saturating_add(1);
  }
  for mut done in take_settled_pending_releases() {
    if done.budget.release_into(state, state_generation) {
      reclaimed = reclaimed.saturating_add(1);
    }
  }
  reclaimed
}

/// Drains every parked cancelled release and coalesced dropped-during-borrow credit off this
/// thread when `state::take()` (or `state::install()` overwriting an existing state) detaches
/// `state` of `state_generation`: settled entries matching `(state.shard, state_generation)`
/// restore their `ShardBudget` credit into `state`, and still-in-flight entries orphan their
/// cancel slots off TLS so a reused thread can never credit a subsequent `ShardState`.
pub(crate) fn drain_on_shard_take(state: &mut crate::state::ShardState, state_generation: u64) {
  if !has_pending_releases() {
    return;
  }
  if let Some(credit) = take_pending_dropped_credit()
    && credit.owner == (state.shard, state_generation)
  {
    state.store.budget.release(credit.reservation);
  }
  for mut entry in take_all_pending_releases() {
    if entry.cancel.try_release_if_settled() {
      let _ = entry.budget.release_into(state, state_generation);
    } else {
      entry.cancel.cancel_and_orphan();
      entry.budget.discard_on_teardown();
    }
  }
}

/// Removes and orphans every parked cancelled release and coalesced dropped-during-borrow credit
/// when `state::take()` or `state::install()` finds no installed `ShardState`.
pub(crate) fn orphan_all_pending_cancellations() {
  if !has_pending_releases() {
    return;
  }
  let _ = take_pending_dropped_credit();
  for mut entry in take_all_pending_releases() {
    entry.cancel.cancel_and_orphan();
    entry.budget.discard_on_teardown();
  }
}

/// Removes all queued cancelled releases from this thread's `PENDING_CANCELLED_RELEASES`.
fn take_all_pending_releases() -> Vec<PendingCancelledRelease> {
  PENDING_CANCELLED_RELEASES
    .try_with(|cell| {
      cell
        .try_borrow_mut()
        .map_or_else(|_| Vec::new(), |mut pending| core::mem::take(&mut *pending))
    })
    .unwrap_or_default()
}

/// Reclaims settled cancelled batches (and drains any coalesced dropped-during-borrow credit) on
/// the calling thread, crediting `ShardState` when one is installed and unborrowed, discarding
/// stale entries when `STATE` is absent or fenced, and leaving entries parked without losing
/// credits if `STATE` is currently borrowed.
///
/// Returns the number of settled cancelled batches reclaimed from `PENDING_CANCELLED_RELEASES`.
pub(crate) fn reclaim_settled_cancellations() -> usize {
  if !has_pending_releases() {
    return 0;
  }
  let before = pending_cancelled_len();
  match crate::state::try_with_state(|_| ()) {
    Ok(()) | Err(crate::state::StateAccess::Retention(_)) => {
      before.saturating_sub(pending_cancelled_len())
    }
    Err(crate::state::StateAccess::Borrowed) => 0,
    Err(crate::state::StateAccess::Absent | crate::state::StateAccess::Fenced) => {
      let _ = take_pending_dropped_credit();
      let ready = take_settled_pending_releases();
      let reclaimed = ready.len();
      for mut done in ready {
        done.budget.discard_on_teardown();
      }
      reclaimed
    }
  }
}

/// Parks a cancelled `ShardBudgetGuard` on its owning shard until its helpers settle. If the
/// shard's thread-local queue is unavailable (re-entrantly borrowed or already torn down), marks
/// the cancel slot orphaned so the last exiting helper frees it cleanly and discards the
/// reservation without borrowing `ShardState`.
pub(crate) fn defer_cancelled_release(cancel: BatchCancelHandle, budget: ShardBudgetGuard) {
  let mut entry = Some((cancel, budget));
  let _ = PENDING_CANCELLED_RELEASES.try_with(|cell| {
    if let Ok(mut pending) = cell.try_borrow_mut()
      && let Some((cancel, budget)) = entry.take()
    {
      pending.push(PendingCancelledRelease { cancel, budget });
    }
  });
  if let Some((mut cancel, mut budget)) = entry {
    cancel.cancel_and_orphan();
    budget.discard_on_teardown();
  }
}

/// Coalesces a `ShardBudget` reservation whose guard dropped synchronously while TLS `STATE` was
/// mutably borrowed into the O(1) zero-allocation thread-local cell, to be credited immediately
/// when `state::try_with_state` exits.
pub(crate) fn defer_dropped_credit(owner: (u16, u64), reservation: Reservation) {
  let _ = PENDING_DROPPED_CREDITS.try_with(|cell| {
    let merged = match cell.get() {
      Some(prev) if prev.owner == owner => PendingDroppedCredit {
        owner,
        reservation: Reservation {
          bytes: prev.reservation.bytes.saturating_add(reservation.bytes),
        },
      },
      _ => PendingDroppedCredit { owner, reservation },
    };
    cell.set(Some(merged));
  });
}

#[cfg(test)]
fn pending_cancelled_count() -> usize {
  pending_cancelled_len()
}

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
  /// held across returned [`VerifiedBatch`] slabs and deferred on mid-await cancellation until
  /// every `BulkPool` helper drops.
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
  /// [`read_and_verify_extent`] during the keyed-verification pass (strictly permitted only on
  /// tight, window-aligned extents).
  pub(crate) plain_window_bytes: Option<usize>,
}

/// Verified bytes and span mappings produced by one worker bucket (one contiguous allocation per
/// worker instead of one `mmap` per extent).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VerifiedSlab {
  /// Contiguous verified bytes for all extents in this bucket.
  pub(crate) bytes: Vec<u8>,
  /// Mapping from byte offsets inside `self.bytes` into caller `flat_offset` positions.
  pub(crate) copies: Vec<ExtentCopy>,
  /// Fused plain BLAKE3 window digests over all extents in this bucket in exact input order.
  pub(crate) plain_digests: Vec<Identity>,
}

/// Verified output of [`read_verified_spans`] / [`execute_verified_plan`] in deterministic bucket
/// and input-span order, retaining its [`ShardBudgetGuard`] until dropped so downstream callers
/// keep returned slabs accounted under `ShardBudget`.
///
/// `!Send + !Sync`: strictly pinned to the shard thread that owns `budget_guard`, preventing a
/// `ShardBudget` credit acquired on one shard from ever being released onto another shard.
///
/// Field declaration order is load-bearing for `Drop`: `slabs` and `inline` precede
/// `budget_guard` (and `Drop::drop` explicitly frees both before releasing `budget_guard`) so
/// heap allocations are always reclaimed before `ShardBudget` credit is returned.
pub(crate) struct VerifiedBatch {
  /// Verified slabs in exact `0..buckets.len()` contiguous order.
  pub(crate) slabs: Vec<VerifiedSlab>,
  /// Spans satisfied inline from staging (empty for landed `StoreOwner` reads).
  pub(crate) inline: Vec<InlineSpan>,
  /// Per-input-span `[start..end)` ranges inside the contiguous flat output buffer.
  pub(crate) span_ranges: Vec<Range<u32>>,
  /// Total requested output bytes across all input spans (`sum(place.len)`).
  pub(crate) total_bytes: usize,
  /// Active `ShardBudget` reservation kept alive until `slabs` and `inline` are freed.
  budget_guard: Option<ShardBudgetGuard>,
  /// Budget authority used to admit any extra flat output allocation in [`Self::into_flat_chunks`].
  budget_mode: ParallelReadBudget,
  /// Total peak bytes already accounted under `budget_mode` for this batch.
  charged_bytes: u64,
  /// Flat output bytes already pre-charged inside `budget_guard` (`extra_flat_bytes`).
  flat_precharged_bytes: usize,
  _local: core::marker::PhantomData<*const ()>,
}

impl fmt::Debug for VerifiedBatch {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("VerifiedBatch")
      .field("slabs", &self.slabs.len())
      .field("inline", &self.inline.len())
      .field("span_ranges", &self.span_ranges.len())
      .field("total_bytes", &self.total_bytes)
      .field("budget_held", &self.budget_guard.is_some())
      .finish()
  }
}

impl Drop for VerifiedBatch {
  fn drop(&mut self) {
    drop(core::mem::take(&mut self.slabs));
    drop(core::mem::take(&mut self.inline));
    let _ = self.budget_guard.take();
    reclaim_settled_cancellations();
  }
}

impl VerifiedBatch {
  /// Admits any uncharged contiguous flat-output allocation (`total_bytes - flat_precharged_bytes`)
  /// before [`Self::into_flat_chunks`] allocates a second buffer alongside live slabs.
  fn acquire_flat_guard(&self) -> Result<Option<ShardBudgetGuard>, ParallelReadError> {
    let missing = self.total_bytes.saturating_sub(self.flat_precharged_bytes);
    if missing == 0 {
      return Ok(None);
    }
    let missing_u64 = u64::try_from(missing).map_err(|_| StoreError::BadRow)?;
    match self.budget_mode {
      ParallelReadBudget::Shard => Ok(Some(ShardBudgetGuard::acquire(
        ParallelReadBudget::Shard,
        missing_u64,
      )?)),
      ParallelReadBudget::Cap(cap) => {
        let needed = self
          .charged_bytes
          .checked_add(missing_u64)
          .ok_or(StoreError::BadRow)?;
        if needed > cap {
          return Err(ParallelReadError::OverBudget {
            needed,
            available: cap,
          });
        }
        Ok(None)
      }
    }
  }

  /// Packs all verified slabs and inline spans into one contiguous [`FlatChunks`] buffer in exact
  /// input-span order while keeping `self.budget_guard` (and any extra flat-buffer reservation when
  /// `extra_flat_bytes` was not pre-charged) live until `self.slabs` and `self.inline` are freed
  /// on both success and error paths, avoiding copies on single-slab tight batches and avoiding
  /// pre-zero-fill on ordered monotonic batches.
  pub(crate) fn into_flat_chunks(mut self) -> Result<FlatChunks, ParallelReadError> {
    if self.inline.is_empty()
      && self.slabs.len() == 1
      && let Some(slab) = self.slabs.first()
      && slab_is_flat_identity(slab, self.total_bytes)
      && let Some(only) = self.slabs.pop()
    {
      return Ok(FlatChunks {
        data: only.bytes,
        ranges: core::mem::take(&mut self.span_ranges),
      });
    }
    let _flat_guard = self.acquire_flat_guard()?;
    if self.inline.is_empty() && slabs_tile_flat_in_order(&self.slabs, self.total_bytes) {
      let mut data = Vec::new();
      data
        .try_reserve_exact(self.total_bytes)
        .map_err(|_| StoreError::Sizing("parallel flat output past memory"))?;
      for slab in core::mem::take(&mut self.slabs) {
        data.extend_from_slice(&slab.bytes);
      }
      return Ok(FlatChunks {
        data,
        ranges: core::mem::take(&mut self.span_ranges),
      });
    }
    let slabs = core::mem::take(&mut self.slabs);
    let inline = core::mem::take(&mut self.inline);
    let span_ranges = core::mem::take(&mut self.span_ranges);
    scatter_into_flat_chunks(slabs, inline, span_ranges, self.total_bytes)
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
fn scatter_into_flat_chunks(
  slabs: Vec<VerifiedSlab>,
  inline: Vec<InlineSpan>,
  span_ranges: Vec<Range<u32>>,
  total_bytes: usize,
) -> Result<FlatChunks, ParallelReadError> {
  let mut data = Vec::new();
  data
    .try_reserve_exact(total_bytes)
    .map_err(|_| StoreError::Sizing("parallel flat output past memory"))?;
  data.resize(total_bytes, 0);
  for span in inline {
    let end = span
      .flat_offset
      .checked_add(span.bytes.len())
      .ok_or(StoreError::BadRow)?;
    let dst = data
      .get_mut(span.flat_offset..end)
      .ok_or(StoreError::BadRow)?;
    dst.copy_from_slice(&span.bytes);
  }
  for slab in slabs {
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
    ranges: span_ranges,
  })
}

/// Euclidean greatest common divisor over positive `usize` lengths.
fn gcd_usize(mut left: usize, mut right: usize) -> usize {
  while right != 0 {
    let rem = left.checked_rem(right).unwrap_or(0);
    left = right;
    right = rem;
  }
  left
}

/// Checked least common multiple of two positive alignments (`None` on zero or overflow).
fn checked_lcm(left: usize, right: usize) -> Option<usize> {
  if left == 0 || right == 0 {
    return None;
  }
  let divisor = gcd_usize(left, right);
  left.checked_div(divisor)?.checked_mul(right)
}

/// Derived per-extent coalesced `pread` ceiling: rounds `slates_mem::large::floor() * INBOX_SLOTS`
/// (`2 MiB` on 16 KiB Apple silicon pages) to a multiple of `lcm(PIECE_BYTES, plain_window_bytes)`
/// (or [`PIECE_BYTES`] when `plain_window_bytes` is `None`), subdividing across active `BulkPool`
/// helpers without ever splitting a fused plain BLAKE3 window mid-extent (R3).
pub(crate) fn derived_extent_bytes(
  total_bytes: u64,
  workers: usize,
  plain_window_bytes: Option<usize>,
) -> Result<Derived<usize>, ParallelReadError> {
  let align = match plain_window_bytes {
    None => PIECE_BYTES.max(1),
    Some(0) => return Err(StoreError::BadRow.into()),
    Some(window) => checked_lcm(PIECE_BYTES.max(1), window).ok_or(StoreError::BadRow)?,
  };
  let cap = derived!(
    {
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
    "min(ceil_to(ceil(total_bytes / workers), lcm(PIECE_BYTES, plain_window)), ceil_to(large::floor * INBOX_SLOTS, lcm(PIECE_BYTES, plain_window)))",
    [
      "slates_mem::large::floor",
      "bulk_pool::INBOX_SLOTS",
      "slates_store::store::PIECE_BYTES",
      "bulk_pool::worker_count",
      "options.plain_window_bytes",
    ]
  );
  Ok(cap)
}

/// Resolves the effective `max_extent_bytes` for `options`, refusing zero or explicit extent caps
/// whose `PIECE_BYTES`-rounded size is not aligned to `options.plain_window_bytes`.
fn resolve_max_extent_bytes(
  total_bytes: u64,
  workers: usize,
  options: ParallelReadOptions,
) -> Result<usize, ParallelReadError> {
  if matches!(options.plain_window_bytes, Some(0)) {
    return Err(StoreError::BadRow.into());
  }
  match options.max_extent_bytes {
    None => Ok(derived_extent_bytes(total_bytes, workers, options.plain_window_bytes)?.get()),
    Some(0) => Err(StoreError::BadRow.into()),
    Some(explicit) => {
      if let Some(window) = options.plain_window_bytes {
        let effective = explicit
          .max(PIECE_BYTES)
          .div_ceil(PIECE_BYTES)
          .checked_mul(PIECE_BYTES)
          .ok_or(StoreError::BadRow)?;
        if effective.checked_rem(window).unwrap_or(1) != 0 {
          return Err(StoreError::BadRow.into());
        }
      }
      Ok(explicit)
    }
  }
}

/// Validates fused plain BLAKE3 window alignment across every extent before reserving RAM or
/// dispatching helpers (rejecting `Some(0)` even when `extents` is empty).
fn validate_plan_plain_window(
  extents: &[VerifiedExtent],
  plain_window_bytes: Option<usize>,
) -> Result<(), ParallelReadError> {
  let Some(window) = plain_window_bytes else {
    return Ok(());
  };
  if window == 0 {
    return Err(StoreError::BadRow.into());
  }
  for extent in extents {
    validate_plain_window(extent, window)?;
  }
  Ok(())
}

/// Cancellation-safe RAII guard releasing a `ShardBudget::reserve` credit back to its exact
/// owning `(shard, state_generation)` once no `BulkPool` helpers remain active (`AGENTS.md` §3).
///
/// Safely `Send` without `unsafe` so async shard tasks (`Exchange`, `DirectPackParallel`,
/// `parallel_write`) satisfy `slates_rt::futures::spawn`'s `Send` bound while relying on
/// `slates-rt`'s single-thread task-pinning invariant (every spawned shard task executes and drops
/// strictly on its owning shard OS thread). Both `Drop` and [`Self::can_defer_on_current_state`]
/// require an exact `crate::state::current_owner() == Some(owner)` match before borrowing or
/// crediting `state.store.budget`, so a cross-shard drop or stale guard across `state::take()` /
/// `state::install()` can never borrow or credit the wrong shard's `ShardState`.
pub(crate) struct ShardBudgetGuard {
  reservation: Option<Reservation>,
  owner: Option<(u16, u64)>,
}

impl ShardBudgetGuard {
  /// Empty zero-byte guard holding no `ShardBudget` reservation.
  pub(crate) const fn empty() -> Self {
    Self {
      reservation: None,
      owner: None,
    }
  }

  /// Wraps an already-acquired `ShardBudget` `reservation` bound to `owner = (shard, generation)`.
  pub(crate) fn from_reservation(owner: (u16, u64), reservation: Reservation) -> Self {
    Self {
      reservation: Some(reservation),
      owner: Some(owner),
    }
  }

  /// Reclaims any settled cancelled reservations first, then acquires `bytes` against `budget`
  /// before any buffer allocation occurs.
  pub(crate) fn acquire(budget: ParallelReadBudget, bytes: u64) -> Result<Self, ParallelReadError> {
    reclaim_settled_cancellations();
    if bytes == 0 {
      return Ok(Self::empty());
    }
    match budget {
      ParallelReadBudget::Cap(available) => {
        if bytes > available {
          return Err(ParallelReadError::OverBudget {
            needed: bytes,
            available,
          });
        }
        Ok(Self::empty())
      }
      ParallelReadBudget::Shard => {
        let outcome = crate::state::with_state(|state| {
          let Some(generation) = crate::state::current_generation() else {
            return Err(ParallelReadError::OverBudget {
              needed: bytes,
              available: 0,
            });
          };
          match state.store.reserve(bytes) {
            Ok(reservation) => Ok(((state.shard, generation), reservation)),
            Err(_) => Err(ParallelReadError::OverBudget {
              needed: bytes,
              available: state.store.admittable(),
            }),
          }
        });
        match outcome {
          Some(Ok((owner, reservation))) => Ok(Self {
            reservation: Some(reservation),
            owner: Some(owner),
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

  /// Splits up to `take` charged bytes out into a sibling RAII guard on the same owning
  /// `(shard, state_generation)` without touching `ShardBudget`.
  pub(crate) fn split(&mut self, take: u64) -> Self {
    let Some(res) = self.reservation.as_mut() else {
      return Self::empty();
    };
    let grant = take.min(res.bytes);
    if grant == 0 {
      return Self::empty();
    }
    res.bytes = res.bytes.saturating_sub(grant);
    let owner = self.owner;
    if res.bytes == 0 {
      self.reservation = None;
      self.owner = None;
    }
    Self {
      reservation: Some(Reservation { bytes: grant }),
      owner,
    }
  }

  /// Releases up to `bytes` immediately back to the owning shard's `ShardBudget`.
  pub(crate) fn release_part(&mut self, bytes: u64) {
    drop(self.split(bytes));
  }

  /// Whether this guard holds a live `ShardBudget` reservation whose owning `(shard, generation)`
  /// is still the live, unfenced `ShardState` installed on this thread.
  pub(crate) fn can_defer_on_current_state(&self) -> bool {
    self.reservation.is_some()
      && self.owner.is_some_and(|owner| {
        crate::state::current_owner() == Some(owner) && crate::state::is_generation_live(owner.1)
      })
  }

  /// Releases any held reservation directly into `state` iff `(state.shard, state_generation)`
  /// matches the owning `(shard, generation)` (used from `state::try_with_state` and
  /// `state::take` without re-borrowing TLS `STATE`).
  fn release_into(&mut self, state: &mut crate::state::ShardState, state_generation: u64) -> bool {
    let Some(reservation) = self.reservation.take() else {
      self.owner = None;
      return false;
    };
    let released = if self.owner == Some((state.shard, state_generation)) {
      state.store.budget.release(reservation);
      true
    } else {
      false
    };
    self.owner = None;
    released
  }

  /// Drops any held reservation handle during shard teardown (`state::take` / fenced state / stale
  /// generation) so `Drop` will not attempt a state borrow after the shard is gone.
  pub(crate) fn discard_on_teardown(&mut self) {
    let _ = self.reservation.take();
    self.owner = None;
  }
}

impl Drop for ShardBudgetGuard {
  fn drop(&mut self) {
    let Some(reservation) = self.reservation.take() else {
      self.owner = None;
      return;
    };
    let Some(owner) = self.owner.take() else {
      return;
    };
    if crate::state::current_owner() != Some(owner) {
      return;
    }
    let mut held = Some(reservation);
    let access = crate::state::try_with_state(|state| {
      if crate::state::current_owner() == Some(owner)
        && owner.0 == state.shard
        && let Some(credit) = held.take()
      {
        state.store.budget.release(credit);
      }
    });
    if matches!(access, Err(crate::state::StateAccess::Borrowed))
      && let Some(credit) = held.take()
    {
      defer_dropped_credit(owner, credit);
    }
  }
}

/// Guard armed across offloaded `BulkPool` work: on mid-await future drop or early error,
/// broadcasts cancellation to helpers immediately and defers releasing `ShardBudget` on the owning
/// shard until every helper drops its buffers and descriptors (`in_flight == 0`).
pub(crate) struct InFlightBatchGuard {
  budget: Option<ShardBudgetGuard>,
  cancel: Option<BatchCancelHandle>,
}

impl InFlightBatchGuard {
  pub(crate) fn new(budget: ShardBudgetGuard, cancel: BatchCancelHandle) -> Self {
    Self {
      budget: Some(budget),
      cancel: Some(cancel),
    }
  }

  /// Dynamically mints one [`HelperCancelGuard`] bound to this live batch slot.
  pub(crate) fn spawn_guard(&self) -> Option<HelperCancelGuard> {
    self
      .cancel
      .as_ref()
      .and_then(BatchCancelHandle::spawn_guard)
  }

  /// Disarms the guard after all offloaded helpers and their [`HelperCancelGuard`] tokens have
  /// dropped, failing closed with [`StoreError::BadRow`] if `in_flight` did not settle to `0` so
  /// an unguarded batch or prematurely freed budget can never be observed.
  pub(crate) fn disarm(mut self) -> Result<Option<ShardBudgetGuard>, ParallelReadError> {
    let budget = self.budget.take();
    if let Some(mut cancel) = self.cancel.take()
      && !cancel.try_release_if_settled()
    {
      cancel.mark_cancelled();
      if let Some(mut guard) = budget {
        if guard.can_defer_on_current_state() {
          defer_cancelled_release(cancel, guard);
        } else {
          cancel.cancel_and_orphan();
          guard.discard_on_teardown();
        }
      } else {
        cancel.cancel_and_orphan();
      }
      return Err(StoreError::BadRow.into());
    }
    Ok(budget)
  }
}

impl Drop for InFlightBatchGuard {
  fn drop(&mut self) {
    let Some(mut cancel) = self.cancel.take() else {
      return;
    };
    cancel.mark_cancelled();
    if cancel.try_release_if_settled() {
      return;
    }
    if let Some(mut budget) = self.budget.take() {
      if budget.can_defer_on_current_state() {
        defer_cancelled_release(cancel, budget);
        return;
      }
      cancel.cancel_and_orphan();
      budget.discard_on_teardown();
      return;
    }
    cancel.cancel_and_orphan();
  }
}

/// One balanced contiguous bucket of [`VerifiedExtent`]s dispatched to a `BulkPool` worker
/// together with one owned [`ImmutableLogReader`], its optional FD permit, and its cancel token.
///
/// Field declaration order is load-bearing for `Drop`: `reader` closes the cloned OS descriptor
/// strictly before `fd_permit` returns its permit, and `cancel` decrements `in_flight` last so
/// every resource is freed before the coordinator observes `in_flight == 0`.
struct ExtentTask {
  bucket_idx: usize,
  extents: Vec<VerifiedExtent>,
  seal: [u8; slates_store::log::SEAL_BYTES],
  durable_end: u64,
  plain_window_bytes: Option<usize>,
  reader: ImmutableLogReader,
  _fd_permit: Option<FdPermit>,
  cancel: HelperCancelGuard,
}

/// Reusable per-worker scratch buffers held across extents inside `BulkPool::run_batch_with_state`
/// and dropped automatically when the batch finishes.
#[derive(Default)]
struct WorkerReadScratch {
  read_buf: Vec<u8>,
  ext_digests: Vec<Identity>,
}

/// Output of one [`ExtentTask`] (one contiguous bucket slab) returned from a helper OS thread (or
/// inline fallback) to the coordinator shard.
///
/// Field declaration order is load-bearing for `Drop`: `slab` frees its heap memory strictly
/// BEFORE `_cancel` decrements `in_flight`, so a cancelled batch can never release `ShardBudget`
/// while any `VerifiedSlab` allocation is still live in `BulkPool` or its reply channel.
struct ExtentTaskResult {
  bucket_idx: usize,
  ran_on: ThreadId,
  verified_bytes: u64,
  slab: Result<VerifiedSlab, StoreError>,
  _cancel: HelperCancelGuard,
}

/// Exact pre-computed capacities for one bucket's single contiguous output slab and scratch.
struct BucketLayout {
  retained_bytes: usize,
  total_copies: usize,
  total_digests: usize,
  max_non_tight_read: usize,
  max_ext_digests: usize,
}

/// Computes exact output slab and scratch byte requirements for one bucket of extents.
fn measure_bucket_layout(
  extents: &[VerifiedExtent],
  plain_window_bytes: Option<usize>,
) -> Result<BucketLayout, StoreError> {
  let mut layout = BucketLayout {
    retained_bytes: 0,
    total_copies: 0,
    total_digests: 0,
    max_non_tight_read: 0,
    max_ext_digests: 0,
  };
  for extent in extents {
    let retained = if extent.is_tight_contiguous() {
      extent.read_len
    } else {
      layout.max_non_tight_read = layout.max_non_tight_read.max(extent.read_len);
      extent.requested_bytes()
    };
    layout.retained_bytes = layout
      .retained_bytes
      .checked_add(retained)
      .ok_or(StoreError::BadRow)?;
    layout.total_copies = layout
      .total_copies
      .checked_add(extent.copies.len())
      .ok_or(StoreError::BadRow)?;
    if let Some(window) = plain_window_bytes {
      if window == 0 {
        return Err(StoreError::BadRow);
      }
      let windows = extent.read_len.div_ceil(window);
      layout.total_digests = layout
        .total_digests
        .checked_add(windows)
        .ok_or(StoreError::BadRow)?;
      layout.max_ext_digests = layout.max_ext_digests.max(windows);
    }
  }
  Ok(layout)
}

/// Computes worst-case peak RAM bytes required across all partitioned `buckets`, `inline` spans,
/// per-bucket `ExtentCopy` metadata, fused plain digests, and optional `extra_flat_bytes` before
/// any allocation occurs (zero clone of `inline`).
fn estimate_peak_bytes(
  inline: &[InlineSpan],
  buckets: &[Vec<VerifiedExtent>],
  plain_window_bytes: Option<usize>,
  extra_flat_bytes: usize,
) -> Result<u64, ParallelReadError> {
  let mut total = u64::try_from(extra_flat_bytes).map_err(|_| StoreError::BadRow)?;
  for span in inline {
    let len = u64::try_from(span.bytes.len()).map_err(|_| StoreError::BadRow)?;
    total = total.checked_add(len).ok_or(StoreError::BadRow)?;
  }
  let digest_size =
    u64::try_from(core::mem::size_of::<Identity>()).map_err(|_| StoreError::BadRow)?;
  let copy_size =
    u64::try_from(core::mem::size_of::<ExtentCopy>()).map_err(|_| StoreError::BadRow)?;
  for bucket in buckets {
    let layout = measure_bucket_layout(bucket, plain_window_bytes)?;
    let retained = u64::try_from(layout.retained_bytes).map_err(|_| StoreError::BadRow)?;
    let scratch = u64::try_from(layout.max_non_tight_read).map_err(|_| StoreError::BadRow)?;
    let copies_bytes = u64::try_from(layout.total_copies)
      .map_err(|_| StoreError::BadRow)?
      .checked_mul(copy_size)
      .ok_or(StoreError::BadRow)?;
    let digest_count = u64::try_from(
      layout
        .total_digests
        .checked_add(layout.max_ext_digests)
        .ok_or(StoreError::BadRow)?,
    )
    .map_err(|_| StoreError::BadRow)?;
    let digests = digest_count
      .checked_mul(digest_size)
      .ok_or(StoreError::BadRow)?;
    total = total
      .checked_add(retained)
      .and_then(|acc| acc.checked_add(scratch))
      .and_then(|acc| acc.checked_add(copies_bytes))
      .and_then(|acc| acc.checked_add(digests))
      .ok_or(StoreError::BadRow)?;
  }
  Ok(total)
}

/// Partitions `extents` into at most `target_tasks` contiguous byte-balanced buckets so each
/// helper reads sequential log offsets into ONE contiguous buffer with balanced BLAKE3 work and
/// bounded duplicated file descriptors.
fn partition_extents_contiguous(
  extents: Vec<VerifiedExtent>,
  target_tasks: usize,
) -> Vec<Vec<VerifiedExtent>> {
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

  for extent in extents {
    let ext_bytes = u64::try_from(extent.read_len).unwrap_or(u64::MAX);
    let target = if buckets_left <= 1 {
      u64::MAX
    } else {
      let denom = u64::try_from(buckets_left).unwrap_or(1).max(1);
      remaining_bytes.div_ceil(denom)
    };
    current.push(extent);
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

/// Attaches one owned [`ImmutableLogReader`], optional [`FdPermit`], and [`HelperCancelGuard`] per
/// bucket, moving `base_reader` into bucket 0 and calling `try_clone()` at most `buckets.len() - 1`
/// times (strictly within the pre-acquired [`FdPermitBatch`]).
fn build_extent_tasks(
  base_reader: ImmutableLogReader,
  seal: [u8; slates_store::log::SEAL_BYTES],
  durable_end: u64,
  plain_window_bytes: Option<usize>,
  buckets: Vec<Vec<VerifiedExtent>>,
  (mut permits, mut cancel_guards): (FdPermitBatch, Vec<HelperCancelGuard>),
) -> Result<Vec<ExtentTask>, ParallelReadError> {
  let mut tasks = Vec::with_capacity(buckets.len());
  let mut iter = buckets.into_iter().enumerate();
  let Some((first_idx, first_bucket)) = iter.next() else {
    return Ok(tasks);
  };
  let first_cancel = cancel_guards.pop().ok_or(StoreError::BadRow)?;
  for (bucket_idx, bucket) in iter {
    let permit = permits.take_one().ok_or(StoreError::BadRow)?;
    let reader = base_reader.try_clone()?;
    let cancel = cancel_guards.pop().ok_or(StoreError::BadRow)?;
    tasks.push(ExtentTask {
      bucket_idx,
      extents: bucket,
      seal,
      durable_end,
      plain_window_bytes,
      reader,
      _fd_permit: Some(permit),
      cancel,
    });
  }
  tasks.insert(
    0,
    ExtentTask {
      bucket_idx: first_idx,
      extents: first_bucket,
      seal,
      durable_end,
      plain_window_bytes,
      reader: base_reader,
      _fd_permit: None,
      cancel: first_cancel,
    },
  );
  Ok(tasks)
}

/// Mutable accumulator building one contiguous [`VerifiedSlab`] across all extents in one worker
/// bucket (single `try_reserve_exact` buffer, eliminating per-extent `mmap`/`munmap` churn).
struct BucketOutput {
  bytes: Vec<u8>,
  copies: Vec<ExtentCopy>,
  digests: Vec<Identity>,
}

impl BucketOutput {
  fn with_layout(layout: &BucketLayout) -> Result<Self, StoreError> {
    let mut bytes = Vec::new();
    bytes
      .try_reserve_exact(layout.retained_bytes)
      .map_err(|_| StoreError::Sizing("parallel bucket slab past memory"))?;
    let mut copies = Vec::new();
    copies
      .try_reserve_exact(layout.total_copies)
      .map_err(|_| StoreError::Sizing("parallel bucket copies past memory"))?;
    let mut digests = Vec::new();
    digests
      .try_reserve_exact(layout.total_digests)
      .map_err(|_| StoreError::Sizing("parallel bucket digests past memory"))?;
    Ok(Self {
      bytes,
      copies,
      digests,
    })
  }
}

/// Ensures `scratch.read_buf` holds at least `needed` bytes using `try_reserve_exact` so non-tight
/// scratch never overshoots [`estimate_peak_bytes`] via 2x amortized doubling.
fn ensure_exact_scratch(scratch: &mut WorkerReadScratch, needed: usize) -> Result<(), StoreError> {
  if needed > scratch.read_buf.len() {
    scratch
      .read_buf
      .try_reserve_exact(needed.saturating_sub(scratch.read_buf.len()))
      .map_err(|_| StoreError::Sizing("parallel extent scratch past memory"))?;
    scratch.read_buf.resize(needed, 0);
  }
  Ok(())
}

/// Reads and verifies one tight contiguous extent directly into the next slice of `out.bytes` with
/// zero extra copy and shifts its [`ExtentCopy`] offsets by `base`.
fn verify_tight_extent_into_bucket(
  task: &ExtentTask,
  extent: &VerifiedExtent,
  scratch: &mut WorkerReadScratch,
  out: &mut BucketOutput,
) -> Result<(), StoreError> {
  let base = out.bytes.len();
  let end = base
    .checked_add(extent.read_len)
    .ok_or(StoreError::BadRow)?;
  out.bytes.resize(end, 0);
  let target = out.bytes.get_mut(base..end).ok_or(StoreError::BadRow)?;
  scratch.ext_digests.clear();
  let plain_arg = task
    .plain_window_bytes
    .map(|win| (win, &mut scratch.ext_digests));
  read_and_verify_extent(
    &task.reader,
    &task.seal,
    task.durable_end,
    extent,
    target,
    plain_arg,
  )?;
  for copy in &extent.copies {
    let extent_offset = base
      .checked_add(copy.extent_offset)
      .ok_or(StoreError::BadRow)?;
    out.copies.push(ExtentCopy {
      span_index: copy.span_index,
      extent_offset,
      flat_offset: copy.flat_offset,
      len: copy.len,
    });
  }
  if task.plain_window_bytes.is_some() {
    out.digests.extend_from_slice(&scratch.ext_digests);
  }
  Ok(())
}

/// Reads and verifies one non-tight extent through `scratch.read_buf` and appends only the
/// requested `extent.copies` slices into `out.bytes`.
fn verify_non_tight_extent_into_bucket(
  task: &ExtentTask,
  extent: &VerifiedExtent,
  scratch: &mut WorkerReadScratch,
  out: &mut BucketOutput,
) -> Result<(), StoreError> {
  if task.plain_window_bytes.is_some() {
    return Err(StoreError::BadRow);
  }
  let target = scratch
    .read_buf
    .get_mut(..extent.read_len)
    .ok_or(StoreError::BadRow)?;
  read_and_verify_extent(
    &task.reader,
    &task.seal,
    task.durable_end,
    extent,
    target,
    None,
  )?;
  for copy in &extent.copies {
    let end = copy
      .extent_offset
      .checked_add(copy.len)
      .ok_or(StoreError::BadRow)?;
    let slice = target
      .get(copy.extent_offset..end)
      .ok_or(StoreError::BadRow)?;
    let local_offset = out.bytes.len();
    out.bytes.extend_from_slice(slice);
    out.copies.push(ExtentCopy {
      span_index: copy.span_index,
      extent_offset: local_offset,
      flat_offset: copy.flat_offset,
      len: copy.len,
    });
  }
  Ok(())
}

/// Verifies every extent in `task` into ONE contiguous [`VerifiedSlab`], owning
/// [`WorkerReadScratch`] locally so scratch always drops strictly before `task.cancel`, and
/// checking `task.cancel.is_cancelled()` before allocating and before every extent read.
fn verify_bucket_into_slab(task: &ExtentTask) -> Result<(u64, VerifiedSlab), StoreError> {
  if task.cancel.is_cancelled() {
    STORE_PARALLEL_CANCELLED_ABORTS.fetch_add(1, Ordering::Relaxed);
    return Err(StoreError::BadRow);
  }
  let layout = measure_bucket_layout(&task.extents, task.plain_window_bytes)?;
  let mut scratch = WorkerReadScratch::default();
  ensure_exact_scratch(&mut scratch, layout.max_non_tight_read)?;
  let mut out = BucketOutput::with_layout(&layout)?;
  let mut verified_bytes = 0u64;
  for extent in &task.extents {
    if task.cancel.is_cancelled() {
      STORE_PARALLEL_CANCELLED_ABORTS.fetch_add(1, Ordering::Relaxed);
      return Err(StoreError::BadRow);
    }
    let read_bytes = u64::try_from(extent.read_len).map_err(|_| StoreError::BadRow)?;
    if extent.is_tight_contiguous() {
      verify_tight_extent_into_bucket(task, extent, &mut scratch, &mut out)?;
    } else {
      verify_non_tight_extent_into_bucket(task, extent, &mut scratch, &mut out)?;
    }
    verified_bytes = verified_bytes.saturating_add(read_bytes);
  }
  Ok((
    verified_bytes,
    VerifiedSlab {
      bytes: out.bytes,
      copies: out.copies,
      plain_digests: out.digests,
    },
  ))
}

/// Worker closure passed to [`crate::bulk_pool::run_batch`]: verifies every assigned extent into
/// one contiguous slab, drops `WorkerReadScratch`, `reader`, and `_fd_permit` before returning,
/// immediately drops `slab` if cancelled while verifying, and moves `cancel` into
/// [`ExtentTaskResult`] after `slab` so `slab` always drops strictly before `in_flight` decrements.
fn run_extent_task(task: ExtentTask) -> ExtentTaskResult {
  let ran_on = std::thread::current().id();
  let bucket_idx = task.bucket_idx;
  let result = verify_bucket_into_slab(&task);
  let ExtentTask {
    extents,
    reader,
    _fd_permit,
    cancel,
    ..
  } = task;
  drop(reader);
  drop(_fd_permit);
  drop(extents);
  match result {
    Ok((verified_bytes, slab)) if !cancel.is_cancelled() => ExtentTaskResult {
      bucket_idx,
      ran_on,
      verified_bytes,
      slab: Ok(slab),
      _cancel: cancel,
    },
    Ok((_, slab)) => {
      drop(slab);
      STORE_PARALLEL_CANCELLED_ABORTS.fetch_add(1, Ordering::Relaxed);
      ExtentTaskResult {
        bucket_idx,
        ran_on,
        verified_bytes: 0,
        slab: Err(StoreError::BadRow),
        _cancel: cancel,
      }
    }
    Err(error) => ExtentTaskResult {
      bucket_idx,
      ran_on,
      verified_bytes: 0,
      slab: Err(error),
      _cancel: cancel,
    },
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
  #[cfg(test)]
  let _ = THREAD_EXTENT_BYTES.try_with(|cell| cell.set(cell.get().saturating_add(verified_bytes)));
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

/// Admits an inline-only plan (zero disk extents), accounting for both `plan.inline` and any
/// caller-requested `extra_flat_bytes` under `budget`.
fn execute_inline_plan(
  plan: VerifiedReadPlan,
  budget: ParallelReadBudget,
  extra_flat_bytes: usize,
) -> Result<VerifiedBatch, ParallelReadError> {
  let mut charged = u64::try_from(extra_flat_bytes).map_err(|_| StoreError::BadRow)?;
  for span in &plan.inline {
    let len = u64::try_from(span.bytes.len()).map_err(|_| StoreError::BadRow)?;
    charged = charged.checked_add(len).ok_or(StoreError::BadRow)?;
  }
  let guard = ShardBudgetGuard::acquire(budget, charged)?;
  Ok(VerifiedBatch {
    slabs: Vec::new(),
    inline: plan.inline,
    span_ranges: plan.span_ranges,
    total_bytes: plan.total_bytes,
    budget_guard: Some(guard),
    budget_mode: budget,
    charged_bytes: charged,
    flat_precharged_bytes: extra_flat_bytes,
    _local: core::marker::PhantomData,
  })
}

/// Executes an already-planned [`VerifiedReadPlan`] across [`crate::bulk_pool`] helpers under
/// `budget` admission (charging peak memory before cloning extra FDs or allocating slabs),
/// returning a `!Send` [`VerifiedBatch`] carrying its active `ShardBudget` reservation until
/// dropped.
pub(crate) async fn execute_verified_plan(
  plan: VerifiedReadPlan,
  options: ParallelReadOptions,
  budget: ParallelReadBudget,
  extra_flat_bytes: usize,
) -> Result<VerifiedBatch, ParallelReadError> {
  validate_plan_plain_window(&plan.extents, options.plain_window_bytes)?;
  if plan.extents.is_empty() {
    return execute_inline_plan(plan, budget, extra_flat_bytes);
  }
  let base_reader = plan.reader.ok_or(StoreError::BadRow)?;
  let extent_count = plan.extents.len();
  let workers = crate::bulk_pool::worker_count();
  let desired_tasks = if workers == 0 {
    1
  } else {
    extent_count.min(workers)
  };
  let fd_ceiling = derived_parallel_fd_budget(workers).get();
  let permits = FdPermitBatch::try_acquire_up_to(desired_tasks.saturating_sub(1), fd_ceiling);
  let actual_tasks = permits.count().saturating_add(1).min(desired_tasks).max(1);
  let buckets = partition_extents_contiguous(plan.extents, actual_tasks);
  let bucket_count = buckets.len();
  let peak_bytes = estimate_peak_bytes(
    &plan.inline,
    &buckets,
    options.plain_window_bytes,
    extra_flat_bytes,
  )?;
  let guard = ShardBudgetGuard::acquire(budget, peak_bytes)?;
  let (cancel_handle, cancel_guards) = BatchCancelHandle::claim(bucket_count)?;
  let in_flight = InFlightBatchGuard::new(guard, cancel_handle);
  let tasks = build_extent_tasks(
    base_reader,
    plan.seal,
    plan.durable_end,
    options.plain_window_bytes,
    buckets,
    (permits, cancel_guards),
  )?;
  let coordinator_tid = std::thread::current().id();
  let results = crate::bulk_pool::run_batch(tasks, run_extent_task).await;
  let ordered = collect_verified_slabs(results, bucket_count, coordinator_tid)?;
  let held_guard = in_flight.disarm()?;
  Ok(VerifiedBatch {
    slabs: ordered,
    inline: plan.inline,
    span_ranges: plan.span_ranges,
    total_bytes: plan.total_bytes,
    budget_guard: held_guard,
    budget_mode: budget,
    charged_bytes: peak_bytes,
    flat_precharged_bytes: extra_flat_bytes,
    _local: core::marker::PhantomData,
  })
}

/// Reassembles completed [`ExtentTaskResult`] entries into deterministic `0..bucket_count` slab
/// order, dropping every `_cancel` [`HelperCancelGuard`] before returning so `in_flight` settles
/// to `0` prior to [`InFlightBatchGuard::disarm`], failing closed on the first verification error,
/// and recording batch non-vacuity counters.
fn collect_verified_slabs(
  results: Vec<ExtentTaskResult>,
  bucket_count: usize,
  coordinator_tid: ThreadId,
) -> Result<Vec<VerifiedSlab>, ParallelReadError> {
  let mut slots: Vec<Option<VerifiedSlab>> = Vec::with_capacity(bucket_count);
  slots.resize_with(bucket_count, || None);
  let mut verified_bytes = 0u64;
  let mut worker_tids = Vec::with_capacity(results.len());
  for result in results {
    let ExtentTaskResult {
      bucket_idx,
      ran_on,
      verified_bytes: bytes,
      slab,
      _cancel,
    } = result;
    worker_tids.push(ran_on);
    verified_bytes = verified_bytes.saturating_add(bytes);
    let slab = slab?;
    let slot = slots.get_mut(bucket_idx).ok_or(StoreError::BadRow)?;
    *slot = Some(slab);
    drop(_cancel);
  }
  let mut ordered = Vec::with_capacity(bucket_count);
  for slot in slots {
    ordered.push(slot.ok_or(StoreError::BadRow)?);
  }
  record_batch_metrics(verified_bytes, coordinator_tid, &worker_tids);
  Ok(ordered)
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
  let max_extent =
    resolve_max_extent_bytes(requested_total, crate::bulk_pool::worker_count(), options)?;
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
  let max_extent =
    resolve_max_extent_bytes(requested_total, crate::bulk_pool::worker_count(), options)?;
  let plan = disk
    .plan_verified_spans(places, max_bytes, max_extent)
    .await?;
  let extra_flat = if plan.extents.len() <= 1 && plan.inline.is_empty() {
    0
  } else {
    plan.total_bytes
  };
  let batch = execute_verified_plan(plan, options, budget, extra_flat).await?;
  batch.into_flat_chunks()
}

/// Cached host effective memory capacity (`min(memory.total, OS/cgroup/rlimit bound)`, §4.2),
/// queried once at first off-shard read and constant for the life of the process.
fn cached_effective_memory_bytes() -> u64 {
  static EFFECTIVE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
  *EFFECTIVE.get_or_init(|| {
    let facts = slates_machine::facts::Facts::query();
    crate::config::effective_capacity(&facts.memory).get()
  })
}

/// Derived memory cap for off-shard / pre-`state::install` parallel payload reads when no
/// shard-local `ShardBudget` is installed on the calling thread: `min(max_extent * max(1, workers)
/// * INBOX_SLOTS, reserve_per_shard(effective_capacity, max(1, workers)))` (R3).
fn derived_off_shard_cap(max_extent: usize, workers: usize) -> Derived<u64> {
  derived!(
    {
      let active = workers.max(1);
      let worker_window = u64::try_from(
        max_extent
          .saturating_mul(active)
          .saturating_mul(crate::bulk_pool::INBOX_SLOTS),
      )
      .unwrap_or(u64::MAX);
      let shard_share = crate::config::reserve_per_shard(
        cached_effective_memory_bytes(),
        u64::try_from(active).unwrap_or(1),
      )
      .get();
      if shard_share == 0 {
        worker_window
      } else {
        worker_window.min(shard_share)
      }
    },
    "min(max_extent * max(1, workers) * bulk_pool::INBOX_SLOTS, reserve_per_shard(config::effective_capacity, max(1, workers)))",
    [
      "derived_extent_bytes",
      "bulk_pool::worker_count",
      "bulk_pool::INBOX_SLOTS",
      "config::effective_capacity",
      "config::reserve_per_shard",
    ]
  )
}

/// Verifies whole-payload plain BLAKE3 against `identity`, offloading to a parked `BulkPool`
/// helper when available or pacing cooperatively on-shard when `workers == 0` (R8, R9).
async fn verify_whole_payload_identity(
  data: Vec<u8>,
  identity: Identity,
  chunk_bytes: usize,
) -> Option<Vec<u8>> {
  if crate::bulk_pool::worker_count() > 0 {
    let (matches, data) =
      crate::bulk_pool::spawn_job(move || (*blake3::hash(&data).as_bytes() == identity, data))
        .join()
        .await?;
    return matches.then_some(data);
  }
  let step = chunk_bytes.max(PIECE_BYTES);
  let mut hasher = blake3::Hasher::new();
  let mut chunks = data.chunks(step).peekable();
  while let Some(chunk) = chunks.next() {
    hasher.update(chunk);
    if chunks.peek().is_some() && slates_rt::futures::current_task().is_some() {
      slates_rt::futures::yield_now().await;
    }
  }
  (*hasher.finalize().as_bytes() == identity).then_some(data)
}

/// Appends up to `remaining` bytes of `piece` onto `bytes`, returning the non-zero byte count
/// appended (`None` if `piece` is empty or arithmetic overflows).
fn append_piece_slice(bytes: &mut Vec<u8>, piece: &[u8], remaining: u64) -> Option<u64> {
  if piece.is_empty() {
    return None;
  }
  let want = usize::try_from(remaining).ok()?;
  let taken = piece.get(..want.min(piece.len()))?;
  bytes.extend_from_slice(taken);
  u64::try_from(taken.len()).ok()
}

/// Streaming piecewise fallback invoked strictly when [`read_keyed_payload`] hits `OverBudget`,
/// `len > u32::MAX`, or `StoreError::Sizing`, fetching the first piece before reserving `len`
/// bytes so missing or wrong-length payloads return `None` with zero allocation.
async fn read_keyed_payload_piecewise(
  disk: &StoreHandle,
  identity: Identity,
  len: u64,
  chunk_bytes: usize,
) -> Option<Vec<u8>> {
  let len_usize = usize::try_from(len).ok()?;
  let first = disk.piece(identity, len, 0).await.ok()??;
  if first.is_empty() {
    return None;
  }
  let mut bytes = Vec::new();
  bytes.try_reserve_exact(len_usize).ok()?;
  let mut offset = append_piece_slice(&mut bytes, &first, len)?;
  while offset < len {
    let piece = disk.piece(identity, len, offset).await.ok()??;
    let added = append_piece_slice(&mut bytes, &piece, len.saturating_sub(offset))?;
    offset = offset.saturating_add(added);
  }
  verify_whole_payload_identity(bytes, identity, chunk_bytes).await
}

/// Selects the concrete admission budget for [`read_keyed_payload`]: live shard `ShardBudget`
/// when on a shard thread (checked read-only via `state::has_state()` with zero post-borrow
/// hooks), or [`derived_off_shard_cap`] off-shard / pre-`state::install`.
fn keyed_payload_budget(max_extent: usize, workers: usize) -> ParallelReadBudget {
  if crate::state::has_state() {
    ParallelReadBudget::Shard
  } else {
    ParallelReadBudget::Cap(derived_off_shard_cap(max_extent, workers).get())
  }
}

/// Flattens `batch` and confirms whole-payload plain BLAKE3 identity (reusing the fused single-
/// extent digest when present, otherwise offloading whole-payload BLAKE3 through `BulkPool`).
///
/// Propagates `Err(ParallelReadError)` from [`VerifiedBatch::into_flat_chunks`] (after `batch` has
/// dropped its slabs and released its `ShardBudget` reservation) so [`read_keyed_payload`] falls
/// back cleanly to [`read_keyed_payload_piecewise`] on `OverBudget` or `StoreError::Sizing`.
async fn finish_keyed_payload_batch(
  batch: VerifiedBatch,
  identity: Identity,
  (len_usize, max_extent, fused_single): (usize, usize, bool),
) -> Result<Option<Vec<u8>>, ParallelReadError> {
  let fused_digest = fused_single
    .then(|| {
      batch
        .slabs
        .first()
        .and_then(|slab| slab.plain_digests.first().copied())
    })
    .flatten();
  let flat = batch.into_flat_chunks()?;
  if flat.data.len() != len_usize {
    return Ok(None);
  }
  let verified = match fused_digest {
    Some(actual) => (actual == identity).then_some(flat.data),
    None => verify_whole_payload_identity(flat.data, identity, max_extent).await,
  };
  Ok(verified)
}

/// Executes the parallel path for [`read_keyed_payload`]: plans on `StoreOwner`, verifies extents
/// under concrete budget admission, flattens the [`VerifiedBatch`], and confirms whole-payload
/// plain BLAKE3 identity, propagating `OverBudget` and `StoreError::Sizing` from all three stages
/// to the single piecewise fallback handler in [`read_keyed_payload`].
async fn read_keyed_payload_parallel(
  disk: &StoreHandle,
  identity: Identity,
  len: u64,
  (len_usize, workers, max_extent): (usize, usize, usize),
) -> Result<Option<Vec<u8>>, ParallelReadError> {
  let Some(plan) = disk
    .plan_payload_span(identity, len, (0, len), max_extent)
    .await?
  else {
    return Ok(None);
  };
  let budget = keyed_payload_budget(max_extent, workers);
  let fused_single = len_usize <= max_extent && plan.inline.is_empty() && plan.extents.len() == 1;
  let options = ParallelReadOptions {
    max_extent_bytes: Some(max_extent),
    plain_window_bytes: fused_single.then_some(max_extent),
  };
  let extra_flat = if plan.extents.len() <= 1 && plan.inline.is_empty() {
    0
  } else {
    plan.total_bytes
  };
  let batch = execute_verified_plan(plan, options, budget, extra_flat).await?;
  finish_keyed_payload_batch(batch, identity, (len_usize, max_extent, fused_single)).await
}

/// Reads an entire landed payload `(identity, len)` via [`StoreHandle::plan_payload_span`] (O(1)
/// missing / wrong-length rejection with zero disk I/O) and the parallel verified extent reader
/// under concrete budget admission, falling back piecewise on `OverBudget`, `len > u32::MAX`, or
/// `StoreError::Sizing` (across planning, execution, and flattening), and confirms its
/// whole-payload 256-bit plain BLAKE3 matches `identity` (`vcs_store::keyed_bytes`).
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
  let max_extent = derived_extent_bytes(len, workers, None).ok()?.get();
  if len > u64::from(u32::MAX) {
    return read_keyed_payload_piecewise(disk, identity, len, max_extent).await;
  }
  match read_keyed_payload_parallel(disk, identity, len, (len_usize, workers, max_extent)).await {
    Ok(bytes) => bytes,
    Err(
      ParallelReadError::OverBudget { .. }
      | ParallelReadError::Owner(OwnerError::Store(StoreError::Sizing(_)))
      | ParallelReadError::Store(StoreError::Sizing(_)),
    ) => {
      record_budget_fallback();
      read_keyed_payload_piecewise(disk, identity, len, max_extent).await
    }
    Err(_) => None,
  }
}

/// RAII guard binding `TEST_ACTIVE_CLONED_FDS` on the calling shard thread to a dedicated
/// `&'static PaddedAtomicUsize` counter for the duration of a test, isolating FD permit ceiling
/// and zero-leak checks from unrelated concurrent test threads (e.g. `repository::hg_push`).
#[cfg(test)]
pub(crate) struct ScopedTestFdCounter {
  previous: Option<&'static PaddedAtomicUsize>,
}

#[cfg(test)]
impl ScopedTestFdCounter {
  /// Installs `counter` as the calling thread's FD permit counter until dropped.
  pub(crate) fn install(counter: &'static PaddedAtomicUsize) -> Self {
    let previous = TEST_ACTIVE_CLONED_FDS.with(|cell| cell.replace(Some(counter)));
    Self { previous }
  }
}

#[cfg(test)]
impl Drop for ScopedTestFdCounter {
  fn drop(&mut self) {
    let _ = TEST_ACTIVE_CLONED_FDS.try_with(|cell| cell.set(self.previous));
  }
}

#[cfg(test)]
mod tests {
  use std::path::Path;
  use std::sync::atomic::{AtomicBool, Ordering};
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

  /// Test-only spin/yield lock serializing `parallel_read` unit tests that observe process-global
  /// counters (`ACTIVE_CLONED_FDS`, `STORE_PARALLEL_EXTENT_BYTES`, `CANCEL_SLOTS`) without using
  /// `std::sync::Mutex` (`clippy::disallowed_types`, R2).
  static TEST_GLOBAL_LOCK: AtomicBool = AtomicBool::new(false);

  struct GlobalReadTestGuard;

  impl GlobalReadTestGuard {
    fn acquire() -> Self {
      let mut spins = 0u32;
      while TEST_GLOBAL_LOCK
        .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
      {
        spins = spins.saturating_add(1);
        if spins < 64 {
          std::thread::yield_now();
        } else {
          std::thread::park_timeout(std::time::Duration::from_millis(1));
        }
      }
      Self
    }
  }

  impl Drop for GlobalReadTestGuard {
    fn drop(&mut self) {
      TEST_GLOBAL_LOCK.store(false, Ordering::Release);
    }
  }

  /// Thread-local extent bytes verified by `parallel_read` on the calling coordinator thread.
  fn thread_extent_bytes() -> u64 {
    THREAD_EXTENT_BYTES.with(core::cell::Cell::get)
  }

  /// Thread-local piecewise fallbacks triggered by `read_keyed_payload` on the calling thread.
  fn thread_budget_fallbacks() -> u64 {
    THREAD_BUDGET_FALLBACKS.with(core::cell::Cell::get)
  }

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
    Fut: core::future::Future<Output = R> + 'static,
  {
    let shard = runtime.shard_ids()[0];
    let (tx, rx) = std::sync::mpsc::channel();
    runtime
      .spawn_on(shard, async move {
        let task = slates_rt::futures::spawn(async move {
          crate::bulk_pool::install(pool_end);
          let result = body().await;
          crate::bulk_pool::install(None);
          let _ = tx.send(result);
        })
        .expect("spawn local task on shard 0");
        slates_rt::futures::detach(task).expect("detach local task on shard 0");
      })
      .expect("spawn task on shard 0");
    rx.recv_timeout(std::time::Duration::from_secs(30))
      .expect("shard task completes")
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
    let _serial = GlobalReadTestGuard::acquire();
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
    let _serial = GlobalReadTestGuard::acquire();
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

  /// W13-1 Done-When #3 (Non-Vacuity & FD Permit Hygiene): Do: run 16 repeated multi-extent
  /// parallel batches over a real `StoreOwner` + 6-helper `BulkPool` under an isolated
  /// `ScopedTestFdCounter`.
  /// Expect: `thread_extent_bytes()` equals exact `16 * 3 MiB`, `STORE_PARALLEL_EXTENT_BYTES`
  /// advances by `>= 16 * 3 MiB`, `STORE_PARALLEL_EXTENT_BATCHES >= 16`,
  /// `STORE_PARALLEL_HELPERS_MAX >= 2`, and zero leaked cloned FD permits (the isolated
  /// `ScopedTestFdCounter` returns to its pre-run baseline).
  #[test]
  fn non_vacuity_counters_and_zero_fd_leaks_across_repeated_batches() {
    let _serial = GlobalReadTestGuard::acquire();
    static TEST_FDS: PaddedAtomicUsize = PaddedAtomicUsize::new();
    let store = TestStore::start("w13-fd-hygiene");
    let disk = store.handle();
    let mut pool = BulkPool::start_with(
      derived!(6usize, "test worker count", ["test"]),
      derived!(32usize, "test waiter bound", ["test"]),
    );
    let runtime = test_runtime(1);

    let (thread_bytes_delta, bytes_delta, batches_delta, helpers_max, active_before, active_after) =
      run_on_shard(&runtime, pool.end(), move || async move {
        let _fd_scope = ScopedTestFdCounter::install(&TEST_FDS);
        let len = PIECE_BYTES * 48; // 3 MiB across 48 blocks -> 12+ extents across 6 helpers.
        let bytes = deterministic_payload(len, 303);
        let id = land_payload(&disk, 1, bytes).await;
        let cap = 32 * 1024 * 1024;
        let opts = ParallelReadOptions {
          max_extent_bytes: Some(PIECE_BYTES * 4),
          plain_window_bytes: Some(PIECE_BYTES * 4),
        };
        let active_before = TEST_FDS.load(Ordering::Acquire);
        let thread_before = thread_extent_bytes();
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

        let active_after = TEST_FDS.load(Ordering::Acquire);
        let thread_after = thread_extent_bytes();
        let bytes_after = STORE_PARALLEL_EXTENT_BYTES.load(Ordering::Relaxed);
        let batches_after = STORE_PARALLEL_EXTENT_BATCHES.load(Ordering::Relaxed);
        let helpers_max = STORE_PARALLEL_HELPERS_MAX.load(Ordering::Relaxed);
        (
          thread_after.saturating_sub(thread_before),
          bytes_after.saturating_sub(bytes_before),
          batches_after.saturating_sub(batches_before),
          helpers_max,
          active_before,
          active_after,
        )
      });

    runtime.shutdown().expect("test runtime shuts down");
    pool.stop();

    assert_eq!(
      thread_bytes_delta,
      (PIECE_BYTES * 48 * 16) as u64,
      "thread-local verified extent bytes must equal exact 16 * 3 MiB"
    );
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
      active_after, active_before,
      "zero leaked cloned FD permits across 16 repeated 6-helper parallel batches"
    );
  }

  /// W13-1 R8 inline fallback & `ShardBudget` admission/refusal test: Do: execute a multi-extent
  /// read with `BulkPool` disabled (`workers == 0`), verify exact output parity, and verify
  /// `OverBudget` refusal before allocation when `budget < needed`.
  #[test]
  fn r8_inline_fallback_and_over_budget_refusal_before_alloc() {
    let _serial = GlobalReadTestGuard::acquire();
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
    let _serial = GlobalReadTestGuard::acquire();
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
        // Verify VerifiedBatch holds ShardBudget while alive (P4) and releases exact credit on drop.
        let held_batch = read_verified_spans(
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
        .expect("live shard budget admits batch");
        let while_batch_alive = crate::state::with_state(|state| state.store.admittable()).unwrap();
        assert!(
          while_batch_alive < before,
          "VerifiedBatch must retain ShardBudget while slabs stay alive"
        );
        let flat = held_batch.into_flat_chunks().expect("flatten held batch");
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

        // Deterministic deferred-release state-machine check on the live ShardState (zero OS
        // warm-cache scheduling race): while even 1 HelperCancelGuard remains live, ShardBudget
        // MUST stay charged; the moment the last guard drops, credit restores cleanly.
        let det_charge = u64::try_from(PIECE_BYTES * 4).unwrap();
        let det_guard = ShardBudgetGuard::acquire(ParallelReadBudget::Shard, det_charge).unwrap();
        let (det_cancel, mut det_helpers) = BatchCancelHandle::claim(2).unwrap();
        let det_in_flight = InFlightBatchGuard::new(det_guard, det_cancel);
        assert_eq!(
          crate::state::with_state(|state| state.store.admittable()).unwrap(),
          before - det_charge
        );
        drop(det_in_flight);
        assert!(det_helpers.iter().all(HelperCancelGuard::is_cancelled));
        assert_eq!(pending_cancelled_count(), 1);
        assert_eq!(
          crate::state::with_state(|state| state.store.admittable()).unwrap(),
          before - det_charge,
          "dropping InFlightBatchGuard must NOT release ShardBudget while 2 helpers remain live"
        );
        let _ = det_helpers.pop();
        assert_eq!(
          crate::state::with_state(|state| state.store.admittable()).unwrap(),
          before - det_charge,
          "budget must stay charged while 1 of 2 helpers remains live"
        );
        drop(det_helpers);
        assert_eq!(
          crate::state::with_state(|state| state.store.admittable()).unwrap(),
          before,
          "exact ShardBudget credit must restore on next state borrow once all helpers drop"
        );
        assert_eq!(pending_cancelled_count(), 0);

        // Live BulkPool + slates-rt waker cancellation check: dispatch a real 8 MiB planned read,
        // drop the future after the first poll, drain any parked helpers cleanly, and verify exact
        // ShardBudget and FD-permit restoration regardless of scheduler speed.
        static LIVE_BUDGET_FDS: PaddedAtomicUsize = PaddedAtomicUsize::new();
        let _fd_scope = ScopedTestFdCounter::install(&LIVE_BUDGET_FDS);
        assert!(
          crate::bulk_pool::worker_count() > 0,
          "audit_daemon_stored must run with BulkPool helpers active"
        );
        let cancel_len = PIECE_BYTES * 128; // 8 MiB across 128 x 64 KiB extents.
        let cancel_bytes = deterministic_payload(cancel_len, 709);
        let cancel_id = land_payload(&disk, 2, cancel_bytes).await;
        let before_cancel = crate::state::with_state(|state| state.store.admittable()).unwrap();
        let active_fds_before = LIVE_BUDGET_FDS.load(Ordering::Acquire);
        let plan = disk
          .plan_verified_spans(
            vec![Place {
              payload: cancel_id,
              offset: 0,
              len: cancel_len as u64,
            }],
            cancel_len as u64,
            PIECE_BYTES,
          )
          .await
          .unwrap();
        assert_eq!(plan.extents.len(), 128);
        {
          let mut fut = Box::pin(execute_verified_plan(
            plan,
            ParallelReadOptions::default(),
            ParallelReadBudget::Shard,
            0,
          ));
          let first_poll =
            core::future::poll_fn(|cx| core::task::Poll::Ready(fut.as_mut().poll(cx))).await;
          if matches!(first_poll, core::task::Poll::Pending) {
            let while_in_flight =
              crate::state::with_state(|state| state.store.admittable()).unwrap();
            assert!(
              while_in_flight < before_cancel,
              "ShardBudget must stay charged while BulkPool helpers are in flight"
            );
          }
          drop(fut);
        }
        while pending_cancelled_count() > 0 {
          let _ = crate::state::with_state(|_| ());
          if pending_cancelled_count() > 0 {
            slates_rt::futures::yield_now().await;
          }
        }
        let after_settled = crate::state::with_state(|state| state.store.admittable()).unwrap();
        assert_eq!(
          after_settled, before_cancel,
          "exact ShardBudget credit must be restored once cancelled helpers settle"
        );
        assert_eq!(
          LIVE_BUDGET_FDS.load(Ordering::Acquire),
          active_fds_before,
          "all cloned FD permits must return to baseline once helpers settle"
        );
        true
      },
      std::time::Duration::from_nanos(10 * crate::daemon::LIVENESS_BUDGET_NS),
    );
    assert!(completed, "live shard budget test completed");
  }

  /// W13-1 R1 Blocker 1 (red-first): Do: (a) read a 10 MiB (`40 * 256 KiB`) payload with 13
  /// helpers, `max_extent_bytes: None`, and `plain_window_bytes: Some(262_144)`; (b) read a
  /// non-tight span (`offset: 100, len: 500` on `1000 B`) with `plain_window_bytes: Some(500)`;
  /// (c) pass incompatible explicit `max_extent_bytes: Some(PIECE_BYTES * 3)` with
  /// `plain_window_bytes: Some(PIECE_BYTES * 4)`.
  /// Expect: (a) exact 40 window digests matching independent `blake3::hash`; (b) and (c) refuse
  /// `ParallelReadError::Store(StoreError::BadRow)`.
  #[test]
  fn r1_b1_fused_plain_window_10mib_13_workers_and_non_tight_refusal() {
    let _serial = GlobalReadTestGuard::acquire();
    let store = TestStore::start("w13-r1-b1-window");
    let disk = store.handle();
    let workers = 13usize;
    let mut pool = BulkPool::start_with(
      derived!(
        workers,
        "13 helpers for 10 MiB window alignment test",
        ["test"]
      ),
      derived!(32usize, "test waiter bound", ["test"]),
    );
    let runtime = test_runtime(1);

    run_on_shard(&runtime, pool.end(), move || async move {
      let window_bytes = 262_144usize;
      let total_len = 40 * window_bytes; // 10 MiB = 40 * 256 KiB
      let (id_10m, expected_digests) = land_large_sliced_payload(&disk, 1, total_len, 5_151).await;
      assert_eq!(expected_digests.len(), 40);

      let cap = (total_len as u64) * 4;
      let batch = read_verified_spans(
        &disk,
        vec![Place {
          payload: id_10m,
          offset: 0,
          len: total_len as u64,
        }],
        total_len as u64,
        ParallelReadOptions {
          max_extent_bytes: None,
          plain_window_bytes: Some(window_bytes),
        },
        ParallelReadBudget::Cap(cap),
      )
      .await
      .expect("10 MiB 13-worker fused 256 KiB read succeeds");
      let got_digests: Vec<Identity> = batch
        .slabs
        .iter()
        .flat_map(|slab| slab.plain_digests.iter().copied())
        .collect();
      assert_eq!(
        got_digests.len(),
        40,
        "10 MiB payload must yield exactly 40 fused 256 KiB digests"
      );
      assert_eq!(
        got_digests, expected_digests,
        "fused 256 KiB digests must match window-by-window blake3::hash"
      );

      // (b) Non-tight span (offset: 100, len: 500 on 1000 B) with plain_window_bytes: Some(500).
      let small = deterministic_payload(1_000, 5_152);
      let small_id = land_payload(&disk, 2, small).await;
      let non_tight_err = read_verified_spans(
        &disk,
        vec![Place {
          payload: small_id,
          offset: 100,
          len: 500,
        }],
        500,
        ParallelReadOptions {
          max_extent_bytes: None,
          plain_window_bytes: Some(500),
        },
        ParallelReadBudget::Cap(cap),
      )
      .await
      .unwrap_err();
      assert!(
        matches!(non_tight_err, ParallelReadError::Store(StoreError::BadRow)),
        "non-tight plain_window span must refuse BadRow, got {non_tight_err:?}"
      );

      // (c) Incompatible explicit max_extent_bytes with plain_window_bytes.
      let incompat_err = read_verified_spans(
        &disk,
        vec![Place {
          payload: id_10m,
          offset: 0,
          len: total_len as u64,
        }],
        total_len as u64,
        ParallelReadOptions {
          max_extent_bytes: Some(PIECE_BYTES * 3),
          plain_window_bytes: Some(PIECE_BYTES * 4),
        },
        ParallelReadBudget::Cap(cap),
      )
      .await
      .unwrap_err();
      assert!(
        matches!(incompat_err, ParallelReadError::Store(StoreError::BadRow)),
        "incompatible explicit max_extent_bytes must refuse BadRow, got {incompat_err:?}"
      );
    });

    runtime.shutdown().expect("test runtime shuts down");
    pool.stop();
  }

  /// W13-1 R1 Blocker 4 (red-first, multi-thread safe): Do: dispatch 12 concurrent multi-extent
  /// parallel reads simultaneously across a 6-helper `BulkPool` (`derived_fd_ceiling = 6 * 2 = 12`),
  /// sampling an isolated `ScopedTestFdCounter` during the burst, then saturate `FdPermitBatch` to
  /// `ceiling` and verify smooth degradation to 1 FD (`base_reader` only) plus `build_extent_tasks`
  /// refusing to clone without a permit.
  /// Expect: `peak_active <= ceiling` (never unbounded `12 * 5 = 60`), every task returns
  /// byte-exact data, and the isolated `ScopedTestFdCounter` returns to its pre-test baseline with
  /// zero leaks.
  #[test]
  fn r1_b4_concurrent_parallel_reads_stay_within_derived_fd_ceiling() {
    let _serial = GlobalReadTestGuard::acquire();
    static R1_B4_FDS: PaddedAtomicUsize = PaddedAtomicUsize::new();
    let store = TestStore::start("w13-r1-b4-fds");
    let disk = store.handle();
    let workers = 6usize;
    let ceiling = derived_parallel_fd_budget(workers).get();
    let mut pool = BulkPool::start_with(
      derived!(workers, "6 helpers for concurrent FD bound test", ["test"]),
      derived!(64usize, "test waiter bound", ["test"]),
    );
    let runtime = test_runtime(1);

    let (peak_active, active_before, active_after) =
      run_on_shard(&runtime, pool.end(), move || async move {
        let _fd_scope = ScopedTestFdCounter::install(&R1_B4_FDS);
        let total_len = PIECE_BYTES * 64; // 4 MiB across 64 x 64 KiB extents.
        let payload = deterministic_payload(total_len, 6_161);
        let id = land_payload(&disk, 1, payload.clone()).await;
        let cap = (total_len as u64) * 4;
        let expected_hash = *blake3::hash(&payload).as_bytes();

        let active_before = R1_B4_FDS.load(Ordering::Acquire);
        let concurrent = 12usize;
        let (done_tx, mut done_rx) =
          slates_rt::sync::channel_with::<Identity>(concurrent, concurrent).expect("done channel");
        let mut tasks = Vec::with_capacity(concurrent);
        for _ in 0..concurrent {
          let handle = disk.clone();
          let tx = done_tx.clone();
          tasks.push(
            slates_rt::futures::spawn(async move {
              let flat = read_places_flat(
                &handle,
                vec![Place {
                  payload: id,
                  offset: 0,
                  len: total_len as u64,
                }],
                total_len as u64,
                ParallelReadOptions {
                  max_extent_bytes: Some(PIECE_BYTES * 2),
                  plain_window_bytes: None,
                },
                ParallelReadBudget::Cap(cap),
              )
              .await
              .unwrap();
              let _ = tx.try_send(*blake3::hash(&flat.data).as_bytes());
            })
            .expect("spawn concurrent parallel read task"),
          );
        }
        // Sample isolated R1_B4_FDS permits while concurrent tasks execute across BulkPool.
        let mut peak_active = R1_B4_FDS.load(Ordering::Acquire);
        for _ in 0..32 {
          peak_active = peak_active.max(R1_B4_FDS.load(Ordering::Acquire));
          slates_rt::futures::yield_now().await;
        }
        for _ in 0..concurrent {
          let got = done_rx.recv().await.expect("concurrent task completes");
          peak_active = peak_active.max(R1_B4_FDS.load(Ordering::Acquire));
          assert_eq!(got, expected_hash);
        }
        for task in tasks {
          slates_rt::futures::join(task)
            .await
            .expect("join concurrent task");
        }
        drop(done_tx);
        drop(done_rx);

        // Explicitly saturate all FD permits up to `ceiling` and verify a multi-extent read
        // degrades smoothly to 1 FD (`base_reader` only) without exceeding `ceiling` or failing.
        let fill = ceiling.saturating_sub(active_before);
        let held_permits = FdPermitBatch::try_acquire_up_to(fill, ceiling);
        assert_eq!(held_permits.count(), fill);
        let saturated = read_places_flat(
          &disk,
          vec![Place {
            payload: id,
            offset: 0,
            len: total_len as u64,
          }],
          total_len as u64,
          ParallelReadOptions {
            max_extent_bytes: Some(PIECE_BYTES * 2),
            plain_window_bytes: None,
          },
          ParallelReadBudget::Cap(cap),
        )
        .await
        .expect("saturated FD permits must degrade cleanly to 1 FD");
        assert_eq!(*blake3::hash(&saturated.data).as_bytes(), expected_hash);
        assert_eq!(R1_B4_FDS.load(Ordering::Acquire), ceiling);
        drop(held_permits);

        // Verify structurally that `build_extent_tasks` refuses to clone a descriptor without a
        // held `FdPermit`.
        let plan = disk
          .plan_verified_spans(
            vec![Place {
              payload: id,
              offset: 0,
              len: total_len as u64,
            }],
            total_len as u64,
            PIECE_BYTES * 2,
          )
          .await
          .unwrap();
        let buckets = partition_extents_contiguous(plan.extents, 2);
        assert_eq!(buckets.len(), 2);
        let (cancel, guards) = BatchCancelHandle::claim(2).unwrap();
        let zero_permits = FdPermitBatch::try_acquire_up_to(0, ceiling);
        let err = build_extent_tasks(
          plan.reader.expect("reader"),
          plan.seal,
          plan.durable_end,
          None,
          buckets,
          (zero_permits, guards),
        )
        .err()
        .expect("build_extent_tasks must refuse cloning without a held FdPermit");
        assert!(matches!(err, ParallelReadError::Store(StoreError::BadRow)));
        drop(cancel);

        let active_after = R1_B4_FDS.load(Ordering::Acquire);
        (peak_active, active_before, active_after)
      });

    runtime.shutdown().expect("test runtime shuts down");
    pool.stop();

    assert_eq!(
      active_after, active_before,
      "zero leaked cloned FD permits after concurrent burst"
    );
    assert!(
      peak_active <= ceiling,
      "concurrent parallel reads exceeded derived FD permit ceiling: peak_active={peak_active}, ceiling={ceiling}"
    );
  }

  /// W13-1 R1 Blocker 5 (red-first, multi-thread safe): Do: (a) call `plan_payload_span` and
  /// `read_keyed_payload` with a wrong length on a landed multi-piece payload and verify `Ok(None)`
  /// / `None` with ZERO disk extent bytes read; (b) on a live daemon shard, drain `ShardBudget`
  /// below the payload size and call `read_keyed_payload`.
  /// Expect: (a) `plan_payload_span -> Ok(None)` and `read_keyed_payload -> None` with
  /// `thread_extent_bytes()` delta == 0 and `take_read_waits().disk_ns == 0`; (b) `Some(expected)`
  /// via piecewise budget fallback (`thread_budget_fallbacks()` advances by 1) matching prior
  /// `disk.piece` behavior.
  #[test]
  fn r1_b5_keyed_payload_wrong_len_zero_io_and_over_budget_falls_back() {
    let _serial = GlobalReadTestGuard::acquire();
    let (_store, daemon) = crate::test_store::audit_daemon_stored();
    let completed = crate::test_store::run_on_first(
      &daemon,
      || async move {
        let disk = crate::state::with_state(|state| state.vcs_disk.clone())
          .flatten()
          .expect("daemon has vcs_disk");
        let len = PIECE_BYTES * 4 + 321;
        let bytes = deterministic_payload(len, 8_181);
        let id = land_payload(&disk, 1, bytes.clone()).await;

        // (a) Wrong length rejects in O(1) via `plan_payload_span -> Ok(None)` with zero disk I/O.
        let wrong_u64 = (PIECE_BYTES * 2) as u64;
        assert!(
          disk
            .plan_payload_span(id, wrong_u64, (0, wrong_u64), PIECE_BYTES)
            .await
            .expect("plan_payload_span succeeds")
            .is_none(),
          "plan_payload_span must reject wrong length in O(1) with Ok(None)"
        );
        let _ = slates_store::owner::take_read_waits();
        let extent_bytes_before = thread_extent_bytes();
        let wrong_len = read_keyed_payload(&disk, id, wrong_u64).await;
        let extent_bytes_after = thread_extent_bytes();
        let waits = slates_store::owner::take_read_waits();
        assert_eq!(wrong_len, None, "wrong length must return None");
        assert_eq!(
          extent_bytes_after, extent_bytes_before,
          "wrong-length read_keyed_payload must verify zero extent bytes on this thread"
        );
        assert_eq!(
          waits.disk_ns, 0,
          "wrong-length read_keyed_payload must perform zero owner disk reads (waits={waits:?})"
        );

        // (b) Under ShardBudget pressure, read_keyed_payload must still return Some(bytes) and
        // count the piecewise budget fallback.
        let before = crate::state::with_state(|state| state.store.admittable()).unwrap();
        let fallbacks_before = STORE_PARALLEL_BUDGET_FALLBACKS.load(Ordering::Relaxed);
        let thread_fallbacks_before = thread_budget_fallbacks();
        let drain = before.saturating_sub((PIECE_BYTES / 2) as u64);
        let held = crate::state::with_state(|state| state.store.reserve(drain))
          .unwrap()
          .expect("drain shard budget");
        let got = read_keyed_payload(&disk, id, len as u64).await;
        let _ = crate::state::with_state(|state| state.store.budget.release(held));
        assert_eq!(
          got,
          Some(bytes),
          "read_keyed_payload must preserve keyed_bytes equivalence under ShardBudget pressure"
        );
        let fallbacks_after = STORE_PARALLEL_BUDGET_FALLBACKS.load(Ordering::Relaxed);
        assert!(
          fallbacks_after > fallbacks_before,
          "OverBudget fallback must advance STORE_PARALLEL_BUDGET_FALLBACKS"
        );
        assert_eq!(
          thread_budget_fallbacks(),
          thread_fallbacks_before.saturating_add(1),
          "OverBudget fallback must advance this thread's fallback counter by 1"
        );
        let after = crate::state::with_state(|state| state.store.admittable()).unwrap();
        assert_eq!(after, before, "shard budget restored cleanly");

        // (c) Multi-extent payload (> max_extent) exercises BulkPool-offloaded whole-payload
        // BLAKE3 verification cleanly on a live shard.
        let multi_len = PIECE_BYTES * 40 + 777; // > 2 MiB max_extent
        let multi_bytes = deterministic_payload(multi_len, 8_182);
        let multi_id = land_payload(&disk, 2, multi_bytes.clone()).await;
        let multi_got = read_keyed_payload(&disk, multi_id, multi_len as u64).await;
        assert_eq!(multi_got, Some(multi_bytes));
        let after_multi = crate::state::with_state(|state| state.store.admittable()).unwrap();
        assert_eq!(
          after_multi, before,
          "multi-extent keyed payload must restore exact shard budget"
        );
        true
      },
      std::time::Duration::from_nanos(10 * crate::daemon::LIVENESS_BUDGET_NS),
    );
    assert!(completed, "r1_b5 test completed");
  }

  /// W13-1 R2 Blocker 1 (red-first): Do: invoke `execute_verified_plan` `MAX_CANCEL_SLOTS + 4`
  /// times with 1 valid extent and `reader: None` (forcing an early `?` error), then run a valid
  /// parallel read on the same process.
  /// Expect: every malformed call refuses `StoreError::BadRow` (never leaking a `BatchCancelSlot`
  /// into `StoreError::Sizing("parallel read cancel slots exhausted")`), and the subsequent valid
  /// `read_places_flat` succeeds with exact bytes.
  #[test]
  fn r2_b1_early_err_in_execute_verified_plan_never_leaks_cancel_slots() {
    let _serial = GlobalReadTestGuard::acquire();
    let store = TestStore::start("w13-r2-b1-cancel-leak");
    let disk = store.handle();
    let runtime = test_runtime(1);

    run_on_shard(&runtime, None, move || async move {
      let payload = deterministic_payload(PIECE_BYTES, 9_101);
      let id = land_payload(&disk, 1, payload.clone()).await;
      let template = disk
        .plan_verified_spans(
          vec![Place {
            payload: id,
            offset: 0,
            len: PIECE_BYTES as u64,
          }],
          PIECE_BYTES as u64,
          PIECE_BYTES,
        )
        .await
        .unwrap();
      assert_eq!(template.extents.len(), 1);
      let extent = template.extents[0].clone();
      let seal = template.seal;
      let durable_end = template.durable_end;
      let span_ranges = template.span_ranges.clone();
      drop(template);

      let iterations = MAX_CANCEL_SLOTS + 4;
      for iter in 0..iterations {
        let broken_plan = VerifiedReadPlan {
          durable_end,
          seal,
          extents: vec![extent.clone()],
          inline: Vec::new(),
          span_ranges: span_ranges.clone(),
          total_bytes: PIECE_BYTES,
          reader: None,
        };
        let err = execute_verified_plan(
          broken_plan,
          ParallelReadOptions::default(),
          ParallelReadBudget::Cap(PIECE_BYTES as u64 * 4),
          0,
        )
        .await
        .unwrap_err();
        assert!(
          matches!(err, ParallelReadError::Store(StoreError::BadRow)),
          "iteration {iter}: missing reader must refuse BadRow without leaking cancel slots, got {err:?}"
        );
      }

      // Post-`claim` RAII `BatchCancelHandle::drop` loop covering the entire 4,096-slot table
      // (both `in_flight == 0` direct release and `in_flight > 0` orphaned handoff to helpers).
      for iter in 0..iterations {
        let (handle, guards) = BatchCancelHandle::claim(2).unwrap_or_else(|err| {
          panic!("post-claim RAII iteration {iter} exhausted cancel slots: {err:?}")
        });
        if iter % 2 == 0 {
          drop(guards);
          drop(handle);
        } else {
          drop(handle);
          assert!(
            guards.iter().all(HelperCancelGuard::is_cancelled),
            "iteration {iter}: RAII BatchCancelHandle::drop must broadcast cancellation"
          );
          drop(guards);
        }
      }

      let after = read_places_flat(
        &disk,
        vec![Place {
          payload: id,
          offset: 0,
          len: PIECE_BYTES as u64,
        }],
        PIECE_BYTES as u64,
        ParallelReadOptions::default(),
        ParallelReadBudget::Cap(PIECE_BYTES as u64 * 4),
      )
      .await
      .expect("subsequent valid parallel_read must succeed after 4,100 early errors");
      assert_eq!(after.data, payload);
    });

    runtime.shutdown().expect("test runtime shuts down");
  }

  /// W13-1 R2 Blocker 2 (red-first): Do: execute `run_extent_task` for a real landed extent and
  /// inspect `BatchCancelHandle::try_release_if_settled()` while `ExtentTaskResult` (holding the
  /// allocated `VerifiedSlab`) is still live, then drop `ExtentTaskResult`.
  /// Expect: `try_release_if_settled()` MUST return `false` while `ExtentTaskResult` (and its
  /// `VerifiedSlab`) is alive, and return `true` only AFTER `ExtentTaskResult` drops.
  #[test]
  fn r2_b2_cancelled_helper_drops_slab_before_in_flight_reaches_zero() {
    let _serial = GlobalReadTestGuard::acquire();
    let store = TestStore::start("w13-r2-b2-drop-order");
    let disk = store.handle();
    let runtime = test_runtime(1);

    run_on_shard(&runtime, None, move || async move {
      let total_len = PIECE_BYTES * 2;
      let payload = deterministic_payload(total_len, 9_202);
      let id = land_payload(&disk, 1, payload.clone()).await;
      let plan = disk
        .plan_verified_spans(
          vec![Place {
            payload: id,
            offset: 0,
            len: total_len as u64,
          }],
          total_len as u64,
          total_len,
        )
        .await
        .unwrap();
      let (mut cancel_handle, mut guards) = BatchCancelHandle::claim(1).unwrap();
      let reader_for_cancel = plan.reader.as_ref().unwrap().try_clone().unwrap();
      let extents_for_cancel = plan.extents.clone();
      let task = ExtentTask {
        bucket_idx: 0,
        extents: plan.extents,
        seal: plan.seal,
        durable_end: plan.durable_end,
        plain_window_bytes: None,
        reader: plan.reader.expect("reader present"),
        _fd_permit: None,
        cancel: guards.pop().expect("helper cancel guard"),
      };
      let result = run_extent_task(task);
      assert!(result.slab.is_ok(), "extent verification succeeds");
      assert!(
        !cancel_handle.try_release_if_settled(),
        "in_flight MUST stay non-zero while ExtentTaskResult still holds its VerifiedSlab"
      );
      drop(result);
      assert!(
        cancel_handle.try_release_if_settled(),
        "in_flight MUST reach zero once ExtentTaskResult drops its VerifiedSlab"
      );

      // Cancelled helper immediately aborts before allocating slab and keeps in_flight non-zero
      // until ExtentTaskResult drops.
      let aborts_before = STORE_PARALLEL_CANCELLED_ABORTS.load(Ordering::Relaxed);
      let (mut cancel2, mut guards2) = BatchCancelHandle::claim(1).unwrap();
      cancel2.mark_cancelled();
      let cancelled_task = ExtentTask {
        bucket_idx: 0,
        extents: extents_for_cancel,
        seal: plan.seal,
        durable_end: plan.durable_end,
        plain_window_bytes: None,
        reader: reader_for_cancel,
        _fd_permit: None,
        cancel: guards2.pop().expect("helper cancel guard"),
      };
      let cancelled_result = run_extent_task(cancelled_task);
      assert!(matches!(cancelled_result.slab, Err(StoreError::BadRow)));
      assert!(
        STORE_PARALLEL_CANCELLED_ABORTS.load(Ordering::Relaxed) > aborts_before,
        "pre-cancelled helper must increment STORE_PARALLEL_CANCELLED_ABORTS"
      );
      assert!(!cancel2.try_release_if_settled());
      drop(cancelled_result);
      assert!(cancel2.try_release_if_settled());
    });

    runtime.shutdown().expect("test runtime shuts down");
  }

  /// W13-1 R2 Blocker 3 (red-first): Do: park a cancelled `ShardBudgetGuard` on Shard 0, let its
  /// helper settle (`in_flight -> 0`), then call `state::with_state(|_| ())` and
  /// `idle_sweep::idle_work()` WITHOUT calling `parallel_read` again; finally verify `state::take()`
  /// drains settled entries into the taken `ShardState` and orphans unsettled entries off TLS.
  /// Expect: Shard 0's `ShardBudget` credit is restored immediately on `with_state` and `idle_work`,
  /// and `state::take()` leaves `PENDING_CANCELLED_RELEASES` empty.
  #[test]
  fn r2_b3_settled_cancelled_release_reclaimed_by_with_state_and_idle_work() {
    let _serial = GlobalReadTestGuard::acquire();
    let (_store, daemon) = crate::test_store::audit_daemon_stored();
    let completed = crate::test_store::run_on_first(
      &daemon,
      || async move {
        let charge = u64::try_from(PIECE_BYTES * 2).unwrap();
        let before = crate::state::with_state(|state| state.store.admittable()).unwrap();

        // (a) Settled cancellation reclaimed on the next unrelated `state::with_state(|_| ())`.
        let guard = ShardBudgetGuard::acquire(ParallelReadBudget::Shard, charge).unwrap();
        let (cancel, helper_guards) = BatchCancelHandle::claim(1).unwrap();
        let in_flight = InFlightBatchGuard::new(guard, cancel);
        drop(in_flight);
        assert_eq!(
          crate::state::with_state(|state| state.store.admittable()).unwrap(),
          before - charge,
          "budget stays charged while helper is live"
        );
        drop(helper_guards);
        let _ = crate::state::with_state(|_| ());
        assert_eq!(
          pending_cancelled_count(),
          0,
          "state::with_state must drain settled PENDING_CANCELLED_RELEASES"
        );
        assert_eq!(
          crate::state::with_state(|state| state.store.admittable()).unwrap(),
          before,
          "ShardBudget must be restored immediately on state::with_state without parallel_read"
        );

        // (b) Settled cancellation reclaimed on `idle_sweep::idle_work()`.
        let guard2 = ShardBudgetGuard::acquire(ParallelReadBudget::Shard, charge).unwrap();
        let (cancel2, helper_guards2) = BatchCancelHandle::claim(1).unwrap();
        drop(InFlightBatchGuard::new(guard2, cancel2));
        drop(helper_guards2);
        let _ = crate::idle_sweep::idle_work();
        assert_eq!(
          pending_cancelled_count(),
          0,
          "idle_sweep::idle_work must drain settled PENDING_CANCELLED_RELEASES"
        );
        assert_eq!(
          crate::state::with_state(|state| state.store.admittable()).unwrap(),
          before,
          "ShardBudget must be restored immediately on idle_work without parallel_read"
        );

        // (c) `state::take()` drains settled entries into the taken state and orphans unsettled
        // entries off TLS so a reused thread never credits a new ShardState.
        let guard_settled = ShardBudgetGuard::acquire(ParallelReadBudget::Shard, charge).unwrap();
        let (cancel_settled, helper_settled) = BatchCancelHandle::claim(1).unwrap();
        drop(InFlightBatchGuard::new(guard_settled, cancel_settled));
        let guard_live = ShardBudgetGuard::acquire(ParallelReadBudget::Shard, charge).unwrap();
        let (cancel_live, helper_live) = BatchCancelHandle::claim(1).unwrap();
        drop(InFlightBatchGuard::new(guard_live, cancel_live));
        drop(helper_settled);
        let taken = crate::state::take().expect("shard state installed");
        assert_eq!(
          pending_cancelled_count(),
          0,
          "state::take must clear PENDING_CANCELLED_RELEASES completely"
        );
        assert_eq!(
          taken.store.admittable(),
          before - charge,
          "state::take must restore settled entry while keeping unsettled entry uncredited"
        );
        drop(helper_live);
        crate::state::install(taken);
        true
      },
      std::time::Duration::from_nanos(10 * crate::daemon::LIVENESS_BUDGET_NS),
    );
    assert!(completed, "r2_b3 test completed");
  }

  /// W13-1 R2 P3/P4 polishes: Do: exercise (a) `validate_plan_plain_window` rejecting `Some(0)` on
  /// an empty extent list; (b) `execute_verified_plan` empty-extent branch charging
  /// `inline_bytes + extra_flat_bytes`; (c) `estimate_peak_bytes` charging `ExtentCopy` metadata;
  /// (d) `VerifiedBatch::into_flat_chunks` enforcing uncharged flat output against tight budgets;
  /// (e) `InFlightBatchGuard::disarm()` failing closed when `in_flight != 0`; (f)
  /// `read_keyed_payload` with `len > u32::MAX` routing to piecewise without allocating for a
  /// missing payload; and (g) `state::has_state()` returning `false` off-shard and `true` on-shard.
  /// Expect: every guard refuses or succeeds with exact typed behavior.
  #[test]
  fn r2_p3_p4_polishes_budget_validators_disarm_and_large_payload_routing() {
    let _serial = GlobalReadTestGuard::acquire();
    // (a) Empty plan still rejects `plain_window_bytes: Some(0)`.
    assert!(matches!(
      validate_plan_plain_window(&[], Some(0)),
      Err(ParallelReadError::Store(StoreError::BadRow))
    ));

    // (g) Off-shard `state::has_state()` is false.
    assert!(!crate::state::has_state());

    // (e) `InFlightBatchGuard::disarm()` fails closed on unsettled cancel slot.
    let cap_guard = ShardBudgetGuard::acquire(ParallelReadBudget::Cap(1024), 64).unwrap();
    let (cancel, helpers) = BatchCancelHandle::claim(1).unwrap();
    let disarm_err = InFlightBatchGuard::new(cap_guard, cancel)
      .disarm()
      .err()
      .expect("disarm with live helper must fail closed");
    assert!(matches!(
      disarm_err,
      ParallelReadError::Store(StoreError::BadRow)
    ));
    drop(helpers);

    // (b), (c), (d), (f) on a TestStore + runtime.
    let store = TestStore::start("w13-r2-polishes");
    let disk = store.handle();
    let runtime = test_runtime(1);
    run_on_shard(&runtime, None, move || async move {
      // (b) Inline-only plan accounts for `inline_bytes + extra_flat_bytes`.
      let inline_plan = VerifiedReadPlan {
        durable_end: 0,
        seal: [0u8; slates_store::log::SEAL_BYTES],
        extents: Vec::new(),
        inline: vec![InlineSpan {
          span_index: 0,
          flat_offset: 0,
          bytes: vec![0xAA; 1024],
        }],
        span_ranges: core::iter::once(0..1024).collect(),
        total_bytes: 1024,
        reader: None,
      };
      let inline_err = execute_verified_plan(
        inline_plan,
        ParallelReadOptions::default(),
        ParallelReadBudget::Cap(1500),
        1024,
      )
      .await
      .unwrap_err();
      assert!(matches!(
        inline_err,
        ParallelReadError::OverBudget {
          needed: 2048,
          available: 1500
        }
      ));

      // (c) + (d) Multi-slab `VerifiedBatch::into_flat_chunks` charges uncharged flat buffer.
      let total_len = PIECE_BYTES * 2;
      let payload = deterministic_payload(total_len, 9_404);
      let id = land_payload(&disk, 1, payload).await;
      let plan = disk
        .plan_verified_spans(
          vec![Place {
            payload: id,
            offset: 0,
            len: total_len as u64,
          }],
          total_len as u64,
          PIECE_BYTES,
        )
        .await
        .unwrap();
      let buckets = partition_extents_contiguous(plan.extents.clone(), 2);
      let peak_no_flat = estimate_peak_bytes(&plan.inline, &buckets, None, 0).unwrap();
      let min_with_copies = u64::try_from(total_len).unwrap()
        + u64::try_from(plan.extents.len() * core::mem::size_of::<ExtentCopy>()).unwrap();
      assert!(
        peak_no_flat >= min_with_copies,
        "estimate_peak_bytes must account for ExtentCopy metadata (peak={peak_no_flat}, min={min_with_copies})"
      );
      // Execute with a cap that admits the slabs (`extra_flat = 0`) but cannot hold a second
      // `total_len` flat buffer during `into_flat_chunks()`.
      let tight_cap = peak_no_flat.saturating_add(16);
      let batch = execute_verified_plan(
        plan,
        ParallelReadOptions::default(),
        ParallelReadBudget::Cap(tight_cap),
        0,
      )
      .await
      .expect("initial slab read fits tight_cap");
      // Make two slabs manually if workers == 0 collapsed to 1 bucket, verifying multi-slab flat
      // charge.
      if batch.slabs.len() > 1 {
        let flat_err = batch.into_flat_chunks().unwrap_err();
        assert!(matches!(flat_err, ParallelReadError::OverBudget { .. }));
      } else {
        let mut two_slabs = batch;
        let only = two_slabs.slabs.pop().unwrap();
        let half = only.bytes.len() / 2;
        two_slabs.slabs.push(VerifiedSlab {
          bytes: only.bytes[..half].to_vec(),
          copies: vec![ExtentCopy {
            span_index: 0,
            extent_offset: 0,
            flat_offset: 0,
            len: half,
          }],
          plain_digests: Vec::new(),
        });
        two_slabs.slabs.push(VerifiedSlab {
          bytes: only.bytes[half..].to_vec(),
          copies: vec![ExtentCopy {
            span_index: 0,
            extent_offset: 0,
            flat_offset: half,
            len: only.bytes.len() - half,
          }],
          plain_digests: Vec::new(),
        });
        let flat_err = two_slabs.into_flat_chunks().unwrap_err();
        assert!(matches!(flat_err, ParallelReadError::OverBudget { .. }));
      }

      // (f) `read_keyed_payload` with `len > u32::MAX` routes cleanly to piecewise and returns
      // `None` for a nonexistent payload without trying to allocate >4 GiB.
      let huge_missing = read_keyed_payload(&disk, [0x77u8; 32], u64::from(u32::MAX) + 4096).await;
      assert_eq!(huge_missing, None);
    });
    runtime.shutdown().expect("test runtime shuts down");

    // (g) On-shard `state::has_state()` is true.
    let (_s, daemon) = crate::test_store::audit_daemon_stored();
    let on_shard = crate::test_store::run_on_first(
      &daemon,
      || async move { crate::state::has_state() },
      std::time::Duration::from_nanos(10 * crate::daemon::LIVENESS_BUDGET_NS),
    );
    assert!(on_shard, "state::has_state() must be true on shard");
  }

  /// Bounded wait for a background test thread to signal `ready`, failing immediately if the
  /// thread exits/panics early or exceeds `budget`.
  fn wait_for_bg_ready(
    bg: &std::thread::JoinHandle<()>,
    ready: &AtomicBool,
    exited: &AtomicBool,
    budget: std::time::Duration,
  ) {
    let deadline = Instant::now() + budget;
    while !ready.load(Ordering::Acquire) {
      assert!(
        !exited.load(Ordering::Acquire) && !bg.is_finished(),
        "background traffic thread exited before becoming ready"
      );
      assert!(
        Instant::now() < deadline,
        "timed out waiting for background traffic thread to become ready"
      );
      std::thread::yield_now();
    }
  }

  /// Bounded async wait for concurrent background traffic to advance `STORE_PARALLEL_EXTENT_BYTES`
  /// past `before_global`, yielding cooperatively on `slates-rt` and failing immediately if the
  /// background thread exits early or exceeds `budget`.
  async fn wait_for_global_extent_advance(
    before_global: u64,
    exited: &AtomicBool,
    budget: std::time::Duration,
  ) {
    let deadline = Instant::now() + budget;
    while STORE_PARALLEL_EXTENT_BYTES.load(Ordering::Relaxed) == before_global {
      assert!(
        !exited.load(Ordering::Acquire),
        "background traffic thread exited before advancing STORE_PARALLEL_EXTENT_BYTES"
      );
      assert!(
        Instant::now() < deadline,
        "timed out waiting for background traffic thread to advance STORE_PARALLEL_EXTENT_BYTES"
      );
      slates_rt::futures::yield_now().await;
    }
  }

  /// W13-1 R3 Blocker 1 (RED-first): Do: run a concurrent background thread hammering
  /// `read_keyed_payload` + holding `ACTIVE_CLONED_FDS` permits (mirroring concurrent
  /// `repository::hg_push::tests` running alongside `parallel_read::tests`) while verifying
  /// wrong-length zero-IO and FD-permit ceiling/zero-leak restoration.
  /// Expect: zero interference from concurrent global traffic.
  #[test]
  fn r3_b1_concurrent_global_traffic_does_not_perturb_isolated_metrics_or_fd_permits() {
    let _serial = GlobalReadTestGuard::acquire();
    static BG_STOP: AtomicBool = AtomicBool::new(false);
    static BG_READY: AtomicBool = AtomicBool::new(false);
    static BG_EXITED: AtomicBool = AtomicBool::new(false);
    BG_STOP.store(false, Ordering::Release);
    BG_READY.store(false, Ordering::Release);
    BG_EXITED.store(false, Ordering::Release);
    struct BgExitGuard;
    impl Drop for BgExitGuard {
      fn drop(&mut self) {
        BG_EXITED.store(true, Ordering::Release);
      }
    }
    let wait_budget = std::time::Duration::from_nanos(10 * crate::daemon::LIVENESS_BUDGET_NS);
    let bg = std::thread::spawn(move || {
      let _exit_guard = BgExitGuard;
      let bg_store = TestStore::start("w13-r3-b1-bg");
      let bg_disk = bg_store.handle();
      let bg_rt = test_runtime(1);
      // Hold 15 global permits (> 6-worker ceiling 12) and continuously read keyed payloads to
      // advance process-global `STORE_PARALLEL_EXTENT_BYTES` and perturb `ACTIVE_CLONED_FDS`.
      let held_global = FdPermitBatch::try_acquire_up_to(15, 64);
      let payload = deterministic_payload(PIECE_BYTES * 2, 13_001);
      let id = run_on_shard(&bg_rt, None, {
        let d = bg_disk.clone();
        let p = payload.clone();
        move || async move { land_payload(&d, 1, p).await }
      });
      BG_READY.store(true, Ordering::Release);
      while !BG_STOP.load(Ordering::Acquire) {
        let _extra = FdPermitBatch::try_acquire_up_to(2, 64);
        let got = run_on_shard(&bg_rt, None, {
          let d = bg_disk.clone();
          let len = payload.len() as u64;
          move || async move { read_keyed_payload(&d, id, len).await }
        });
        assert_eq!(got.as_deref(), Some(payload.as_slice()));
      }
      drop(held_global);
      bg_rt.shutdown().expect("bg runtime shuts down");
    });

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
      wait_for_bg_ready(&bg, &BG_READY, &BG_EXITED, wait_budget);
      static R3_B1_FDS: PaddedAtomicUsize = PaddedAtomicUsize::new();
      let store = TestStore::start("w13-r3-b1-fg");
      let disk = store.handle();
      let workers = 6usize;
      let ceiling = derived_parallel_fd_budget(workers).get();
      let mut pool = BulkPool::start_with(
        derived!(workers, "6 helpers for R3-B1 isolation test", ["test"]),
        derived!(32usize, "test waiter bound", ["test"]),
      );
      let runtime = test_runtime(1);
      run_on_shard(&runtime, pool.end(), move || async move {
        let _fd_scope = ScopedTestFdCounter::install(&R3_B1_FDS);
        let len = PIECE_BYTES * 4 + 321;
        let bytes = deterministic_payload(len, 13_002);
        let id = land_payload(&disk, 1, bytes.clone()).await;
        // (a) Wrong-length zero-IO check under active concurrent global `read_keyed_payload`
        // traffic: prove global `STORE_PARALLEL_EXTENT_BYTES` advances concurrently (non-vacuity)
        // while this thread observes zero verified extent bytes and zero owner disk reads.
        let _ = slates_store::owner::take_read_waits();
        let before_global = STORE_PARALLEL_EXTENT_BYTES.load(Ordering::Relaxed);
        let before_thread = thread_extent_bytes();
        for _ in 0..8 {
          assert_eq!(
            read_keyed_payload(&disk, id, (PIECE_BYTES * 2) as u64).await,
            None
          );
          slates_rt::futures::yield_now().await;
        }
        let after_thread = thread_extent_bytes();
        let waits = slates_store::owner::take_read_waits();
        assert_eq!(
          after_thread, before_thread,
          "wrong-length read_keyed_payload must verify zero extent bytes on this thread under concurrent traffic"
        );
        assert_eq!(
          waits.disk_ns, 0,
          "wrong-length read_keyed_payload must perform zero owner disk reads under concurrent traffic"
        );
        // Confirm background traffic actually hammered global counters (`ACTIVE_CLONED_FDS >= 15`
        // and `STORE_PARALLEL_EXTENT_BYTES` advancing).
        assert!(
          ACTIVE_CLONED_FDS.load(Ordering::Acquire) >= 15,
          "background thread must actively hold >= 15 global FD permits (> ceiling {ceiling})"
        );
        wait_for_global_extent_advance(before_global, &BG_EXITED, wait_budget).await;
        // (b) Scoped FD ceiling and zero-leak check under concurrent global `ACTIVE_CLONED_FDS`
        // traffic (> ceiling 12).
        let active_before = R3_B1_FDS.load(Ordering::Acquire);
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
            plain_window_bytes: None,
          },
          ParallelReadBudget::Cap((len as u64) * 4),
        )
        .await
        .expect("parallel read succeeds under concurrent global FD pressure");
        assert_eq!(flat.data, bytes);
        let held = FdPermitBatch::try_acquire_up_to(ceiling, ceiling);
        assert_eq!(held.count(), ceiling);
        assert_eq!(R3_B1_FDS.load(Ordering::Acquire), ceiling);
        drop(held);
        assert_eq!(
          R3_B1_FDS.load(Ordering::Acquire),
          active_before,
          "scoped FD permit counter must return to exact baseline under concurrent global traffic"
        );
      });
      assert!(
        !BG_EXITED.load(Ordering::Acquire) && !bg.is_finished(),
        "background traffic thread must remain live until BG_STOP is raised"
      );
      runtime.shutdown().expect("fg runtime shuts down");
      pool.stop();
    }));

    BG_STOP.store(true, Ordering::Release);
    bg.join().expect("background traffic thread joins cleanly");
    if let Err(payload) = result {
      std::panic::resume_unwind(payload);
    }
  }

  /// W13-1 R3 Blocker 2 (RED-first): Do: (a) arm `InFlightBatchGuard` on `state_a (shard 0)`
  /// reserving `X`, call `state::take()`, drop the guard while helper is in-flight, install
  /// `state_b (shard 0)` reserving `Y`, let helper settle, and run `state::with_state`; (b) drop a
  /// stale `ShardBudgetGuard` from `state_a` after `state_b` is installed; (c) park a cancelled
  /// release while `STATE` is absent and call `state::install(state_c)`.
  /// Expect: `state_b`/`state_c`'s `committed` remains exact (`== Y`, never underflowing to
  /// `Y - X`), `PENDING_CANCELLED_RELEASES` stays empty, and every orphaned cancel slot is freed
  /// immediately on helper drop rather than stranded.
  #[test]
  fn r3_b2_stale_budget_guard_across_take_install_and_post_take_drop_never_corrupts_or_strands() {
    let _serial = GlobalReadTestGuard::acquire();
    let (_store, daemon) = crate::test_store::audit_daemon_stored();
    let completed = crate::test_store::run_on_first(
      &daemon,
      || async move {
        let charge_x = u64::try_from(PIECE_BYTES * 4).unwrap();
        let charge_y = u64::try_from(PIECE_BYTES * 8).unwrap();

        // (a) Post-`state::take()` drop of `InFlightBatchGuard` + reinstall `state_b (shard 0)`.
        let guard_a = ShardBudgetGuard::acquire(ParallelReadBudget::Shard, charge_x).unwrap();
        let (cancel_a, helpers_a) = BatchCancelHandle::claim(1).unwrap();
        let slot_idx_a = usize::from(cancel_a.index);
        let live_gen_a = cancel_a.generation;
        let in_flight_a = InFlightBatchGuard::new(guard_a, cancel_a);

        let mut taken_a = crate::state::take().expect("take state_a");
        // Dropping `in_flight_a` AFTER `state::take()` must NOT park into TLS and MUST orphan slot.
        drop(in_flight_a);
        assert_eq!(
          pending_cancelled_count(),
          0,
          "dropping InFlightBatchGuard after state::take() must not park into PENDING_CANCELLED_RELEASES"
        );

        let orig_budget = taken_a.store.budget.clone();
        taken_a.store.budget =
          slates_mem::budget::ShardBudget::new(orig_budget.capacity(), orig_budget.headroom());
        crate::state::install(taken_a);

        let res_y = crate::state::with_state(|state| state.store.reserve(charge_y))
          .unwrap()
          .expect("reserve Y on state_b");
        assert_eq!(
          crate::state::with_state(|state| state.store.budget.committed()).unwrap(),
          charge_y
        );

        // Helper settles: cancel slot MUST immediately advance to even free generation (not stranded).
        drop(helpers_a);
        let slot_gen_after =
          CANCEL_SLOTS[slot_idx_a].word.load(Ordering::Acquire) >> CANCEL_GEN_SHIFT;
        assert!(
          slot_gen_after > live_gen_a && (slot_gen_after & 1) == 0,
          "post-take cancelled slot must be orphaned and freed on helper drop (live={live_gen_a}, after={slot_gen_after})"
        );
        let committed_after_a =
          crate::state::with_state(|state| state.store.budget.committed()).unwrap();
        assert_eq!(
          committed_after_a, charge_y,
          "state_b committed must stay exact Y={charge_y}, never underflow to Y-X (got {committed_after_a})"
        );
        let _ = crate::state::with_state(|state| state.store.budget.release(res_y));

        // (b) Stale `ShardBudgetGuard` dropped directly after `state::take()` + `state::install`.
        let stale_guard = ShardBudgetGuard::acquire(ParallelReadBudget::Shard, charge_x).unwrap();
        let mut taken_b = crate::state::take().expect("take state_b");
        taken_b.store.budget =
          slates_mem::budget::ShardBudget::new(orig_budget.capacity(), orig_budget.headroom());
        crate::state::install(taken_b);
        let res_y2 = crate::state::with_state(|state| state.store.reserve(charge_y))
          .unwrap()
          .expect("reserve Y on state_c");
        drop(stale_guard);
        let committed_after_b =
          crate::state::with_state(|state| state.store.budget.committed()).unwrap();
        assert_eq!(
          committed_after_b, charge_y,
          "stale ShardBudgetGuard from prior generation must not credit new state (expected {charge_y}, got {committed_after_b})"
        );
        let _ = crate::state::with_state(|state| state.store.budget.release(res_y2));

        // (c) `state::install` with a stale entry parked in TLS drains/orphans it before installing
        // the replacement state and bumping generation.
        let guard_over = ShardBudgetGuard::acquire(ParallelReadBudget::Shard, charge_x).unwrap();
        let (cancel_over, helpers_over) = BatchCancelHandle::claim(1).unwrap();
        let slot_idx_over = usize::from(cancel_over.index);
        let live_gen_over = cancel_over.generation;
        let mut taken_c = crate::state::take().expect("take state_c");
        defer_cancelled_release(cancel_over, guard_over);
        assert_eq!(pending_cancelled_count(), 1);

        taken_c.store.budget =
          slates_mem::budget::ShardBudget::new(orig_budget.capacity(), orig_budget.headroom());
        crate::state::install(taken_c);
        assert_eq!(
          pending_cancelled_count(),
          0,
          "state::install must drain/orphan any pending cancellations before installing replacement state"
        );
        let res_y3 = crate::state::with_state(|state| state.store.reserve(charge_y))
          .unwrap()
          .expect("reserve Y on state_d");
        drop(helpers_over);
        let over_gen_after =
          CANCEL_SLOTS[slot_idx_over].word.load(Ordering::Acquire) >> CANCEL_GEN_SHIFT;
        assert!(
          over_gen_after > live_gen_over && (over_gen_after & 1) == 0,
          "stale parked cancel slot must be orphaned by state::install and freed on helper drop"
        );
        let after_over = crate::state::with_state(|state| state.store.budget.committed()).unwrap();
        assert_eq!(
          after_over, charge_y,
          "stale parked release must never corrupt replacement state's ShardBudget"
        );
        let _ = crate::state::with_state(|state| state.store.budget.release(res_y3));
        // Restore original budget before daemon shutdown.
        let _ = crate::state::with_state(|state| state.store.budget = orig_budget);
        true
      },
      std::time::Duration::from_nanos(10 * crate::daemon::LIVENESS_BUDGET_NS),
    );
    assert!(completed, "r3_b2 completed");
  }

  /// W13-1 R3 Blocker 3 (RED-first): Do: acquire a live `VerifiedBatch` (and a raw
  /// `ShardBudgetGuard`) under `ParallelReadBudget::Shard`, then drop each INSIDE
  /// `state::with_state(|state| ...)`.
  /// Expect: `ShardBudget::committed()` returns to its exact baseline immediately when
  /// `with_state` exits, with ZERO `state::lost_steps().borrowed` increment and ZERO permanent
  /// budget leak.
  #[test]
  fn r3_b3_verified_batch_and_budget_guard_dropped_inside_with_state_restores_credit_without_lost_steps()
   {
    let _serial = GlobalReadTestGuard::acquire();
    let (_store, daemon) = crate::test_store::audit_daemon_stored();
    let completed = crate::test_store::run_on_first(
      &daemon,
      || async move {
        let disk = crate::state::with_state(|state| state.vcs_disk.clone())
          .flatten()
          .expect("daemon has vcs_disk");
        let len = PIECE_BYTES * 4 + 257;
        let bytes = deterministic_payload(len, 13_303);
        let id = land_payload(&disk, 1, bytes).await;

        let baseline = crate::state::with_state(|state| state.store.budget.committed()).unwrap();
        let lost_before = crate::state::lost_steps().borrowed;

        // (a) Live `VerifiedBatch` dropped inside `state::with_state`.
        let batch = read_verified_spans(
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
        .expect("read_verified_spans succeeds on live shard");
        assert!(
          crate::state::with_state(|state| state.store.budget.committed()).unwrap() > baseline,
          "VerifiedBatch must hold ShardBudget while alive"
        );
        crate::state::with_state(move |state| {
          assert!(!batch.slabs.is_empty());
          let _ = state.shard;
          drop(batch);
        })
        .expect("with_state ran");

        let lost_after_batch = crate::state::lost_steps().borrowed;
        let committed_after_batch =
          crate::state::with_state(|state| state.store.budget.committed()).unwrap();
        assert_eq!(
          lost_after_batch, lost_before,
          "dropping VerifiedBatch inside with_state must NOT increment LOST_STEPS.borrowed"
        );
        assert_eq!(
          committed_after_batch, baseline,
          "dropping VerifiedBatch inside with_state must restore exact ShardBudget immediately"
        );

        // (b) Raw `ShardBudgetGuard` dropped inside `state::with_state`.
        let charge = u64::try_from(PIECE_BYTES * 3).unwrap();
        let guard = ShardBudgetGuard::acquire(ParallelReadBudget::Shard, charge).unwrap();
        assert_eq!(
          crate::state::with_state(|state| state.store.budget.committed()).unwrap(),
          baseline + charge
        );
        crate::state::with_state(move |_state| {
          drop(guard);
        })
        .expect("with_state ran");
        let lost_after_guard = crate::state::lost_steps().borrowed;
        let committed_after_guard =
          crate::state::with_state(|state| state.store.budget.committed()).unwrap();
        assert_eq!(
          lost_after_guard, lost_before,
          "dropping ShardBudgetGuard inside with_state must NOT increment LOST_STEPS.borrowed"
        );
        assert_eq!(
          committed_after_guard, baseline,
          "dropping ShardBudgetGuard inside with_state must restore exact ShardBudget immediately"
        );
        true
      },
      std::time::Duration::from_nanos(10 * crate::daemon::LIVENESS_BUDGET_NS),
    );
    assert!(completed, "r3_b3 test completed");
  }

  /// W13-1 R4 P3 (RED-first): Do: (a) drop a live `PendingCancelledRelease` directly while its
  /// `HelperCancelGuard` is still in flight and `STATE` is still installed (modeling LIFO shard
  /// thread TLS teardown on `Daemon::stop()`); (b) call `defer_cancelled_release` while
  /// `PENDING_CANCELLED_RELEASES` is already mutably borrowed.
  /// Expect: neither path prematurely releases `ShardBudget` while helpers remain live, and both
  /// orphan their cancel slots so helper drop immediately returns each slot to an even free
  /// generation.
  #[test]
  fn r4_p3_pending_cancelled_release_drop_orphans_without_releasing_budget() {
    let _serial = GlobalReadTestGuard::acquire();
    let (_store, daemon) = crate::test_store::audit_daemon_stored();
    let completed = crate::test_store::run_on_first(
      &daemon,
      || async move {
        let orig_budget = crate::state::with_state(|state| state.store.budget.clone()).unwrap();
        let baseline = orig_budget.committed();
        let charge = u64::try_from(PIECE_BYTES * 4).unwrap();

        // (a) Direct `PendingCancelledRelease` drop while helper is live and `STATE` is installed.
        let guard_a = ShardBudgetGuard::acquire(ParallelReadBudget::Shard, charge).unwrap();
        let (cancel_a, helpers_a) = BatchCancelHandle::claim(1).unwrap();
        let slot_idx_a = usize::from(cancel_a.index);
        let live_gen_a = cancel_a.generation;
        drop(PendingCancelledRelease {
          cancel: cancel_a,
          budget: guard_a,
        });
        let committed_after_a =
          crate::state::with_state(|state| state.store.budget.committed()).unwrap();
        assert_eq!(
          committed_after_a,
          baseline + charge,
          "PendingCancelledRelease::drop must NOT prematurely release ShardBudget while helper is live"
        );
        drop(helpers_a);
        let gen_after_a = CANCEL_SLOTS[slot_idx_a].word.load(Ordering::Acquire) >> CANCEL_GEN_SHIFT;
        assert!(
          gen_after_a > live_gen_a && (gen_after_a & 1) == 0,
          "PendingCancelledRelease::drop must orphan cancel slot so helper drop frees it"
        );

        // (b) `defer_cancelled_release` when `PENDING_CANCELLED_RELEASES` cannot be borrowed.
        let guard_b = ShardBudgetGuard::acquire(ParallelReadBudget::Shard, charge).unwrap();
        let (cancel_b, helpers_b) = BatchCancelHandle::claim(1).unwrap();
        let slot_idx_b = usize::from(cancel_b.index);
        let live_gen_b = cancel_b.generation;
        PENDING_CANCELLED_RELEASES.with(|cell| {
          let _held_borrow = cell.borrow_mut();
          defer_cancelled_release(cancel_b, guard_b);
        });
        let committed_after_b =
          crate::state::with_state(|state| state.store.budget.committed()).unwrap();
        assert_eq!(
          committed_after_b,
          baseline + charge * 2,
          "unavailable-TLS defer_cancelled_release must discard budget instead of releasing early"
        );
        drop(helpers_b);
        let gen_after_b = CANCEL_SLOTS[slot_idx_b].word.load(Ordering::Acquire) >> CANCEL_GEN_SHIFT;
        assert!(
          gen_after_b > live_gen_b && (gen_after_b & 1) == 0,
          "unavailable-TLS defer_cancelled_release must orphan cancel slot so helper drop frees it"
        );

        let _ = crate::state::with_state(|state| state.store.budget = orig_budget);
        true
      },
      std::time::Duration::from_nanos(10 * crate::daemon::LIVENESS_BUDGET_NS),
    );
    assert!(completed, "r4_p3 test completed");
  }

  /// W13-1 R4 P2 (bounded O(1) `PENDING_DROPPED_CREDITS`): Do: acquire 2,048 `ShardBudgetGuard`s
  /// on a live daemon shard and drop all 2,048 inside ONE `state::with_state` borrow, then park a
  /// stale-generation dropped credit and drop a live guard inside `state::with_state`.
  /// Expect: exact baseline `ShardBudget` restoration with `0` `LOST_STEPS.borrowed`, empty
  /// pending state afterward, and stale-generation credits never corrupting the live generation.
  #[test]
  fn r4_p2_2048_budget_guards_dropped_inside_with_state_coalesce_without_lost_steps() {
    let _serial = GlobalReadTestGuard::acquire();
    let (_store, daemon) = crate::test_store::audit_daemon_stored();
    let completed = crate::test_store::run_on_first(
      &daemon,
      || async move {
        let baseline = crate::state::with_state(|state| state.store.budget.committed()).unwrap();
        let admittable = crate::state::with_state(|state| state.store.admittable()).unwrap();
        let lost_before = crate::state::lost_steps().borrowed;
        let guard_count = 2_048usize;
        let per_guard = (admittable / 4_096).clamp(1, 1_024);
        let expected_total = per_guard * u64::try_from(guard_count).unwrap();

        let mut guards = Vec::with_capacity(guard_count);
        for _ in 0..guard_count {
          guards.push(ShardBudgetGuard::acquire(ParallelReadBudget::Shard, per_guard).unwrap());
        }
        assert_eq!(
          crate::state::with_state(|state| state.store.budget.committed()).unwrap(),
          baseline + expected_total,
          "all 2,048 guards must be charged against ShardBudget before drop"
        );
        crate::state::with_state(move |_state| {
          drop(guards);
        })
        .expect("with_state ran");

        assert_eq!(
          crate::state::lost_steps().borrowed,
          lost_before,
          "dropping 2,048 ShardBudgetGuards inside with_state must record 0 LOST_STEPS.borrowed"
        );
        assert_eq!(
          crate::state::with_state(|state| state.store.budget.committed()).unwrap(),
          baseline,
          "coalesced O(1) PENDING_DROPPED_CREDITS must restore exact baseline across 2,048 drops"
        );
        assert!(
          !has_pending_releases(),
          "PENDING_DROPPED_CREDITS must be completely drained on borrow exit"
        );

        // Stale-owner replacement: a parked credit from a prior generation must be replaced by a
        // live-generation drop and never credit the current generation's ShardBudget.
        let (shard_id, live_gen) = (
          crate::state::with_state(|state| state.shard).unwrap(),
          crate::state::current_generation().unwrap(),
        );
        defer_dropped_credit(
          (shard_id, live_gen.saturating_sub(1)),
          Reservation { bytes: per_guard },
        );
        let live_guard = ShardBudgetGuard::acquire(ParallelReadBudget::Shard, per_guard).unwrap();
        crate::state::with_state(move |_state| {
          drop(live_guard);
        })
        .expect("with_state ran");
        assert_eq!(
          crate::state::with_state(|state| state.store.budget.committed()).unwrap(),
          baseline,
          "live-generation coalescing must replace stale owner and restore exact baseline"
        );
        true
      },
      std::time::Duration::from_nanos(10 * crate::daemon::LIVENESS_BUDGET_NS),
    );
    assert!(completed, "r4_p2 test completed");
  }

  /// Claims every slot in [`CANCEL_SLOTS`] (`MAX_CANCEL_SLOTS`), yielding cooperatively under a
  /// bounded deadline if unrelated concurrent tests transiently hold a slot, so the caller
  /// deterministically observes 0 free cancel slots.
  async fn claim_all_cancel_slots(
    budget: std::time::Duration,
  ) -> Vec<(BatchCancelHandle, Vec<HelperCancelGuard>)> {
    let deadline = Instant::now() + budget;
    let mut held = Vec::with_capacity(MAX_CANCEL_SLOTS);
    while held.len() < MAX_CANCEL_SLOTS {
      match BatchCancelHandle::claim(1) {
        Ok(pair) => held.push(pair),
        Err(_) => {
          assert!(
            Instant::now() < deadline,
            "timed out claiming all {MAX_CANCEL_SLOTS} cancel slots (held={})",
            held.len()
          );
          slates_rt::futures::yield_now().await;
        }
      }
    }
    held
  }

  /// W13-1 R4 P4: Do: (a) exhaust all `MAX_CANCEL_SLOTS` temporarily on a live daemon shard and
  /// invoke `read_keyed_payload` so `execute_verified_plan` returns
  /// `ParallelReadError::Store(StoreError::Sizing(_))`; (b) invoke `finish_keyed_payload_batch`
  /// on a 2-slab `VerifiedBatch` holding a live `ShardBudgetGuard` whose `into_flat_chunks()`
  /// fails with `StoreError::Sizing("parallel flat output past memory")`; (c) verify normal
  /// parallel `read_keyed_payload` resumes cleanly once slots are freed.
  /// Expect: (a) `read_keyed_payload` returns `Some(expected)`, advances
  /// `thread_budget_fallbacks()` by 1, and leaks zero `ShardBudget` or cancel slots; (b)
  /// `finish_keyed_payload_batch` propagates `Err(ParallelReadError::Store(StoreError::Sizing(_)))`
  /// (so `read_keyed_payload` falls back piecewise instead of returning `None`) and drops `batch`
  /// restoring exact `ShardBudget`; (c) normal parallel read succeeds without fallback.
  #[test]
  fn r4_p4_read_keyed_payload_sizing_fallback_and_flat_sizing_propagation() {
    let _serial = GlobalReadTestGuard::acquire();
    let (_store, daemon) = crate::test_store::audit_daemon_stored();
    let wait_budget = std::time::Duration::from_nanos(10 * crate::daemon::LIVENESS_BUDGET_NS);
    let completed = crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let disk = crate::state::with_state(|state| state.vcs_disk.clone())
          .flatten()
          .expect("daemon has vcs_disk");
        let len = PIECE_BYTES * 4 + 321;
        let bytes = deterministic_payload(len, 14_404);
        let id = land_payload(&disk, 1, bytes.clone()).await;
        let baseline = crate::state::with_state(|state| state.store.budget.committed()).unwrap();

        // (a) Exhaust `CANCEL_SLOTS` so `execute_verified_plan` returns `StoreError::Sizing`,
        // verifying `read_keyed_payload` falls back piecewise and returns exact bytes.
        let global_fb_before = STORE_PARALLEL_BUDGET_FALLBACKS.load(Ordering::Relaxed);
        let thread_fb_before = thread_budget_fallbacks();
        let held_slots = claim_all_cancel_slots(wait_budget).await;
        let got_fallback = read_keyed_payload(&disk, id, len as u64).await;
        drop(held_slots);
        assert_eq!(
          got_fallback,
          Some(bytes.clone()),
          "read_keyed_payload must fall back piecewise on StoreError::Sizing and return exact bytes"
        );
        assert_eq!(
          thread_budget_fallbacks(),
          thread_fb_before.saturating_add(1),
          "StoreError::Sizing fallback must advance thread_budget_fallbacks() by 1"
        );
        assert!(
          STORE_PARALLEL_BUDGET_FALLBACKS.load(Ordering::Relaxed) > global_fb_before,
          "StoreError::Sizing fallback must advance STORE_PARALLEL_BUDGET_FALLBACKS"
        );
        assert_eq!(
          crate::state::with_state(|state| state.store.budget.committed()).unwrap(),
          baseline,
          "ShardBudget must return to exact baseline after StoreError::Sizing fallback"
        );
        assert!(
          BatchCancelHandle::claim(1).is_ok(),
          "dropping held cancel slots must leave cancel slots immediately claimable"
        );

        // (b) `finish_keyed_payload_batch` encountering `StoreError::Sizing` inside
        // `batch.into_flat_chunks()` must drop `batch` (restoring `ShardBudget`) and propagate
        // `Err(ParallelReadError::Store(StoreError::Sizing(_)))` for `read_keyed_payload`'s
        // piecewise fallback rather than swallowing it into `None`.
        let charge = u64::try_from(PIECE_BYTES * 2).unwrap();
        let guard = ShardBudgetGuard::acquire(ParallelReadBudget::Shard, charge).unwrap();
        let sizing_batch = VerifiedBatch {
          slabs: vec![
            VerifiedSlab {
              bytes: vec![0xAAu8; 8],
              copies: vec![ExtentCopy {
                span_index: 0,
                extent_offset: 0,
                flat_offset: 0,
                len: 8,
              }],
              plain_digests: Vec::new(),
            },
            VerifiedSlab {
              bytes: vec![0xBBu8; 8],
              copies: vec![ExtentCopy {
                span_index: 0,
                extent_offset: 0,
                flat_offset: 8,
                len: 8,
              }],
              plain_digests: Vec::new(),
            },
          ],
          inline: Vec::new(),
          span_ranges: core::iter::once(0..16).collect(),
          total_bytes: usize::MAX,
          budget_guard: Some(guard),
          budget_mode: ParallelReadBudget::Shard,
          charged_bytes: charge,
          flat_precharged_bytes: usize::MAX,
          _local: core::marker::PhantomData,
        };
        let flat_err = finish_keyed_payload_batch(sizing_batch, id, (len, PIECE_BYTES, false))
          .await
          .expect_err("into_flat_chunks StoreError::Sizing must propagate for piecewise fallback");
        assert!(
          matches!(flat_err, ParallelReadError::Store(StoreError::Sizing(_))),
          "expected ParallelReadError::Store(StoreError::Sizing(_)), got {flat_err:?}"
        );
        assert_eq!(
          crate::state::with_state(|state| state.store.budget.committed()).unwrap(),
          baseline,
          "batch drop on into_flat_chunks Sizing failure must restore exact ShardBudget"
        );

        // (c) Normal parallel `read_keyed_payload` succeeds with zero fallback once slots are free.
        let fb_before_ok = thread_budget_fallbacks();
        let extent_before_ok = thread_extent_bytes();
        let got_ok = read_keyed_payload(&disk, id, len as u64).await;
        assert_eq!(got_ok, Some(bytes));
        assert_eq!(thread_budget_fallbacks(), fb_before_ok);
        assert!(thread_extent_bytes() > extent_before_ok);
        true
      },
      wait_budget,
    );
    assert!(completed, "r4_p4 test completed");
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
      let extent_cap = derived_extent_bytes(max_bytes, workers, Some(window_bytes))
        .unwrap()
        .get();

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
