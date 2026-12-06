//! Parked non-spinning bulk-compute helper pool (§4.3, R2, R3, R8, R9): `Daemon`-owned OS threads
//! that harness idle non-Efficiency physical cores left unused by spinning event-loop shards (for
//! example the 12 `Performance` cores beside 6 `Super` cores on Apple M5 Max, where 5 spinning
//! `Super` shards keep R9 provisioning p99 under 50 µs while 12 `Performance` cores would
//! otherwise sit idle during CPU-bound VCS bulk pushes).
//!
//! **Zero R9 impact.** Helper threads run at default OS time-share priority — never
//! `THREAD_TIME_CONSTRAINT_POLICY` or real-time scheduling — and block directly in
//! `std::sync::mpsc::Receiver::recv()` when idle (never spinning, polling, or arming timers),
//! consuming 0% idle CPU.
//!
//! **Zero `Arc`, zero locks, zero `unsafe` (R2, D-7, D-8).** Each helper `h in 0..workers` owns a
//! dedicated bounded `std::sync::mpsc::sync_channel` of depth [`queue_depth`] (`active_shards.max(1)`
//! per R3 and Banned #8). Each shard thread holds cloned senders in thread-local storage
//! ([`install`]), mirroring [`crate::reaper`]. When a helper queue is full or unavailable,
//! [`try_dispatch`] fails immediately without blocking so the caller keeps the chunk locally with
//! zero lost work.
//!
//! **Degeneracy (R8) and ownership (Banned #9).** When `Placement::bulk_helpers == 0` (homogeneous
//! Linux, cgroup-capped containers), [`BulkPool::start`] returns `None` and spawns zero threads.
//! Otherwise `Daemon` owns the pool and calls [`BulkPool::stop`] after `runtime.shutdown()` has
//! joined every shard thread (dropping every shard's TLS [`BulkPoolEnd`]), sending a stop marker
//! to every helper and joining every thread cleanly.
//!
//! **Non-vacuity counters.** Each helper writes its chunk and item totals once per completed chunk
//! into its own cache-line-padded (`#[repr(align(128))]`) `Relaxed` atomic slot via [`BulkMeter`]
//! before waking the caller, so happens-before orders counter reads after completion with zero
//! cache-line ping-pong across helpers and zero per-item atomics.

use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::thread::JoinHandle;

/// Message carried over each helper's dedicated bounded channel.
enum BulkMsg {
  /// One compute chunk dispatched from a shard.
  Job(BulkJob),
  /// Clean shutdown sentinel sent by [`BulkPool::stop`].
  Stop,
}

/// Bounded per-helper queue depth for a daemon of `active_shards` shards.
///
/// Derived: `active_shards.max(1)` — each active shard can have at most one chunk in flight per
/// helper at a time, so concurrent shard scatters never trigger false backpressure while queued
/// memory remains strictly bounded (R3, Banned #8).
pub(crate) fn queue_depth(active_shards: usize) -> usize {
  active_shards.max(1)
}

/// Completion meter handed to a running [`BulkJob`] by its executing helper thread.
///
/// Calling [`Self::record_items`] before waking the receiving shard orders the `Relaxed` counter
/// update ahead of the channel handoff's release/acquire edge.
pub(crate) struct BulkMeter {
  slot: &'static HelperStats,
}

impl BulkMeter {
  /// Records one completed chunk of `items` items on this helper's cache-line-padded stats slot.
  pub(crate) fn record_items(self, items: u64) {
    self.slot.chunks.fetch_add(1, Ordering::Relaxed);
    self.slot.items.fetch_add(items, Ordering::Relaxed);
  }
}

/// One stateless bulk-compute job moved from a shard to a parked helper thread.
pub(crate) struct BulkJob {
  run: Box<dyn FnOnce(BulkMeter) + Send + 'static>,
}

impl BulkJob {
  /// Wraps a stateless `Send + 'static` closure as a [`BulkJob`].
  pub(crate) fn new(run: impl FnOnce(BulkMeter) + Send + 'static) -> Self {
    Self { run: Box::new(run) }
  }
}

/// Cache-line-padded per-helper completion statistics: one slot per helper index to prevent
/// false sharing across concurrent Performance cores.
#[repr(align(128))]
struct HelperStats {
  chunks: AtomicU64,
  items: AtomicU64,
}

impl HelperStats {
  /// Zeroed slot constructed in place for static storage.
  const fn none() -> Self {
    Self {
      chunks: AtomicU64::new(0),
      items: AtomicU64::new(0),
    }
  }
}

/// Per-helper completion statistics table (non-vacuity counters for tests and status reporting).
static HELPER_STATS: [HelperStats; slates_rt::registry::MAX_SHARDS] =
  [const { HelperStats::none() }; slates_rt::registry::MAX_SHARDS];

/// Fallback stats slot when a helper index exceeds `MAX_SHARDS` (unreachable in practice).
static FALLBACK_STATS: HelperStats = HelperStats::none();

/// Returns the cache-line-padded stats slot for helper `helper`.
fn stats_slot(helper: usize) -> &'static HelperStats {
  let index = helper
    .checked_rem(slates_rt::registry::MAX_SHARDS)
    .unwrap_or(0);
  HELPER_STATS.get(index).unwrap_or(&FALLBACK_STATS)
}

/// Total bulk-compute chunks completed by parked helper threads (`Relaxed` non-vacuity counter).
#[cfg(test)]
pub(crate) fn completed_chunks() -> u64 {
  let mut total = FALLBACK_STATS.chunks.load(Ordering::Relaxed);
  for slot in &HELPER_STATS {
    total = total.saturating_add(slot.chunks.load(Ordering::Relaxed));
  }
  total
}

/// Total bulk-compute items completed by parked helper threads (`Relaxed` non-vacuity counter).
#[cfg(test)]
pub(crate) fn completed_items() -> u64 {
  let mut total = FALLBACK_STATS.items.load(Ordering::Relaxed);
  for slot in &HELPER_STATS {
    total = total.saturating_add(slot.items.load(Ordering::Relaxed));
  }
  total
}

/// The daemon's parked bulk-compute helper pool: owns every helper thread and its channel sender.
pub(crate) struct BulkPool {
  /// Daemon-owned sender for each helper `0..workers`; cloned into every shard's [`BulkPoolEnd`].
  senders: Vec<SyncSender<BulkMsg>>,
  /// Spawned helper threads, joined cleanly in [`Self::stop`] and [`Drop`].
  threads: Vec<JoinHandle<()>>,
}

impl std::fmt::Debug for BulkPool {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("BulkPool")
      .field("workers", &self.threads.len())
      .finish()
  }
}

/// A shard thread's cloned senders to its daemon's parked bulk-compute helpers ([`install`]).
#[derive(Clone)]
pub(crate) struct BulkPoolEnd {
  senders: Vec<SyncSender<BulkMsg>>,
}

impl std::fmt::Debug for BulkPoolEnd {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("BulkPoolEnd")
      .field("workers", &self.senders.len())
      .finish()
  }
}

impl BulkPool {
  /// Starts `workers` parked helper threads for a daemon of `active_shards` shards. Returns `None`
  /// without spawning any thread when `workers == 0` (R8) or when the OS refuses the first thread.
  pub(crate) fn start(workers: usize, active_shards: usize) -> Option<Self> {
    if workers == 0 {
      return None;
    }
    let depth = queue_depth(active_shards);
    let mut senders = Vec::with_capacity(workers);
    let mut threads = Vec::with_capacity(workers);
    for helper in 0..workers {
      let (send, receive) = std::sync::mpsc::sync_channel::<BulkMsg>(depth);
      let slot = stats_slot(helper);
      match std::thread::Builder::new()
        .name(format!("slates-bulk-{helper}"))
        .spawn(move || run(&receive, slot))
      {
        Ok(thread) => {
          senders.push(send);
          threads.push(thread);
        }
        Err(error) => {
          slates_machine::log_line!(
            "slates-server: bulk helper {helper} could not start ({error}); running with {} helper(s)",
            threads.len()
          );
          break;
        }
      }
    }
    if threads.is_empty() {
      return None;
    }
    Some(Self { senders, threads })
  }

  /// Clones a shard thread's end of this pool for [`install`] at shard startup.
  pub(crate) fn end(&self) -> BulkPoolEnd {
    BulkPoolEnd {
      senders: self.senders.clone(),
    }
  }

  /// Signals every helper to stop, drops the daemon's senders, and joins every helper thread.
  ///
  /// Must run after `runtime.shutdown()` so all shard TLS [`BulkPoolEnd`] senders have dropped.
  pub(crate) fn stop(&mut self) {
    let senders = std::mem::take(&mut self.senders);
    for sender in senders {
      // A helper that already exited refuses the sentinel; the join below logs any panic.
      let _ = sender.send(BulkMsg::Stop);
    }
    let threads = std::mem::take(&mut self.threads);
    for thread in threads {
      if thread.join().is_err() {
        slates_machine::log_line!("slates-server: a bulk-compute helper thread panicked");
      }
    }
  }
}

impl Drop for BulkPool {
  fn drop(&mut self) {
    self.stop();
  }
}

/// Parked helper loop: blocks directly in `receive.recv()` at default OS time-share priority with
/// zero spinning, zero timers, and 0% idle CPU until a job arrives or shutdown occurs.
fn run(receive: &Receiver<BulkMsg>, slot: &'static HelperStats) {
  while let Ok(BulkMsg::Job(job)) = receive.recv() {
    (job.run)(BulkMeter { slot });
  }
}

std::thread_local! {
  /// Calling shard thread's senders to its daemon's parked bulk-compute helpers.
  static END: RefCell<Option<BulkPoolEnd>> = const { RefCell::new(None) };
}

/// Installs `end` for the calling shard thread; `None` clears the installed pool end.
pub(crate) fn install(end: Option<BulkPoolEnd>) {
  let _ = END.with(|installed| installed.try_borrow_mut().map(|mut slot| *slot = end));
}

/// Number of parked bulk-compute helpers installed on the calling shard thread (`0` when no pool
/// is installed or when the machine topology derived `0` helpers).
pub(crate) fn worker_count() -> usize {
  END.with(|installed| {
    installed
      .try_borrow()
      .ok()
      .and_then(|slot| slot.as_ref().map(|end| end.senders.len()))
      .unwrap_or(0)
  })
}

/// Typed refusal returned by [`try_dispatch`] when a helper cannot take a job immediately.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DispatchRefused {
  /// The helper's bounded queue is momentarily full (temporary backpressure).
  Full,
  /// No pool is installed, the helper index is out of range, or the helper has shut down.
  Disconnected,
}

/// Non-blockingly dispatches `job` to helper `helper`. Returns `Ok(())` when enqueued,
/// `Err(DispatchRefused::Full)` when the helper's bounded queue is momentarily full, or
/// `Err(DispatchRefused::Disconnected)` if no pool is installed, `helper` is out of range, or the
/// helper is shutting down.
pub(crate) fn try_dispatch(helper: usize, job: BulkJob) -> Result<(), DispatchRefused> {
  END.with(|installed| {
    let Ok(slot) = installed.try_borrow() else {
      return Err(DispatchRefused::Full);
    };
    let Some(sender) = slot.as_ref().and_then(|end| end.senders.get(helper)) else {
      return Err(DispatchRefused::Disconnected);
    };
    match sender.try_send(BulkMsg::Job(job)) {
      Ok(()) => Ok(()),
      Err(TrySendError::Full(_)) => Err(DispatchRefused::Full),
      Err(TrySendError::Disconnected(_)) => Err(DispatchRefused::Disconnected),
    }
  })
}

#[cfg(test)]
mod tests {
  use super::*;

  /// RAII guard that restores the calling thread's TLS bulk-pool slot on drop so tests never leak
  /// senders across panics or sibling tests.
  struct InstalledGuard;

  impl InstalledGuard {
    fn set(end: BulkPoolEnd) -> Self {
      install(Some(end));
      Self
    }
  }

  impl Drop for InstalledGuard {
    fn drop(&mut self) {
      install(None);
    }
  }

  /// R8. Do: start a `BulkPool` with 0 workers. Expect: `None` (zero threads spawned) and
  /// `worker_count() == 0`.
  #[test]
  fn zero_workers_spawns_no_pool() {
    assert!(BulkPool::start(0, 5).is_none());
    install(None);
    assert_eq!(worker_count(), 0);
    assert_eq!(
      try_dispatch(0, BulkJob::new(|meter| meter.record_items(1))),
      Err(DispatchRefused::Disconnected)
    );
  }

  /// R2 / R3 / R9 / Banned #9. Do: start a 3-worker `BulkPool`, dispatch one job per worker,
  /// verify every job ran off the calling thread and moved the non-vacuity counters, then stop and
  /// verify clean join and post-stop refusal.
  #[test]
  fn dispatched_jobs_run_on_helpers_move_counters_and_join_cleanly() {
    let mut pool = BulkPool::start(3, 2).expect("3-worker bulk pool starts");
    let _guard = InstalledGuard::set(pool.end());
    assert_eq!(worker_count(), 3);

    let before_chunks = completed_chunks();
    let before_items = completed_items();
    let caller_id = std::thread::current().id();

    let mut receivers = Vec::new();
    for helper in 0..3 {
      let (tx, rx) = std::sync::mpsc::sync_channel(1);
      let dispatched = try_dispatch(
        helper,
        BulkJob::new(move |meter| {
          let tid = std::thread::current().id();
          meter.record_items(4);
          let _ = tx.send((helper, tid));
        }),
      );
      assert_eq!(dispatched, Ok(()), "helper {helper} accepted job");
      receivers.push((helper, rx));
    }

    for (helper, rx) in receivers {
      let (seen_helper, tid) = rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("helper finished job");
      assert_eq!(seen_helper, helper);
      assert_ne!(tid, caller_id, "job must run on helper thread, not caller");
    }

    assert!(
      completed_chunks() >= before_chunks.saturating_add(3),
      "expected >= 3 completed chunks"
    );
    assert!(
      completed_items() >= before_items.saturating_add(12),
      "expected >= 12 completed items"
    );

    pool.stop();
    assert_eq!(
      try_dispatch(0, BulkJob::new(|meter| meter.record_items(1))),
      Err(DispatchRefused::Disconnected)
    );
  }

  /// Banned #8 (bounded queue backpressure). Do: start a 1-worker pool with `active_shards = 1`
  /// (`queue_depth == 1`), block the worker in job 0 behind a deterministic channel gate, fill the
  /// 1-slot queue with job 1, and attempt job 2. Expect: job 2 is immediately refused (`Full`)
  /// without blocking, and releasing the gate completes jobs 0 and 1 cleanly.
  #[test]
  fn full_queue_refuses_immediately_without_blocking() {
    let mut pool = BulkPool::start(1, 1).expect("1-worker pool starts");
    let _guard = InstalledGuard::set(pool.end());

    let (started_tx, started_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let (done1_tx, done1_rx) = std::sync::mpsc::sync_channel::<u64>(1);

    // Job 0 occupies the helper thread itself.
    assert_eq!(
      try_dispatch(
        0,
        BulkJob::new(move |meter| {
          let _ = started_tx.send(());
          let _ = release_rx.recv();
          meter.record_items(1);
        })
      ),
      Ok(())
    );
    started_rx
      .recv_timeout(std::time::Duration::from_secs(5))
      .expect("job 0 entered helper");

    // Job 1 fills the 1-slot bounded channel.
    assert_eq!(
      try_dispatch(
        0,
        BulkJob::new(move |meter| {
          meter.record_items(2);
          let _ = done1_tx.send(99);
        })
      ),
      Ok(())
    );

    // Job 2 must immediately hit backpressure (`Full`) without blocking.
    assert_eq!(
      try_dispatch(0, BulkJob::new(|meter| meter.record_items(3))),
      Err(DispatchRefused::Full),
      "full bounded queue must refuse non-blockingly"
    );

    // Release job 0 so job 1 drains cleanly, then stop and join.
    release_tx.send(()).expect("release job 0");
    assert_eq!(
      done1_rx
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("job 1 ran after drain"),
      99
    );
    pool.stop();
  }
}
