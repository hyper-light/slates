//! Unified parked non-spinning bulk-compute helper pool (Wave 12.1, R2, R3, R8, R9).
//!
//! Unlocks idle physical cores outside the daemon's spinning shard count
//! (`profile.facts.cpus_at_once().saturating_sub(runtime_config.shards)`) for parallel Git and
//! Mercurial compute (pack inflate, delta application, SHA-1DC/BLAKE3 hashing, zstd/deflate
//! codecs, and sorted-run encoding) without adding spinning shard threads that would regress R9's
//! `< 50 us` provisioning floor.
//!
//! **Invariants:**
//! - **R2 (no `Arc`, no locks, zero `unsafe`):** Helper inboxes and per-batch reply channels use
//!   `slates_rt::sync::{channel_with, Sender, ChannelReceiver}` (bounded, `Sender: Clone`, zero
//!   `Arc`/`Rc`/`Mutex`/`RwLock`/`unsafe`). Helper threads block inside
//!   `ChannelReceiver::blocking_recv()` when idle (`0%` CPU, zero spinning) and wake shard tasks
//!   via `kick_if_parked` when sending replies. Per-worker reservation and shutdown flags live in
//!   a static cache-line-aligned (`#[repr(align(128))]`) generational slot table whose single
//!   `AtomicU64` packs `(generation << 32) | DEDICATED | STOPPING | waiters`, eliminating ABA
//!   without locks or `Arc`.
//! - **R3 (derived bounds):** Worker count derives from `cpus_at_once - runtime_config.shards`
//!   with no `.max(1)` floor. Per-worker inbox capacity is double-buffered (`INBOX_SLOTS = 2`)
//!   with waiter capacity derived from the daemon's total task arena ceiling (`derived_waiters`),
//!   so `>= 64` concurrent shard tasks never fail with `SyncError::Full`.
//! - **R8 (one unified path):** When `workers == 0` (single-core or cgroup-capped hosts) or when
//!   no shard TLS pool is installed, the exact same `run_batch` / `run_batch_with_state` /
//!   `run_closures` / `spawn_job` seam executes cooperatively inline under the shard's step
//!   quantum ceiling with deterministic input-index ordering.
//! - **Dedicated-worker isolation:** [`try_reserve_dedicated`] / [`spawn_dedicated`] atomically
//!   claims an uncontended worker (`CAS(gen << 32 -> (gen << 32) | DEDICATED_BIT)`), preventing
//!   [`run_batch_with_state`] from enqueueing behind a caller-dependent streaming helper (such as
//!   raw pack inflate) and preventing deadlock by construction.
//! - **Unwind-safe shutdown & cancellation safety:** Helper threads are spawned via
//!   `slates_rt::registry::spawn_waited` (`WaitedThread`). [`BulkPool`] is constructed before
//!   `Runtime` in `Daemon::start_with_fleet`, sets `STOPPING_BIT`, sends an explicit
//!   [`BulkMsg::Stop`] sentinel to every worker before dropping its own senders, and joins every
//!   thread cleanly in `stop()` / `Drop` — never deadlocking even on early startup `?` unwind or
//!   if a cloned [`BulkPoolEnd`] still exists. Dropping an awaiting batch future or [`JobHandle`]
//!   mid-flight releases `Room` waiters and slot waiter counts immediately; in-flight workers see
//!   a closed reply channel and drop results without panicking, leaking, or stalling later work.

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicU64, Ordering};

use slates_machine::{Derived, derived};
use slates_rt::registry::{MAX_SHARDS, WaitedThread, current_shard, spawn_waited};
use slates_rt::sync::cell::MAX_CELLS;
use slates_rt::sync::{ChannelReceiver, Sender, SyncError, channel_with};
use slates_rt::{RuntimeConfig, ShardCapacity};

/// Derived: double-buffered per-worker inbox depth (one job executing on the helper thread while
/// one queued successor overlaps cross-thread handoff latency; R3).
pub(crate) const INBOX_SLOTS: usize = 2;

/// Shape: upper bound on concurrent parked helper threads across all live [`BulkPool`] instances
/// in one process, matching `slates_rt::registry::MAX_SHARDS` (1,024 slots x 128 B = 128 KiB
/// static BSS, untouched pages unmapped).
const MAX_POOL_SLOTS: usize = MAX_SHARDS;

/// Format: bit shift placing a worker slot's 32-bit generation in the upper half of its packed
/// `AtomicU64` coordination word (even = free, odd = claimed by a live helper thread).
const GEN_SHIFT: u32 = 32;

/// Format: bit 31 of a worker slot's coordination word; marks a worker exclusively reserved by a
/// [`DedicatedWorker`] so batch dispatch skips it.
const DEDICATED_BIT: u64 = 1_u64 << 31;

/// Format: bit 30 of a worker slot's coordination word; set by [`BulkPool::stop`] before sending
/// [`BulkMsg::Stop`] so shard senders stop enqueueing new jobs immediately.
const STOPPING_BIT: u64 = 1_u64 << 30;

/// Format: low 30 bits of a worker slot's coordination word counting shard tasks currently parked
/// in async `Sender::send().await` on that worker's inbox (untouched on the fast `try_send` path).
const WAITERS_MASK: u64 = STOPPING_BIT - 1;

/// Format: highest even generation claimable from a 32-bit generation field (leaves room for the
/// odd live generation and its releasing even generation without wrapping 32 bits).
const MAX_EVEN_GENERATION: u64 = 0xFFFF_FFFE;

/// Format: per-worker single-slot reply channel capacity and waiter bound for [`JobHandle`].
const SINGLE_JOB_REPLY_SLOTS: usize = 1;

/// Per-worker coordination word on its own 128-byte cache line (Apple silicon line size;
/// `AGENTS.md` §3 hot-atomics rule: never share a line across workers).
#[repr(align(128))]
struct WorkerSlot {
  /// Packed `(generation << 32) | DEDICATED_BIT | STOPPING_BIT | waiters`.
  word: AtomicU64,
}

impl WorkerSlot {
  /// Free slot at generation 0 with all flags and waiter count cleared.
  const fn new() -> Self {
    Self {
      word: AtomicU64::new(0),
    }
  }
}

/// Process-wide table of cache-line-aligned generational coordination slots for [`BulkPool`]
/// workers (R2: generational handles instead of `Arc`).
static WORKER_SLOTS: [WorkerSlot; MAX_POOL_SLOTS] = [const { WorkerSlot::new() }; MAX_POOL_SLOTS];

/// Generational handle identifying one live worker's slot in [`WORKER_SLOTS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SlotToken {
  index: u16,
  generation: u64,
}

impl SlotToken {
  /// Claims the lowest free slot (`generation` even), transitioning it to `generation + 1` (odd)
  /// with all flags and waiter count zeroed.
  fn claim() -> Option<Self> {
    for (index, slot) in WORKER_SLOTS.iter().enumerate() {
      let Some(slot_idx) = u16::try_from(index).ok() else {
        break;
      };
      let current = slot.word.load(Ordering::Acquire);
      let generation = current >> GEN_SHIFT;
      if (generation & 1) != 0 || generation >= MAX_EVEN_GENERATION {
        continue;
      }
      let live_gen = generation.saturating_add(1);
      let desired = live_gen << GEN_SHIFT;
      if slot
        .word
        .compare_exchange(current, desired, Ordering::AcqRel, Ordering::Acquire)
        .is_ok()
      {
        return Some(Self {
          index: slot_idx,
          generation: live_gen,
        });
      }
    }
    None
  }

  /// Borrows the underlying static slot entry.
  fn slot(self) -> Option<&'static WorkerSlot> {
    WORKER_SLOTS.get(usize::from(self.index))
  }

  /// Whether this worker's generation is still live and not stopping.
  fn is_live(self) -> bool {
    self.slot().is_some_and(|slot| {
      let word = slot.word.load(Ordering::Acquire);
      (word >> GEN_SHIFT) == self.generation && (word & STOPPING_BIT) == 0
    })
  }

  /// Whether this worker is live and available for batch dispatch (not dedicated and not stopping).
  /// Read-only `Acquire` load: zero atomic RMW on the per-item fast path.
  fn is_batch_available(self) -> bool {
    self.slot().is_some_and(|slot| {
      let word = slot.word.load(Ordering::Acquire);
      (word >> GEN_SHIFT) == self.generation && (word & (DEDICATED_BIT | STOPPING_BIT)) == 0
    })
  }

  /// Increments the slow-path async-sender waiter count if this worker is live, non-dedicated,
  /// and non-stopping. Returned [`WaiterGuard`] decrements atomically on drop (including cancel).
  fn try_enter_waiter(self) -> Option<WaiterGuard> {
    let slot = self.slot()?;
    slot
      .word
      .fetch_update(Ordering::AcqRel, Ordering::Acquire, |word| {
        if (word >> GEN_SHIFT) != self.generation || (word & (DEDICATED_BIT | STOPPING_BIT)) != 0 {
          return None;
        }
        let next_waiters = (word & WAITERS_MASK).checked_add(1)?;
        if next_waiters > WAITERS_MASK {
          return None;
        }
        Some((word & !WAITERS_MASK) | next_waiters)
      })
      .ok()?;
    Some(WaiterGuard { token: self })
  }

  /// Atomically claims exclusive dedicated ownership (`DEDICATED_BIT`) iff live, non-dedicated,
  /// non-stopping, and zero async batch senders are currently parked on this worker.
  fn try_claim_dedicated(self) -> Option<DedicatedGuard> {
    let slot = self.slot()?;
    let expected = self.generation << GEN_SHIFT;
    let desired = expected | DEDICATED_BIT;
    slot
      .word
      .compare_exchange(expected, desired, Ordering::AcqRel, Ordering::Acquire)
      .ok()?;
    Some(DedicatedGuard { token: self })
  }

  /// Marks this worker as stopping so shard senders immediately refuse new work.
  fn mark_stopping(self) {
    if let Some(slot) = self.slot() {
      let _ = slot
        .word
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |word| {
          if (word >> GEN_SHIFT) != self.generation {
            return None;
          }
          Some(word | STOPPING_BIT)
        });
    }
  }

  /// Releases the slot after its worker thread has been joined, advancing `generation` to the next
  /// even (free) value and clearing all flags and waiter bits.
  fn release(self) {
    if let Some(slot) = self.slot() {
      let next_gen = self.generation.saturating_add(1);
      slot.word.store(next_gen << GEN_SHIFT, Ordering::Release);
    }
  }
}

/// RAII guard decrementing a worker's slow-path async-sender waiter count on completion or drop.
struct WaiterGuard {
  token: SlotToken,
}

impl Drop for WaiterGuard {
  fn drop(&mut self) {
    if let Some(slot) = self.token.slot() {
      let _ = slot
        .word
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |word| {
          if (word >> GEN_SHIFT) != self.token.generation {
            return None;
          }
          let next_waiters = (word & WAITERS_MASK).checked_sub(1)?;
          Some((word & !WAITERS_MASK) | next_waiters)
        });
    }
  }
}

/// RAII guard clearing `DEDICATED_BIT` on a worker slot once its exclusive job completes or drops.
struct DedicatedGuard {
  token: SlotToken,
}

impl Drop for DedicatedGuard {
  fn drop(&mut self) {
    if let Some(slot) = self.token.slot() {
      let _ = slot
        .word
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |word| {
          if (word >> GEN_SHIFT) != self.token.generation {
            return None;
          }
          Some(word & !DEDICATED_BIT)
        });
    }
  }
}

/// Derived worker count for the daemon's parked bulk-compute helper pool: physical cores outside
/// the spinning shard count, naturally zero when `cpus_at_once <= shards` (R3, R8).
pub(crate) fn derived_workers(cpus_at_once: usize, shards: u16) -> Derived<usize> {
  derived!(
    cpus_at_once.saturating_sub(usize::from(shards)),
    "physical cores outside spinning shards",
    ["cpus_at_once", "runtime_config.shards"]
  )
}

/// Derived per-worker inbox waiter bound: total task arena slots across the control shard and all
/// worker shards (`control_capacity.tasks + runtime_config.tasks_per_shard * (shards - 1)`),
/// clamped to `[1, MAX_CELLS]` so concurrent tasks never hit `SyncError::Full` on waiter overflow
/// (R3).
pub(crate) fn derived_waiters(
  runtime_config: &RuntimeConfig,
  control_capacity: ShardCapacity,
) -> Derived<usize> {
  let other_shards = usize::from(runtime_config.shards.saturating_sub(1));
  let total_tasks = control_capacity
    .tasks
    .saturating_add(runtime_config.tasks_per_shard.saturating_mul(other_shards))
    .clamp(1, MAX_CELLS);
  derived!(
    total_tasks,
    "control_capacity.tasks + runtime_config.tasks_per_shard * (runtime_config.shards - 1), clamped to [1, MAX_CELLS]",
    [
      "control_capacity.tasks",
      "runtime_config.tasks_per_shard",
      "runtime_config.shards"
    ]
  )
}

/// Type-erased unit of work passed to a parked helper thread (`Some(worker_idx)` when executed on
/// helper `worker_idx`, `None` when executed inline on fallback).
type BoxedJob = Box<dyn FnOnce(Option<usize>) + Send + 'static>;

/// Message carried over one helper thread's bounded inbox channel.
enum BulkMsg {
  /// Standard batch or one-shot job.
  Run(BoxedJob),
  /// Exclusive dedicated job carrying its reservation guard beside the closure.
  Dedicated {
    job: BoxedJob,
    guard: DedicatedGuard,
  },
  /// Explicit shutdown sentinel sent by [`BulkPool::stop`]: worker breaks out and exits even if
  /// cloned shard senders still exist.
  Stop,
}

/// Owned runtime state of one helper thread inside [`BulkPool`].
struct WorkerHandle {
  token: SlotToken,
  tx: Option<Sender<BulkMsg>>,
  thread: Option<WaitedThread<()>>,
}

/// Cloneable shard-side endpoint for one helper worker.
#[derive(Clone)]
struct WorkerEndpoint {
  token: SlotToken,
  tx: Sender<BulkMsg>,
}

/// Daemon-owned parked non-spinning helper pool (module docs).
pub(crate) struct BulkPool {
  workers_derived: Derived<usize>,
  waiters_derived: Derived<usize>,
  handles: Vec<WorkerHandle>,
}

impl std::fmt::Debug for BulkPool {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("BulkPool")
      .field("derived_workers", &self.workers_derived.get())
      .field("active_workers", &self.handles.len())
      .field("derived_waiters", &self.waiters_derived.get())
      .finish()
  }
}

/// Shard-thread handle installed in per-shard TLS at shard init ([`install`]).
#[derive(Clone)]
pub(crate) struct BulkPoolEnd {
  endpoints: Vec<WorkerEndpoint>,
}

impl std::fmt::Debug for BulkPoolEnd {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("BulkPoolEnd")
      .field("workers", &self.endpoints.len())
      .finish()
  }
}

impl BulkPool {
  /// Starts the daemon's parked helper pool sized from `cpus_at_once`, `runtime_config`, and
  /// `control_capacity` (R3, R8).
  pub(crate) fn start(
    cpus_at_once: usize,
    runtime_config: &RuntimeConfig,
    control_capacity: ShardCapacity,
  ) -> Self {
    let workers = derived_workers(cpus_at_once, runtime_config.shards);
    let waiters = derived_waiters(runtime_config, control_capacity);
    Self::start_with(workers, waiters)
  }

  /// Starts a parked helper pool with explicit derived `workers` and `waiters`. When
  /// `workers.get() == 0`, spawns zero threads and returns an empty pool whose shard end is
  /// `None` (R8 inline path).
  pub(crate) fn start_with(workers: Derived<usize>, waiters: Derived<usize>) -> Self {
    let count = workers.get();
    let bounded_waiters = waiters.get().clamp(1, MAX_CELLS);
    let mut handles = Vec::with_capacity(count);
    for worker_idx in 0..count {
      let Some(handle) = spawn_one_worker(worker_idx, bounded_waiters) else {
        break;
      };
      handles.push(handle);
    }
    Self {
      workers_derived: workers,
      waiters_derived: waiters,
      handles,
    }
  }

  /// Derived target worker count and provenance.
  pub(crate) fn workers(&self) -> Derived<usize> {
    self.workers_derived
  }

  /// Derived inbox waiter ceiling and provenance.
  pub(crate) fn waiters(&self) -> Derived<usize> {
    self.waiters_derived
  }

  /// Number of helper threads currently running.
  pub(crate) fn active_workers(&self) -> usize {
    self.handles.len()
  }

  /// Clones a shard's handle to this pool, or `None` when zero helpers are running.
  pub(crate) fn end(&self) -> Option<BulkPoolEnd> {
    if self.handles.is_empty() {
      return None;
    }
    let endpoints: Vec<WorkerEndpoint> = self
      .handles
      .iter()
      .filter_map(|handle| {
        handle.tx.as_ref().map(|tx| WorkerEndpoint {
          token: handle.token,
          tx: tx.clone(),
        })
      })
      .collect();
    if endpoints.is_empty() {
      None
    } else {
      Some(BulkPoolEnd { endpoints })
    }
  }

  /// Stops every helper thread cleanly and joins them all. Idempotent and deadlock-free even if
  /// cloned shard senders still exist: marks every slot stopping, delivers [`BulkMsg::Stop`] to
  /// every worker, drops this pool's senders, joins every [`WaitedThread`], and then releases
  /// every generational slot.
  pub(crate) fn stop(&mut self) {
    let mut handles = std::mem::take(&mut self.handles);
    for handle in &handles {
      handle.token.mark_stopping();
    }
    for handle in &mut handles {
      if let Some(tx) = handle.tx.take() {
        send_stop(&tx);
      }
    }
    for handle in &mut handles {
      if let Some(thread) = handle.thread.take()
        && thread.join().is_err()
      {
        slates_machine::log_line!("slates-server: a bulk pool helper thread panicked");
      }
      handle.token.release();
    }
  }
}

impl Drop for BulkPool {
  fn drop(&mut self) {
    self.stop();
  }
}

/// Spawns one parked helper thread with its generational slot and bounded inbox channel.
/// Returns `None` (logging the reason) if slots, sync cells, or OS threads are exhausted.
fn spawn_one_worker(worker_idx: usize, waiters: usize) -> Option<WorkerHandle> {
  let Some(token) = SlotToken::claim() else {
    slates_machine::log_line!(
      "slates-server: bulk pool slot table exhausted at worker {worker_idx}; keeping active helpers"
    );
    return None;
  };
  let (tx, inbox) = match channel_with::<BulkMsg>(INBOX_SLOTS, waiters) {
    Ok(pair) => pair,
    Err(error) => {
      token.release();
      slates_machine::log_line!(
        "slates-server: bulk pool inbox {worker_idx} refused ({error}); keeping active helpers"
      );
      return None;
    }
  };
  let builder = std::thread::Builder::new().name(format!("slates-bulk-{worker_idx}"));
  match spawn_waited(builder, move || worker_loop(inbox, worker_idx)) {
    Ok(thread) => Some(WorkerHandle {
      token,
      tx: Some(tx),
      thread: Some(thread),
    }),
    Err(error) => {
      token.release();
      slates_machine::log_line!(
        "slates-server: bulk pool helper thread {worker_idx} refused ({error}); keeping active helpers"
      );
      None
    }
  }
}

/// Delivers [`BulkMsg::Stop`] to one worker inbox without losing the sentinel on shard threads.
fn send_stop(tx: &Sender<BulkMsg>) {
  match tx.blocking_send(BulkMsg::Stop) {
    Ok(()) | Err(SyncError::Closed(_)) => {}
    Err(SyncError::NotOnShardThread(msg) | SyncError::Full(msg)) => {
      let mut pending = msg;
      loop {
        match tx.try_send(pending) {
          Ok(()) | Err(SyncError::Closed(_)) => break,
          Err(SyncError::Full(back) | SyncError::NotOnShardThread(back)) => {
            pending = back;
            std::thread::yield_now();
          }
        }
      }
    }
  }
}

/// Parked OS-thread worker loop: blocks inside `blocking_recv()` with zero spinning until a job
/// arrives, [`BulkMsg::Stop`] is received, or every sender drops.
fn worker_loop(mut inbox: ChannelReceiver<BulkMsg>, worker_idx: usize) {
  while let Ok(msg) = inbox.blocking_recv() {
    match msg {
      BulkMsg::Run(job) => job(Some(worker_idx)),
      BulkMsg::Dedicated { job, guard } => {
        if drain_before_dedicated(&mut inbox, worker_idx) {
          drop(job);
          drop(guard);
          break;
        }
        job(Some(worker_idx));
        drop(guard);
      }
      BulkMsg::Stop => break,
    }
  }
}

/// Drains any already-queued fast-path batch jobs that raced into `inbox` right behind a
/// [`BulkMsg::Dedicated`] message so unrelated batch items never stall behind a long-lived
/// streaming helper. Returns `true` if [`BulkMsg::Stop`] was encountered.
fn drain_before_dedicated(inbox: &mut ChannelReceiver<BulkMsg>, worker_idx: usize) -> bool {
  while let Ok(Some(queued)) = inbox.try_recv() {
    match queued {
      BulkMsg::Run(batch_job) => batch_job(Some(worker_idx)),
      BulkMsg::Dedicated { job, guard } => {
        job(Some(worker_idx));
        drop(guard);
      }
      BulkMsg::Stop => return true,
    }
  }
  false
}

/// Per-shard observable counters for [`BulkPool`] execution (non-vacuity proofs in tests and
/// shard-local diagnostics without atomics).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct BulkCounts {
  /// Items executed on parked helper threads from this shard.
  pub(crate) offloaded_items: u64,
  /// Items executed inline on this shard (0-worker host, absent TLS, or closed-pool fallback).
  pub(crate) inline_items: u64,
  /// Batches that executed at least one item on the helper pool.
  pub(crate) offloaded_batches: u64,
  /// Batches whose items ran across strictly more than one distinct helper worker.
  pub(crate) multi_worker_batches: u64,
  /// Peak distinct helper workers observed within any single batch on this shard.
  pub(crate) max_workers_used: usize,
  /// Exclusive dedicated helper jobs spawned from this shard.
  pub(crate) dedicated_spawned: u64,
}

std::thread_local! {
  /// This shard thread's cloned endpoints to its daemon's [`BulkPool`]; `None` outside a daemon
  /// or when `workers == 0`.
  static END: RefCell<Option<BulkPoolEnd>> = const { RefCell::new(None) };
  /// Per-shard rotating round-robin cursor spreading concurrent batches evenly across workers.
  static NEXT_WORKER: Cell<usize> = const { Cell::new(0) };
  /// Per-shard non-vacuity and execution counters.
  static COUNTS: Cell<BulkCounts> = const {
    Cell::new(BulkCounts {
      offloaded_items: 0,
      inline_items: 0,
      offloaded_batches: 0,
      multi_worker_batches: 0,
      max_workers_used: 0,
      dedicated_spawned: 0,
    })
  };
}

/// Installs the calling shard thread's [`BulkPoolEnd`] (matching `crate::reaper::install`).
/// Passing `None` clears the thread-local endpoint so calls execute inline.
pub(crate) fn install(end: Option<BulkPoolEnd>) {
  let _ = END.with(|slot| {
    slot.try_borrow_mut().map(|mut slot| {
      *slot = end;
    })
  });
  NEXT_WORKER.with(|cursor| cursor.set(0));
}

/// Number of live parked helper workers reachable from the calling thread (`0` when TLS is absent
/// or `workers == 0`).
pub(crate) fn worker_count() -> usize {
  END.with(|slot| {
    slot.try_borrow().ok().map_or(0, |slot| {
      slot.as_ref().map_or(0, |end| {
        end.endpoints.iter().filter(|ep| ep.token.is_live()).count()
      })
    })
  })
}

/// Observable execution counters accumulated on the calling thread.
pub(crate) fn counts() -> BulkCounts {
  COUNTS.with(Cell::get)
}

/// Resets the calling thread's observable execution counters (tests only).
#[cfg(test)]
pub(crate) fn reset_counts() {
  COUNTS.with(|counts| counts.set(BulkCounts::default()));
}

/// Updates this thread's [`COUNTS`] via `update`.
fn update_counts(update: impl FnOnce(&mut BulkCounts)) {
  COUNTS.with(|counts| {
    let mut now = counts.get();
    update(&mut now);
    counts.set(now);
  });
}

/// Total endpoint slots installed on this shard thread when running inside a `slates-rt` shard;
/// returns `0` off-shard or when no live endpoints are installed so callers take the inline path.
fn active_shard_endpoints() -> usize {
  if current_shard().is_none() {
    return 0;
  }
  END.with(|slot| {
    slot.try_borrow().ok().map_or(0, |slot| {
      slot.as_ref().map_or(0, |end| {
        if end.endpoints.iter().any(|ep| ep.token.is_live()) {
          end.endpoints.len()
        } else {
          0
        }
      })
    })
  })
}

/// Reads and advances this shard's rotating worker index modulo `len`.
fn take_cursor(len: usize) -> usize {
  if len == 0 {
    return 0;
  }
  NEXT_WORKER.with(|cursor| {
    let current = cursor.get().checked_rem(len).unwrap_or(0);
    let next = current.saturating_add(1).checked_rem(len).unwrap_or(0);
    cursor.set(next);
    current
  })
}

/// Attempts non-blocking `try_send` of `msg` onto preferred worker `preferred` (if available),
/// then scans all remaining unreserved, non-busy workers in round-robin order. Returns
/// `Ok(worker_idx)` if sent, or `Err(msg)` handing back the exact same boxed message if every
/// eligible worker was full or unavailable.
fn try_dispatch_msg(
  preferred: Option<usize>,
  skip_busy: &[bool],
  msg: BulkMsg,
) -> Result<usize, BulkMsg> {
  END.with(|slot| {
    let Ok(slot) = slot.try_borrow() else {
      return Err(msg);
    };
    let Some(end) = slot.as_ref() else {
      return Err(msg);
    };
    try_dispatch_in_endpoints(&end.endpoints, preferred, skip_busy, msg)
  })
}

/// Returns whether worker `idx` is eligible for batch dispatch (live, not dedicated/stopping, and
/// not already executing an in-flight item for this batch).
fn endpoint_eligible(endpoints: &[WorkerEndpoint], skip_busy: &[bool], idx: usize) -> bool {
  if skip_busy.get(idx).copied().unwrap_or(false) {
    return false;
  }
  endpoints
    .get(idx)
    .is_some_and(|ep| ep.token.is_batch_available())
}

/// Non-blocking dispatch scan over `endpoints`, trying `preferred` first and then scanning from
/// this shard's rotating cursor, skipping workers already marked busy in `skip_busy`.
fn try_dispatch_in_endpoints(
  endpoints: &[WorkerEndpoint],
  preferred: Option<usize>,
  skip_busy: &[bool],
  mut msg: BulkMsg,
) -> Result<usize, BulkMsg> {
  let len = endpoints.len();
  if len == 0 {
    return Err(msg);
  }
  if let Some(pref) = preferred
    && endpoint_eligible(endpoints, skip_busy, pref)
    && let Some(ep) = endpoints.get(pref)
  {
    match ep.tx.try_send(msg) {
      Ok(()) => return Ok(pref),
      Err(err) => msg = unpack_sync_error(err),
    }
  }
  let start = take_cursor(len);
  for offset in 0..len {
    let idx = start.saturating_add(offset).checked_rem(len).unwrap_or(0);
    if preferred == Some(idx) || !endpoint_eligible(endpoints, skip_busy, idx) {
      continue;
    }
    if let Some(ep) = endpoints.get(idx) {
      match ep.tx.try_send(msg) {
        Ok(()) => return Ok(idx),
        Err(err) => msg = unpack_sync_error(err),
      }
    }
  }
  Err(msg)
}

/// Picks one unreserved live worker, registers a [`WaiterGuard`] on its slot, and clones only
/// that single worker's [`Sender`] so an async `send().await` never borrows TLS across `.await`.
fn claim_async_sender() -> Option<(usize, Sender<BulkMsg>, WaiterGuard)> {
  END.with(|slot| {
    let slot = slot.try_borrow().ok()?;
    let end = slot.as_ref()?;
    let len = end.endpoints.len();
    if len == 0 {
      return None;
    }
    let start = take_cursor(len);
    for offset in 0..len {
      let idx = start.saturating_add(offset).checked_rem(len).unwrap_or(0);
      let Some(ep) = end.endpoints.get(idx) else {
        continue;
      };
      if let Some(guard) = ep.token.try_enter_waiter() {
        return Some((idx, ep.tx.clone(), guard));
      }
    }
    None
  })
}

/// Extracts the unsent payload from a [`SyncError`].
fn unpack_sync_error<T>(error: SyncError<T>) -> T {
  match error {
    SyncError::Closed(value) | SyncError::Full(value) | SyncError::NotOnShardThread(value) => value,
  }
}

/// Cooperative step ceiling for inline execution on a shard (`<= STEP_QUANTUM_CEILING_NS`, R9).
fn inline_step_ceiling_ns() -> u64 {
  let cap = crate::config::STEP_QUANTUM_CEILING_NS;
  match slates_rt::futures::step_ceiling_ns() {
    Some(0) | None => cap,
    Some(step) => step.min(cap),
  }
}

/// Runs `items` cooperatively inline with one reusable `S::default()` scratch value (R8 unified
/// fallback for `workers == 0`, absent TLS, off-shard calls, or exhausted sync cells).
async fn run_inline_paced<T, R, S, F>(items: Vec<T>, work: F) -> Vec<R>
where
  S: Default,
  F: Fn(&mut S, T) -> R,
{
  let on_shard = current_shard().is_some();
  let ceiling_ns = inline_step_ceiling_ns();
  let mut turn_began = if on_shard {
    slates_rt::futures::now_ns()
  } else {
    0
  };
  let mut scratch = S::default();
  let mut out = Vec::with_capacity(items.len());
  let mut iter = items.into_iter().peekable();
  while let Some(item) = iter.next() {
    out.push(work(&mut scratch, item));
    update_counts(|counts| {
      counts.inline_items = counts.inline_items.saturating_add(1);
    });
    if on_shard && iter.peek().is_some() {
      let now = slates_rt::futures::now_ns();
      if now.saturating_sub(turn_began) >= ceiling_ns || slates_rt::futures::others_waiting() {
        slates_rt::futures::yield_now().await;
        turn_began = slates_rt::futures::now_ns();
      }
    }
  }
  out
}

/// Outcome carried back on a per-batch MPSC reply channel.
enum BatchOutcome<T, R> {
  /// Completed normally with result `R`.
  Done(R),
  /// Dropped unrun (carries `Some(item)` for inline recovery) or unwound in test (`None`).
  Aborted(Option<T>),
}

/// Single item's completion returned from a helper thread (or inline fallback) to [`BatchRunner`].
struct BatchReply<T, R, S> {
  ran_on: Option<usize>,
  item_idx: usize,
  outcome: BatchOutcome<T, R>,
  scratch: Option<S>,
}

/// Self-reporting wrapper for one dispatched batch item: guarantees exactly one [`BatchReply`] is
/// delivered on `reply_tx` whether executed, dropped unrun on shutdown, or unwound in tests.
struct DispatchedJob<T, R, S, F> {
  item_idx: usize,
  payload: Option<(T, S, F)>,
  reply_tx: Option<Sender<BatchReply<T, R, S>>>,
}

impl<T, R, S, F> DispatchedJob<T, R, S, F>
where
  T: Send + 'static,
  R: Send + 'static,
  S: Send + 'static,
  F: Fn(&mut S, T) -> R + Send + 'static,
{
  fn into_msg(
    item_idx: usize,
    payload: (T, S, F),
    reply_tx: Sender<BatchReply<T, R, S>>,
  ) -> BulkMsg {
    let job = Self {
      item_idx,
      payload: Some(payload),
      reply_tx: Some(reply_tx),
    };
    BulkMsg::Run(Box::new(move |ran_on| job.run(ran_on)))
  }

  fn run(mut self, ran_on: Option<usize>) {
    let Some((item, mut scratch, work)) = self.payload.take() else {
      return;
    };
    let result = work(&mut scratch, item);
    if let Some(tx) = self.reply_tx.take() {
      // Reply channel capacity equals `max_in_flight`, so `try_send` succeeds unless the caller
      // cancelled the batch future and dropped `reply_rx`.
      let _ = tx.try_send(BatchReply {
        ran_on,
        item_idx: self.item_idx,
        outcome: BatchOutcome::Done(result),
        scratch: Some(scratch),
      });
    }
  }
}

impl<T, R, S, F> Drop for DispatchedJob<T, R, S, F> {
  fn drop(&mut self) {
    let Some(tx) = self.reply_tx.take() else {
      return;
    };
    let (item, scratch) = match self.payload.take() {
      Some((item, scratch, _)) => (Some(item), Some(scratch)),
      None => (None, None),
    };
    let _ = tx.try_send(BatchReply {
      ran_on: None,
      item_idx: self.item_idx,
      outcome: BatchOutcome::Aborted(item),
      scratch,
    });
  }
}

/// Bounded per-batch MPSC reply channel endpoints.
type ReplyChannel<T, R, S> = (
  Sender<BatchReply<T, R, S>>,
  ChannelReceiver<BatchReply<T, R, S>>,
);

/// Dynamic work-stealing scheduler for one batch over the shard's [`BulkPoolEnd`].
struct BatchRunner<T, R, S, F> {
  len: usize,
  max_in_flight: usize,
  pending: std::iter::Enumerate<std::vec::IntoIter<T>>,
  work: F,
  reply_tx: Sender<BatchReply<T, R, S>>,
  reply_rx: ChannelReceiver<BatchReply<T, R, S>>,
  /// One already-boxed item that met saturated worker inboxes on `try_send`; retried first on the
  /// next reply or passed directly into `Sender::send().await` without re-boxing or premature
  /// inline execution. Declared after `reply_rx` so cancellation closes `reply_rx` first.
  staged_unsent: Option<BulkMsg>,
  slots: Vec<Option<R>>,
  scratch_pool: Vec<S>,
  /// Per-worker busy flags for THIS batch: caps each batch to at most 1 in-flight item per worker
  /// so a straggler item on one worker never head-of-line blocks sibling items of the same batch
  /// while other workers dynamically steal the remaining work.
  worker_busy: Vec<bool>,
  workers_seen: Vec<bool>,
  in_flight: usize,
  completed: usize,
  offloaded_items: u64,
  inline_items: u64,
}

impl<T, R, S, F> BatchRunner<T, R, S, F>
where
  T: Send + 'static,
  R: Send + 'static,
  S: Default + Send + 'static,
  F: Fn(&mut S, T) -> R + Clone + Send + 'static,
{
  fn new(
    items: Vec<T>,
    work: F,
    worker_slots: usize,
    max_in_flight: usize,
    (reply_tx, reply_rx): ReplyChannel<T, R, S>,
  ) -> Self {
    let len = items.len();
    let mut slots = Vec::with_capacity(len);
    slots.resize_with(len, || None);
    let mut worker_busy = Vec::with_capacity(worker_slots);
    worker_busy.resize(worker_slots, false);
    let mut workers_seen = Vec::with_capacity(worker_slots);
    workers_seen.resize(worker_slots, false);
    Self {
      len,
      max_in_flight,
      pending: items.into_iter().enumerate(),
      work,
      reply_tx,
      reply_rx,
      staged_unsent: None,
      slots,
      scratch_pool: Vec::with_capacity(worker_slots),
      worker_busy,
      workers_seen,
      in_flight: 0,
      completed: 0,
      offloaded_items: 0,
      inline_items: 0,
    }
  }

  /// Takes the previously staged unsent message or boxes the next pending item.
  fn next_message(&mut self) -> Option<BulkMsg> {
    if let Some(msg) = self.staged_unsent.take() {
      return Some(msg);
    }
    let (item_idx, item) = self.pending.next()?;
    let scratch = self.scratch_pool.pop().unwrap_or_default();
    Some(DispatchedJob::into_msg(
      item_idx,
      (item, scratch, self.work.clone()),
      self.reply_tx.clone(),
    ))
  }

  /// Non-blockingly dispatches pending items up to `self.max_in_flight`, preferring `preferred`
  /// first when a hot worker just replied and never queueing a second item of this batch behind a
  /// worker already marked in `self.worker_busy`. Holds any unsent boxed message in
  /// `self.staged_unsent` for the next reply or backpressure send.
  fn fill_nonblocking(&mut self, mut preferred: Option<usize>) {
    while self.in_flight < self.max_in_flight {
      let Some(msg) = self.next_message() else {
        break;
      };
      match try_dispatch_msg(preferred.take(), &self.worker_busy, msg) {
        Ok(worker_idx) => {
          if let Some(busy) = self.worker_busy.get_mut(worker_idx) {
            *busy = true;
          }
          self.in_flight = self.in_flight.saturating_add(1);
        }
        Err(unsent) => {
          self.staged_unsent = Some(unsent);
          break;
        }
      }
    }
  }

  /// Executes an unsent boxed message inline (`ran_on = None`) and immediately drains its
  /// synchronous reply into `self.slots`.
  fn finish_unsent_inline(&mut self, unsent: BulkMsg) {
    if let BulkMsg::Run(job) = unsent {
      job(None);
      self.in_flight = self.in_flight.saturating_add(1);
      if let Ok(Some(reply)) = self.reply_rx.try_recv() {
        self.apply_reply(reply);
      }
    }
  }

  /// Records one completed reply, recycles its scratch state, clears that worker's busy bit, and
  /// recovers unrun items inline.
  fn apply_reply(&mut self, reply: BatchReply<T, R, S>) {
    self.in_flight = self.in_flight.saturating_sub(1);
    if let Some(worker_idx) = reply.ran_on
      && let Some(busy) = self.worker_busy.get_mut(worker_idx)
    {
      *busy = false;
    }
    if let Some(scratch) = reply.scratch {
      self.scratch_pool.push(scratch);
    }
    match reply.outcome {
      BatchOutcome::Done(result) => {
        if let Some(slot) = self.slots.get_mut(reply.item_idx) {
          *slot = Some(result);
        }
        self.completed = self.completed.saturating_add(1);
        if let Some(worker_idx) = reply.ran_on {
          self.offloaded_items = self.offloaded_items.saturating_add(1);
          if let Some(seen) = self.workers_seen.get_mut(worker_idx) {
            *seen = true;
          }
        } else {
          self.inline_items = self.inline_items.saturating_add(1);
        }
      }
      BatchOutcome::Aborted(Some(item)) => {
        self.worker_busy.fill(false);
        let mut scratch = self.scratch_pool.pop().unwrap_or_default();
        let result = (self.work)(&mut scratch, item);
        self.scratch_pool.push(scratch);
        if let Some(slot) = self.slots.get_mut(reply.item_idx) {
          *slot = Some(result);
        }
        self.completed = self.completed.saturating_add(1);
        self.inline_items = self.inline_items.saturating_add(1);
      }
      BatchOutcome::Aborted(None) => {
        self.worker_busy.fill(false);
        self.completed = self.completed.saturating_add(1);
      }
    }
    if self.in_flight == 0 {
      self.worker_busy.fill(false);
    }
  }

  /// Runs the dynamic work-stealing loop until every item in `0..self.len` completes.
  async fn run(mut self) -> Vec<R> {
    self.fill_nonblocking(None);
    while self.completed < self.len {
      if self.in_flight > 0 {
        if !self.step_await_reply().await {
          break;
        }
      } else {
        self.step_backpressure().await;
      }
    }
    self.drain_remaining_inline().await;
    self.finish()
  }

  /// Awaits one completion from any worker and immediately feeds that hot worker next.
  async fn step_await_reply(&mut self) -> bool {
    match self.reply_rx.recv().await {
      Ok(reply) => {
        let hot_worker = reply.ran_on;
        self.apply_reply(reply);
        self.fill_nonblocking(hot_worker);
        true
      }
      Err(_) => false,
    }
  }

  /// Backpressure step when `in_flight == 0` and all unreserved workers were full: awaits room on
  /// one worker inbox via `Sender::send().await` (bounded by `derived_waiters`, zero
  /// `SyncError::Full` at `N >= 64`), falling back to cooperative inline execution only if the
  /// pool is closed or all workers are currently dedicated.
  async fn step_backpressure(&mut self) {
    let Some(msg) = self.next_message() else {
      return;
    };
    let msg = match try_dispatch_msg(None, &self.worker_busy, msg) {
      Ok(worker_idx) => {
        if let Some(busy) = self.worker_busy.get_mut(worker_idx) {
          *busy = true;
        }
        self.in_flight = self.in_flight.saturating_add(1);
        return;
      }
      Err(unsent) => unsent,
    };
    if let Some((worker_idx, tx, _waiter)) = claim_async_sender() {
      match tx.send(msg).await {
        Ok(()) => {
          if let Some(busy) = self.worker_busy.get_mut(worker_idx) {
            *busy = true;
          }
          self.in_flight = self.in_flight.saturating_add(1);
          return;
        }
        Err(err) => {
          self.finish_unsent_inline(unpack_sync_error(err));
          slates_rt::futures::yield_now().await;
          return;
        }
      }
    }
    self.finish_unsent_inline(msg);
    slates_rt::futures::yield_now().await;
  }

  /// Finishes any staged or pending items inline if the reply channel failed off-shard.
  async fn drain_remaining_inline(&mut self) {
    if let Some(unsent) = self.staged_unsent.take() {
      self.finish_unsent_inline(unsent);
      slates_rt::futures::yield_now().await;
    }
    for (item_idx, item) in self.pending.by_ref() {
      let mut scratch = self.scratch_pool.pop().unwrap_or_default();
      let result = (self.work)(&mut scratch, item);
      self.scratch_pool.push(scratch);
      if let Some(slot) = self.slots.get_mut(item_idx) {
        *slot = Some(result);
      }
      self.completed = self.completed.saturating_add(1);
      self.inline_items = self.inline_items.saturating_add(1);
      slates_rt::futures::yield_now().await;
    }
  }

  /// Records per-shard non-vacuity counters and collects results in exact `0..len` input order.
  fn finish(self) -> Vec<R> {
    let workers_used = self.workers_seen.iter().filter(|seen| **seen).count();
    update_counts(|counts| {
      counts.offloaded_items = counts.offloaded_items.saturating_add(self.offloaded_items);
      counts.inline_items = counts.inline_items.saturating_add(self.inline_items);
      if self.offloaded_items > 0 {
        counts.offloaded_batches = counts.offloaded_batches.saturating_add(1);
      }
      if workers_used > 1 {
        counts.multi_worker_batches = counts.multi_worker_batches.saturating_add(1);
      }
      counts.max_workers_used = counts.max_workers_used.max(workers_used);
    });
    let mut out = Vec::with_capacity(self.len);
    for result in self.slots.into_iter().flatten() {
      out.push(result);
    }
    out
  }
}

/// Runs `items` across the daemon's parked helper pool using dynamic work-stealing and returns
/// results in exact input-index order. Reuses one `S::default()` scratch value per active worker
/// across items in the batch (and one total on the `workers == 0` inline path), dropping all
/// scratch values as soon as the batch finishes or cancels.
pub(crate) async fn run_batch_with_state<T, R, S, F>(items: Vec<T>, work: F) -> Vec<R>
where
  T: Send + 'static,
  R: Send + 'static,
  S: Default + Send + 'static,
  F: Fn(&mut S, T) -> R + Clone + Send + 'static,
{
  let len = items.len();
  if len == 0 {
    return Vec::new();
  }
  let worker_slots = active_shard_endpoints();
  if worker_slots == 0 {
    return run_inline_paced(items, work).await;
  }
  let max_in_flight = len.min(worker_slots).max(1);
  let Ok(reply_pair) = channel_with::<BatchReply<T, R, S>>(max_in_flight, worker_slots) else {
    return run_inline_paced(items, work).await;
  };
  BatchRunner::new(items, work, worker_slots, max_in_flight, reply_pair)
    .run()
    .await
}

/// Runs `items` across the daemon's parked helper pool using dynamic work-stealing and returns
/// results in exact input-index order (thin wrapper over [`run_batch_with_state`] with unit
/// scratch state).
pub(crate) async fn run_batch<T, R, F>(items: Vec<T>, work: F) -> Vec<R>
where
  T: Send + 'static,
  R: Send + 'static,
  F: Fn(T) -> R + Clone + Send + 'static,
{
  run_batch_with_state(items, move |_: &mut (), item| work(item)).await
}

/// Runs heterogeneous per-item closures across the daemon's parked helper pool and returns
/// results in exact input-index order (unified over [`run_batch_with_state`]).
pub(crate) async fn run_closures<R>(jobs: Vec<Box<dyn FnOnce() -> R + Send>>) -> Vec<R>
where
  R: Send + 'static,
{
  run_batch_with_state(jobs, |_: &mut (), job: Box<dyn FnOnce() -> R + Send>| job()).await
}

/// Single-job reply sent back from a helper worker to [`JobHandle`].
enum JobReply<R> {
  Done(R),
  Unrun(Box<dyn FnOnce() -> R + Send>),
  Panicked,
}

/// Self-reporting wrapper for a single offloaded job (`spawn_job` / `spawn_dedicated`).
struct SingleJob<R> {
  work: Option<Box<dyn FnOnce() -> R + Send>>,
  reply_tx: Option<Sender<JobReply<R>>>,
}

impl<R: Send + 'static> SingleJob<R> {
  fn into_boxed(work: Box<dyn FnOnce() -> R + Send>, reply_tx: Sender<JobReply<R>>) -> BoxedJob {
    let job = Self {
      work: Some(work),
      reply_tx: Some(reply_tx),
    };
    Box::new(move |_ran_on| job.run())
  }

  fn run(mut self) {
    let Some(work) = self.work.take() else {
      return;
    };
    let result = work();
    if let Some(tx) = self.reply_tx.take() {
      let _ = tx.try_send(JobReply::Done(result));
    }
  }
}

impl<R> Drop for SingleJob<R> {
  fn drop(&mut self) {
    let Some(tx) = self.reply_tx.take() else {
      return;
    };
    let reply = match self.work.take() {
      Some(unrun) => JobReply::Unrun(unrun),
      None => JobReply::Panicked,
    };
    let _ = tx.try_send(reply);
  }
}

/// Internal backing state of a [`JobHandle`].
enum JobState<R> {
  Offloaded(ChannelReceiver<JobReply<R>>),
  Inline(Option<Box<dyn FnOnce() -> R + Send>>),
}

/// Non-blocking handle to one offloaded helper job (returned by [`spawn_job`] or
/// [`DedicatedWorker::spawn`]). Dropping cancels observation safely with zero leaks.
pub(crate) struct JobHandle<R> {
  state: JobState<R>,
  dedicated: bool,
}

impl<R: Send + 'static> JobHandle<R> {
  /// Whether this job was dispatched onto a parked helper OS thread (false when running inline).
  pub(crate) fn is_offloaded(&self) -> bool {
    matches!(self.state, JobState::Offloaded(_))
  }

  /// Whether this job holds an exclusively reserved helper worker.
  pub(crate) fn is_dedicated(&self) -> bool {
    self.dedicated
  }

  /// Non-blocking poll for completion without awaiting; returns `Some(result)` once ready.
  pub(crate) fn try_recv(&mut self) -> Option<R> {
    match &mut self.state {
      JobState::Offloaded(rx) => match rx.try_recv() {
        Ok(Some(JobReply::Done(value))) => {
          update_counts(|counts| {
            counts.offloaded_items = counts.offloaded_items.saturating_add(1);
          });
          Some(value)
        }
        Ok(Some(JobReply::Unrun(job))) => {
          update_counts(|counts| {
            counts.inline_items = counts.inline_items.saturating_add(1);
          });
          Some(job())
        }
        Ok(Some(JobReply::Panicked) | None) | Err(_) => None,
      },
      JobState::Inline(job) => job.take().map(|run| {
        update_counts(|counts| {
          counts.inline_items = counts.inline_items.saturating_add(1);
        });
        run()
      }),
    }
  }

  /// Cooperatively awaits completion of this job on the shard (or executes inline on fallback).
  /// Returns `None` only if the helper closure unwound in a test build or was already taken via
  /// [`Self::try_recv`].
  pub(crate) async fn join(self) -> Option<R> {
    match self.state {
      JobState::Inline(Some(job)) => {
        update_counts(|counts| {
          counts.inline_items = counts.inline_items.saturating_add(1);
        });
        Some(job())
      }
      JobState::Inline(None) => None,
      JobState::Offloaded(mut rx) => match rx.recv().await {
        Ok(JobReply::Done(value)) => {
          update_counts(|counts| {
            counts.offloaded_items = counts.offloaded_items.saturating_add(1);
          });
          Some(value)
        }
        Ok(JobReply::Unrun(job)) => {
          update_counts(|counts| {
            counts.inline_items = counts.inline_items.saturating_add(1);
          });
          Some(job())
        }
        Ok(JobReply::Panicked) | Err(_) => None,
      },
    }
  }
}

/// Non-blockingly submits one finite compute job to any free unreserved helper worker, returning a
/// [`JobHandle`] immediately. When `workers == 0`, TLS is absent, off-shard, or every unreserved
/// inbox is transiently full, returns an inline [`JobHandle`] executed when awaited (zero
/// `SyncError::Full`).
pub(crate) fn spawn_job<R, F>(job: F) -> JobHandle<R>
where
  R: Send + 'static,
  F: FnOnce() -> R + Send + 'static,
{
  let boxed: Box<dyn FnOnce() -> R + Send> = Box::new(job);
  if active_shard_endpoints() == 0 {
    return JobHandle {
      state: JobState::Inline(Some(boxed)),
      dedicated: false,
    };
  }
  let Ok((reply_tx, mut reply_rx)) =
    channel_with::<JobReply<R>>(SINGLE_JOB_REPLY_SLOTS, SINGLE_JOB_REPLY_SLOTS)
  else {
    return JobHandle {
      state: JobState::Inline(Some(boxed)),
      dedicated: false,
    };
  };
  let msg = BulkMsg::Run(SingleJob::into_boxed(boxed, reply_tx));
  match try_dispatch_msg(None, &[], msg) {
    Ok(_) => JobHandle {
      state: JobState::Offloaded(reply_rx),
      dedicated: false,
    },
    Err(unsent) => {
      // Dropping `unsent` triggers `SingleJob::drop`, returning `JobReply::Unrun(boxed)` into
      // `reply_rx` without running the closure eagerly.
      drop(unsent);
      let recovered = match reply_rx.try_recv() {
        Ok(Some(JobReply::Unrun(closure))) => Some(closure),
        _ => None,
      };
      JobHandle {
        state: JobState::Inline(recovered),
        dedicated: false,
      }
    }
  }
}

/// Exclusively reserved parked helper worker that batch dispatch skips until its spawned job
/// completes or this reservation drops (designed for `W12-B1`'s dedicated streaming raw-inflate
/// helper).
pub(crate) struct DedicatedWorker {
  endpoint: WorkerEndpoint,
  guard: DedicatedGuard,
}

impl DedicatedWorker {
  /// Dispatches `job` onto this exclusively reserved worker thread, awaiting inbox room only if
  /// up to `INBOX_SLOTS` prior fast-path batch items are still draining ahead of it.
  pub(crate) async fn spawn<R, F>(self, job: F) -> JobHandle<R>
  where
    R: Send + 'static,
    F: FnOnce() -> R + Send + 'static,
  {
    let boxed: Box<dyn FnOnce() -> R + Send> = Box::new(job);
    let Ok((reply_tx, mut reply_rx)) =
      channel_with::<JobReply<R>>(SINGLE_JOB_REPLY_SLOTS, SINGLE_JOB_REPLY_SLOTS)
    else {
      return JobHandle {
        state: JobState::Inline(Some(boxed)),
        dedicated: false,
      };
    };
    let msg = BulkMsg::Dedicated {
      job: SingleJob::into_boxed(boxed, reply_tx),
      guard: self.guard,
    };
    let sent = match self.endpoint.tx.try_send(msg) {
      Ok(()) => Ok(()),
      Err(SyncError::Full(msg)) => self.endpoint.tx.send(msg).await,
      Err(err) => Err(err),
    };
    match sent {
      Ok(()) => {
        update_counts(|counts| {
          counts.dedicated_spawned = counts.dedicated_spawned.saturating_add(1);
        });
        JobHandle {
          state: JobState::Offloaded(reply_rx),
          dedicated: true,
        }
      }
      Err(err) => {
        drop(unpack_sync_error(err));
        let recovered = match reply_rx.try_recv() {
          Ok(Some(JobReply::Unrun(closure))) => Some(closure),
          _ => None,
        };
        JobHandle {
          state: JobState::Inline(recovered),
          dedicated: false,
        }
      }
    }
  }
}

/// Non-blockingly reserves one idle, uncontended parked helper worker for exclusive streaming
/// execution (e.g., `W12-B1`'s raw pack inflate). Returns `None` on `workers == 0`, absent TLS,
/// off-shard calls, or when every worker is currently reserved or has parked batch waiters,
/// allowing the caller to run inline without ever allocating streaming channels or deadlocking.
pub(crate) fn try_reserve_dedicated() -> Option<DedicatedWorker> {
  current_shard()?;
  END.with(|slot| {
    let slot = slot.try_borrow().ok()?;
    let end = slot.as_ref()?;
    // Prefer claiming from the highest index downward so dedicated helpers sit opposite
    // round-robin batch startup at index 0.
    for ep in end.endpoints.iter().rev() {
      if let Some(guard) = ep.token.try_claim_dedicated() {
        return Some(DedicatedWorker {
          endpoint: ep.clone(),
          guard,
        });
      }
    }
    None
  })
}

/// Reserves one exclusive parked helper and spawns `job` on it, or returns `Err(job)` immediately
/// (with zero boxing) if no uncontended helper worker is available (R8 inline fallback).
pub(crate) async fn spawn_dedicated<R, F>(job: F) -> Result<JobHandle<R>, F>
where
  R: Send + 'static,
  F: FnOnce() -> R + Send + 'static,
{
  let Some(worker) = try_reserve_dedicated() else {
    return Err(job);
  };
  Ok(worker.spawn(job).await)
}

#[cfg(test)]
mod tests {
  use std::sync::atomic::{AtomicUsize, Ordering};
  use std::sync::mpsc;

  use slates_machine::derived;
  use slates_rt::{Runtime, RuntimeConfig, ShardCapacity};

  use super::*;

  /// Builds a lightweight test runtime config with `shards` shards and `tasks_per_shard` tasks.
  fn test_runtime_config(shards: u16, tasks_per_shard: usize) -> RuntimeConfig {
    RuntimeConfig {
      shards,
      tasks_per_shard,
      timers_per_shard: tasks_per_shard,
      ring_entries: 64,
      step_budget_ns: 200_000,
      timer_tick_ns: 1_000_000,
      batch: 32,
      pin: false,
      cores: Vec::new(),
      page_bytes: 4096,
      spin_ns: 0,
      wake_tracking: None,
    }
  }

  /// Runs an async block on shard 0 of a real multi-shard `Runtime`, installing `end` in TLS on
  /// every shard before running `body` and clearing TLS when finished.
  fn run_on_runtime<R: Send + 'static>(
    shards: u16,
    tasks_per_shard: usize,
    pool: &BulkPool,
    body: impl std::future::Future<Output = R> + Send + 'static,
  ) -> R {
    let config = test_runtime_config(shards, tasks_per_shard);
    let runtime = Runtime::start(&config).expect("test runtime starts");
    let shard_ids: Vec<_> = runtime.shard_ids().to_vec();
    let (ready_tx, ready_rx) = mpsc::sync_channel::<()>(shard_ids.len().max(1));
    for shard in &shard_ids {
      let end = pool.end();
      let ready_tx = ready_tx.clone();
      runtime
        .spawn_on(*shard, async move {
          install(end);
          reset_counts();
          let _ = ready_tx.send(());
        })
        .expect("install task spawns");
    }
    for _ in &shard_ids {
      ready_rx.recv().expect("shard installed TLS");
    }
    let (done_tx, done_rx) = mpsc::sync_channel::<R>(1);
    let target = shard_ids[0];
    runtime
      .spawn_on(target, async move {
        let out = body.await;
        let _ = done_tx.send(out);
      })
      .expect("body task spawns");
    let out = done_rx.recv().expect("body task completed");
    for shard in &shard_ids {
      let ready_tx = ready_tx.clone();
      runtime
        .spawn_on(*shard, async move {
          install(None);
          let _ = ready_tx.send(());
        })
        .expect("clear TLS task spawns");
    }
    for _ in &shard_ids {
      ready_rx.recv().expect("shard cleared TLS");
    }
    runtime.shutdown().expect("test runtime shuts down cleanly");
    out
  }

  /// Independent deterministic serial oracle for mixed-cost compute items.
  fn oracle_mix(seed: u64, rounds: u32) -> [u8; 32] {
    let mut state = *blake3::hash(&seed.to_le_bytes()).as_bytes();
    for step in 0..rounds {
      let mut input = [0u8; 36];
      input[..32].copy_from_slice(&state);
      input[32..].copy_from_slice(&step.to_le_bytes());
      state = *blake3::hash(&input).as_bytes();
    }
    state
  }

  /// Reusable scratch state proving `run_batch_with_state` reuses one `S` per active worker
  /// instead of reallocating per item.
  struct CountedScratch {
    reuses: usize,
  }

  static SCRATCH_CONSTRUCTS: AtomicUsize = AtomicUsize::new(0);

  impl Default for CountedScratch {
    fn default() -> Self {
      SCRATCH_CONSTRUCTS.fetch_add(1, Ordering::Relaxed);
      Self { reuses: 0 }
    }
  }

  /// One boxed digest-producing test job.
  type DigestJob = Box<dyn FnOnce() -> [u8; 32] + Send>;

  /// Builds the gated heterogeneous closure list for
  /// `bulk_pool_deterministic_order_and_work_stealing`, returning the closures and the releaser
  /// thread that unblocks item 0 only after all remaining items complete on other workers.
  fn build_gated_work_stealing_jobs(
    total_items: usize,
  ) -> (Vec<DigestJob>, std::thread::JoinHandle<()>) {
    let (gate_tx, gate_rx) = mpsc::sync_channel::<()>(1);
    let (item0_started_tx, item0_started_rx) = mpsc::sync_channel::<()>(1);
    let (siblings_done_tx, siblings_done_rx) = mpsc::sync_channel::<usize>(total_items);
    let siblings = total_items.saturating_sub(1);
    let releaser = std::thread::spawn(move || {
      item0_started_rx.recv().expect("item 0 started on a worker");
      for _ in 0..siblings {
        siblings_done_rx
          .recv()
          .expect("sibling item completed while item 0 was gated");
      }
      gate_tx.send(()).expect("release item 0");
    });
    let mut gate_rx = Some(gate_rx);
    let mut started_tx = Some(item0_started_tx);
    let jobs = (0..total_items)
      .map(|idx| {
        let rounds = if idx % 4 == 0 { 80 } else { 10 };
        if idx == 0 {
          let rx = gate_rx.take().expect("gate_rx present for item 0");
          let started = started_tx.take().expect("started_tx present for item 0");
          Box::new(move || {
            let _ = started.send(());
            let _ = rx.recv();
            oracle_mix(idx as u64, rounds)
          }) as DigestJob
        } else {
          let done = siblings_done_tx.clone();
          Box::new(move || {
            let digest = oracle_mix(idx as u64, rounds);
            let _ = done.send(idx);
            digest
          }) as DigestJob
        }
      })
      .collect();
    (jobs, releaser)
  }

  /// Outputs returned by [`run_work_stealing_suite`].
  struct WorkStealingOut {
    live_workers: usize,
    closure_results: Vec<[u8; 32]>,
    batch_results: Vec<[u8; 32]>,
    scratch_out: Vec<(usize, usize)>,
    scratch_delta: usize,
    counts: BulkCounts,
  }

  /// Runs closures, plain batch, and stateful scratch batch on the shard.
  async fn run_work_stealing_suite(total_items: usize, jobs: Vec<DigestJob>) -> WorkStealingOut {
    let live_workers = worker_count();
    let closure_results = run_closures(jobs).await;
    let inputs: Vec<(u64, u32)> = (0..total_items)
      .map(|idx| (idx as u64, if idx % 4 == 0 { 80 } else { 10 }))
      .collect();
    let batch_results = run_batch(inputs, |(seed, rounds)| oracle_mix(seed, rounds)).await;
    let scratch_before = SCRATCH_CONSTRUCTS.load(Ordering::Relaxed);
    let scratch_out = run_batch_with_state(
      (0..total_items).collect::<Vec<usize>>(),
      |scratch: &mut CountedScratch, idx| {
        scratch.reuses += 1;
        (idx, scratch.reuses)
      },
    )
    .await;
    let scratch_delta = SCRATCH_CONSTRUCTS
      .load(Ordering::Relaxed)
      .saturating_sub(scratch_before);
    WorkStealingOut {
      live_workers,
      closure_results,
      batch_results,
      scratch_out,
      scratch_delta,
      counts: counts(),
    }
  }

  /// Wave 12.1 (`W12-0`): Do: submit 32 heterogeneous-duration items where item 0 blocks on a
  /// deterministic gate until items 1..31 finish on other workers, plus verify `run_batch_with_state`
  /// scratch reuse and `run_closures`. Expect: exact input-index order matching the serial oracle,
  /// non-vacuity `max_workers_used > 1` and `multi_worker_batches >= 1`, and scratch allocations
  /// bounded by worker count.
  #[test]
  fn bulk_pool_deterministic_order_and_work_stealing() {
    let workers = derived!(4, "4 parked helpers for work-stealing proof", ["test"]);
    let waiters = derived!(128, "test inbox waiters", ["test"]);
    let mut pool = BulkPool::start_with(workers, waiters);
    let total_items = 32usize;
    let (jobs, releaser) = build_gated_work_stealing_jobs(total_items);
    let expected: Vec<[u8; 32]> = (0..total_items)
      .map(|idx| oracle_mix(idx as u64, if idx % 4 == 0 { 80 } else { 10 }))
      .collect();

    let out = run_on_runtime(1, 64, &pool, run_work_stealing_suite(total_items, jobs));
    releaser.join().expect("releaser joined cleanly");

    assert_eq!((pool.active_workers(), out.live_workers), (4, 4));
    assert_eq!(
      out.closure_results, expected,
      "run_closures exact index order"
    );
    assert_eq!(out.batch_results, expected, "run_batch exact index order");
    assert!(
      out.scratch_out.len() == total_items
        && out
          .scratch_out
          .iter()
          .enumerate()
          .all(|(expected_idx, (got_idx, reuses))| *got_idx == expected_idx && *reuses >= 1)
    );
    assert!(
      (1..=4).contains(&out.scratch_delta),
      "scratch constructed at most active worker count, got {}",
      out.scratch_delta
    );
    assert!(
      out.counts.max_workers_used > 1 && out.counts.multi_worker_batches >= 1,
      "non-vacuity: work stealing spanned multiple workers, observed {:?}",
      out.counts
    );
    assert_eq!(
      (out.counts.offloaded_items, out.counts.inline_items),
      ((total_items * 3) as u64, 0),
      "all items offloaded across closures, run_batch, and run_batch_with_state"
    );
    pool.stop();
  }

  /// Installs `pool.end()` on every shard of `runtime` and resets per-shard counters.
  fn install_pool_on_all_shards(runtime: &Runtime, pool: &BulkPool) {
    let shard_ids: Vec<_> = runtime.shard_ids().to_vec();
    let (ready_tx, ready_rx) = mpsc::sync_channel::<()>(shard_ids.len());
    for shard in &shard_ids {
      let end = pool.end();
      let ready_tx = ready_tx.clone();
      runtime
        .spawn_on(*shard, async move {
          install(end);
          reset_counts();
          let _ = ready_tx.send(());
        })
        .expect("install spawns");
    }
    for _ in &shard_ids {
      ready_rx.recv().expect("shard ready");
    }
  }

  /// Collects summed `(offloaded_items, inline_items)` across all shards and clears TLS.
  fn collect_and_clear_all_shards(runtime: &Runtime) -> (u64, u64) {
    let shard_ids: Vec<_> = runtime.shard_ids().to_vec();
    let (counts_tx, counts_rx) = mpsc::sync_channel::<BulkCounts>(shard_ids.len());
    for shard in &shard_ids {
      let counts_tx = counts_tx.clone();
      runtime
        .spawn_on(*shard, async move {
          let c = counts();
          install(None);
          let _ = counts_tx.send(c);
        })
        .expect("counts task spawns");
    }
    let mut total_offloaded = 0u64;
    let mut total_inline = 0u64;
    for _ in &shard_ids {
      let c = counts_rx.recv().expect("shard counts received");
      total_offloaded += c.offloaded_items;
      total_inline += c.inline_items;
    }
    (total_offloaded, total_inline)
  }

  /// Wave 12.1 (`W12-0`): Do: spawn 64 concurrent shard tasks across 4 shards simultaneously
  /// submitting 16-item batches onto a 4-worker pool (`INBOX_SLOTS = 2`, 8 total inbox slots — 8x
  /// oversubscribed). Expect: all 64 tasks complete with exact oracle-identical results, zero
  /// `SyncError::Full` failures, and zero lost items.
  #[test]
  fn bulk_pool_high_concurrency_no_full_error() {
    let config = test_runtime_config(4, 64);
    let control = ShardCapacity {
      tasks: 64,
      timers: 64,
    };
    let workers = derived!(4, "4 parked helpers under 64 concurrent tasks", ["test"]);
    let mut pool = BulkPool::start_with(workers, derived_waiters(&config, control));
    let runtime = Runtime::start(&config).expect("4-shard runtime starts");
    install_pool_on_all_shards(&runtime, &pool);

    let shard_ids: Vec<_> = runtime.shard_ids().to_vec();
    let concurrent_tasks = 64usize;
    let items_per_task = 16usize;
    let (done_tx, done_rx) = mpsc::sync_channel::<(usize, Vec<u64>)>(concurrent_tasks);
    for task_id in 0..concurrent_tasks {
      let shard = shard_ids[task_id % shard_ids.len()];
      let done_tx = done_tx.clone();
      runtime
        .spawn_on(shard, async move {
          let inputs: Vec<u64> = (0..items_per_task)
            .map(|item| (task_id as u64) * 1_000 + (item as u64))
            .collect();
          let out = run_batch(inputs, |value| value.wrapping_mul(31).wrapping_add(7)).await;
          let _ = done_tx.send((task_id, out));
        })
        .expect("concurrent batch task spawns");
    }

    let mut seen_tasks = vec![false; concurrent_tasks];
    for _ in 0..concurrent_tasks {
      let (task_id, out) = done_rx.recv().expect("concurrent task completed");
      let expected: Vec<u64> = (0..items_per_task)
        .map(|item| {
          ((task_id as u64) * 1_000 + (item as u64))
            .wrapping_mul(31)
            .wrapping_add(7)
        })
        .collect();
      assert_eq!(out, expected, "task {task_id} exact batch output");
      seen_tasks[task_id] = true;
    }
    assert!(seen_tasks.iter().all(|seen| *seen));

    let (total_offloaded, total_inline) = collect_and_clear_all_shards(&runtime);
    assert_eq!(
      total_offloaded,
      (concurrent_tasks * items_per_task) as u64,
      "all 64 concurrent batches offloaded cleanly without SyncError::Full"
    );
    assert_eq!(total_inline, 0);

    runtime.shutdown().expect("runtime shuts down");
    pool.stop();
  }

  /// Outputs returned by [`run_zero_worker_suite`].
  #[derive(Debug, PartialEq, Eq)]
  struct ZeroWorkerSuiteOut {
    live: usize,
    batch_out: Vec<u64>,
    state_out: Vec<usize>,
    closure_out: Vec<u64>,
    job_out: Option<u64>,
    second_join: Option<u64>,
    dedicated_rejected: Option<u64>,
    observed: BulkCounts,
  }

  /// Exercises all inline fallback entrypoints on a shard with zero workers.
  async fn run_zero_worker_suite() -> ZeroWorkerSuiteOut {
    let live = worker_count();
    let batch_out = run_batch((0u64..12).collect(), |x| x * x + 1).await;
    let state_out = run_batch_with_state((0usize..8).collect(), |acc: &mut usize, x| {
      *acc += x;
      *acc
    })
    .await;
    let jobs: Vec<Box<dyn FnOnce() -> u64 + Send>> = (0u64..5)
      .map(|v| Box::new(move || v + 100) as Box<dyn FnOnce() -> u64 + Send>)
      .collect();
    let closure_out = run_closures(jobs).await;
    let mut handle = spawn_job(|| 42u64);
    assert!(!handle.is_offloaded());
    let job_out = handle.try_recv();
    let second_join = handle.join().await;
    let dedicated_rejected = match spawn_dedicated(|| 99u64).await {
      Ok(_) => None,
      Err(recovered) => Some(recovered()),
    };
    ZeroWorkerSuiteOut {
      live,
      batch_out,
      state_out,
      closure_out,
      job_out,
      second_join,
      dedicated_rejected,
      observed: counts(),
    }
  }

  /// Wave 12.1 (`W12-0`, R8): Do: derive a 0-worker pool (`cpus_at_once <= shards`), verify no
  /// threads spawn, and execute `run_batch`, `run_batch_with_state`, `run_closures`, `spawn_job`,
  /// and `spawn_dedicated` both with `workers == 0` installed and with TLS absent. Expect: exact
  /// identical oracle results inline, `worker_count() == 0`, `spawn_dedicated` returns `Err(job)`
  /// intact, and `inline_items > 0` with `offloaded_items == 0`.
  #[test]
  fn bulk_pool_inline_fallback_zero_workers() {
    let workers = derived_workers(4, 4);
    let mut pool = BulkPool::start_with(workers, derived!(8, "test waiters", ["test"]));
    assert_eq!(
      (
        workers.get(),
        derived_workers(1, 4).get(),
        pool.active_workers(),
        pool.end().is_none(),
      ),
      (0, 0, 0, true),
      "zero-worker pool spawns no helpers and installs no shard end"
    );

    let out = run_on_runtime(1, 32, &pool, run_zero_worker_suite());
    assert_eq!(
      out,
      ZeroWorkerSuiteOut {
        live: 0,
        batch_out: (0u64..12).map(|x| x * x + 1).collect(),
        state_out: vec![0, 1, 3, 6, 10, 15, 21, 28],
        closure_out: vec![100, 101, 102, 103, 104],
        job_out: Some(42),
        second_join: None,
        dedicated_rejected: Some(99),
        observed: BulkCounts {
          offloaded_items: 0,
          inline_items: 12 + 8 + 5 + 1,
          offloaded_batches: 0,
          multi_worker_batches: 0,
          max_workers_used: 0,
          dedicated_spawned: 0,
        },
      }
    );
    pool.stop();
  }

  /// Wave 12.1 (`W12-0`): Do: keep a cloned `BulkPoolEnd` alive while calling `BulkPool::stop()`,
  /// proving the explicit `BulkMsg::Stop` sentinel prevents `WaitedThread::join()` deadlock even
  /// when shard senders outlive `BulkPool`; then verify stale `BulkPoolEnd` degrades cleanly to
  /// inline execution and slots are reusable by a subsequent `BulkPool`.
  #[test]
  fn bulk_pool_clean_shutdown_joins_all_threads() {
    let workers = derived!(4, "4 helpers for early-stop sentinel test", ["test"]);
    let waiters = derived!(64, "test waiters", ["test"]);
    let mut pool = BulkPool::start_with(workers, waiters);
    assert_eq!(pool.active_workers(), 4);

    // Deliberately hold a cloned shard end across `stop()` to prove zero deadlock.
    let dangling_end = pool.end().expect("pool has live end");
    pool.stop();
    assert_eq!(pool.active_workers(), 0);
    assert!(pool.end().is_none());
    // Second stop is idempotent.
    pool.stop();

    // Install the stale end on a runtime shard: `worker_count()` must report 0 and `run_batch`
    // must fall back inline cleanly with zero hang or lost items.
    let config = test_runtime_config(1, 32);
    let runtime = Runtime::start(&config).expect("runtime starts");
    let shard = runtime.shard_ids()[0];
    let (done_tx, done_rx) = mpsc::sync_channel::<(usize, Vec<u64>, BulkCounts)>(1);
    runtime
      .spawn_on(shard, async move {
        install(Some(dangling_end));
        reset_counts();
        let live = worker_count();
        let out = run_batch((0u64..8).collect(), |v| v * 3).await;
        let observed = counts();
        install(None);
        let _ = done_tx.send((live, out, observed));
      })
      .expect("stale-end test task spawns");
    let (live, out, observed) = done_rx.recv().expect("stale-end task completed");
    runtime.shutdown().expect("runtime shuts down");

    assert_eq!(live, 0, "stale stopped pool reports 0 live workers");
    assert_eq!(out, (0u64..8).map(|v| v * 3).collect::<Vec<_>>());
    assert_eq!(observed.offloaded_items, 0);
    assert_eq!(observed.inline_items, 8);

    // Slots released cleanly: starting and dropping a replacement pool works identically.
    let mut replacement = BulkPool::start_with(workers, waiters);
    assert_eq!(replacement.active_workers(), 4);
    replacement.stop();
  }

  /// Wave 12.1 (`W12-0`): Do: start a batch whose helper jobs block on a test gate, cancel
  /// (drop) the awaiting batch future mid-flight while work is in-flight, release the gate, and
  /// run a fresh batch. Expect: zero panic, zero leaked worker waiter bits, zero deadlock, and
  /// subsequent batches complete cleanly with exact oracle results.
  #[test]
  fn bulk_pool_cancellation_drop_leaks_nothing() {
    let workers = derived!(2, "2 helpers for cancellation test", ["test"]);
    let waiters = derived!(64, "test waiters", ["test"]);
    let mut pool = BulkPool::start_with(workers, waiters);
    let tokens: Vec<SlotToken> = pool.handles.iter().map(|h| h.token).collect();

    let config = test_runtime_config(1, 64);
    let runtime = Runtime::start(&config).expect("runtime starts");
    let shard = runtime.shard_ids()[0];
    let end = pool.end();
    let (installed_tx, installed_rx) = mpsc::sync_channel::<()>(1);
    runtime
      .spawn_on(shard, async move {
        install(end);
        reset_counts();
        let _ = installed_tx.send(());
      })
      .expect("install spawns");
    installed_rx.recv().expect("installed");

    // Gate held by test driver so both helpers are busy and the cancelled task is suspended
    // mid-flight at `reply_rx.recv().await` when dropped.
    let (started_tx, started_rx) = mpsc::sync_channel::<()>(8);
    let (release_tx, release_rx) = mpsc::sync_channel::<()>(2);
    let (release_tx2, release_rx2) = mpsc::sync_channel::<()>(2);
    let (worker_done_tx, worker_done_rx) = mpsc::sync_channel::<()>(8);

    let (cancel_handle_tx, cancel_handle_rx) = mpsc::sync_channel::<slates_rt::TaskId>(2);
    runtime
      .spawn_on(shard, async move {
        let mut rxs = [Some(release_rx), Some(release_rx2)];
        let started_a = started_tx.clone();
        let done_a = worker_done_tx.clone();
        // 6 items across 2 workers (INBOX_SLOTS = 2 -> 4 inbox slots): jobs 0 & 1 occupy the two
        // helper threads behind gates, jobs 2 & 3 fill both remaining inbox slots, leaving the
        // inbox 100% full so a second concurrent task parks inside `Sender::send().await`.
        let jobs: Vec<Box<dyn FnOnce() -> usize + Send>> = (0..6usize)
          .map(|idx| {
            let started = started_a.clone();
            let done = done_a.clone();
            let maybe_rx = if idx < rxs.len() {
              rxs[idx].take()
            } else {
              None
            };
            Box::new(move || {
              let _ = started.send(());
              if let Some(rx) = maybe_rx {
                let _ = rx.recv();
              }
              let _ = done.send(());
              idx
            }) as Box<dyn FnOnce() -> usize + Send>
          })
          .collect();
        let recv_waiter = slates_rt::futures::spawn(async move {
          let _ = run_closures(jobs).await;
        })
        .expect("cancellable recv-waiter batch task spawns");
        let _ = cancel_handle_tx.send(recv_waiter);
      })
      .expect("launcher spawns");

    let recv_task_id = cancel_handle_rx
      .recv()
      .expect("received recv-waiter task id");
    // Wait until both helpers have started executing gated jobs (and the 2 remaining inbox slots
    // are filled by the first task's prime pass).
    started_rx.recv().expect("first helper entered job");
    started_rx.recv().expect("second helper entered job");

    // Spawn a second batch occupying the remaining 2 inbox slots (2 workers x INBOX_SLOTS = 4
    // total slots) and a third batch that parks inside `tx.send().await` holding a `WaiterGuard`
    // + `Room` waiter place, then cancel ALL THREE mid-flight!
    let (extra_tasks_tx, extra_tasks_rx) = mpsc::sync_channel::<slates_rt::TaskId>(2);
    runtime
      .spawn_on(shard, async move {
        let fill_waiter = slates_rt::futures::spawn(async move {
          let _ = run_batch((0u64..4).collect(), |x| x).await;
        })
        .expect("cancellable inbox-fill batch task spawns");
        let send_waiter = slates_rt::futures::spawn(async move {
          let _ = run_batch((0u64..4).collect(), |x| x + 1).await;
        })
        .expect("cancellable send-waiter batch task spawns");
        let _ = extra_tasks_tx.send(fill_waiter);
        let _ = extra_tasks_tx.send(send_waiter);
      })
      .expect("send-waiter launcher spawns");
    let fill_task_id = extra_tasks_rx.recv().expect("received fill task id");
    let send_task_id = extra_tasks_rx.recv().expect("received send-waiter task id");

    // Cancel ALL awaiting batch futures mid-flight!
    runtime
      .cancel(send_task_id)
      .expect("cancel send-waiter submitted");
    runtime
      .cancel(fill_task_id)
      .expect("cancel fill-waiter submitted");
    runtime
      .cancel(recv_task_id)
      .expect("cancel recv-waiter submitted");

    // Unblock both gated helpers; their replies hit the closed reply channel and drop cleanly.
    let _ = release_tx.send(());
    let _ = release_tx2.send(());
    worker_done_rx.recv().expect("gated worker 1 finished");
    worker_done_rx.recv().expect("gated worker 2 finished");

    // Subsequent batch must run cleanly and return exact oracle results.
    let (after_tx, after_rx) = mpsc::sync_channel::<Vec<u64>>(1);
    runtime
      .spawn_on(shard, async move {
        let out = run_batch((0u64..16).collect(), |x| x + 10).await;
        install(None);
        let _ = after_tx.send(out);
      })
      .expect("follow-up batch spawns");
    let after = after_rx.recv().expect("follow-up batch completed");
    assert_eq!(after, (0u64..16).map(|x| x + 10).collect::<Vec<_>>());

    // Every worker slot has 0 leaked waiter bits and 0 dedicated bits.
    for token in tokens {
      let word = token
        .slot()
        .expect("valid slot")
        .word
        .load(Ordering::Acquire);
      assert_eq!(word & WAITERS_MASK, 0, "zero leaked waiter count");
      assert_eq!(word & DEDICATED_BIT, 0, "zero leaked dedicated flag");
    }

    runtime.shutdown().expect("runtime shuts down");
    pool.stop();
  }

  /// Wave 12.1 (`W12-0`, `W12-B1` streaming helper invariant): Do: claim one exclusive dedicated
  /// helper that blocks waiting for messages fed by the shard, then run a 32-item `run_batch` on
  /// that same shard BEFORE feeding the dedicated helper's channel. Expect: `run_batch` skips the
  /// dedicated worker (zero deadlock!), completes all 32 items across the remaining helpers, and
  /// releasing the dedicated helper makes its worker available again.
  #[test]
  fn bulk_pool_dedicated_worker_isolated_from_run_batch() {
    let workers = derived!(3, "3 helpers: 1 dedicated + 2 batch", ["test"]);
    let waiters = derived!(64, "test waiters", ["test"]);
    let mut pool = BulkPool::start_with(workers, waiters);

    let (stream_tx, stream_rx) = mpsc::sync_channel::<u64>(4);
    let (stream_started_tx, stream_started_rx) = mpsc::sync_channel::<()>(1);

    let (batch_out, stream_sum, observed) = run_on_runtime(1, 64, &pool, async move {
      let dedicated = spawn_dedicated(move || {
        let _ = stream_started_tx.send(());
        let mut total = 0u64;
        while let Ok(chunk) = stream_rx.recv() {
          total = total.saturating_add(chunk);
        }
        total
      })
      .await
      .ok()
      .expect("dedicated helper claimed");
      assert!(dedicated.is_offloaded());
      assert!(dedicated.is_dedicated());

      // Run a full batch while the dedicated helper is blocked waiting for `stream_tx`.
      // If `run_batch` ever sent an item to the dedicated worker, this `.await` would deadlock.
      let batch = run_batch((0u64..32).collect(), |v| v * 7).await;

      // Now feed the streaming dedicated helper and close its input so it returns its sum.
      stream_tx.send(10).expect("chunk 1 sent");
      stream_tx.send(25).expect("chunk 2 sent");
      drop(stream_tx);
      let sum = dedicated.join().await.expect("dedicated helper returned");

      (batch, sum, counts())
    });

    stream_started_rx.recv().expect("dedicated worker ran");
    assert_eq!(batch_out, (0u64..32).map(|v| v * 7).collect::<Vec<_>>());
    assert_eq!(stream_sum, 35);
    assert_eq!(observed.dedicated_spawned, 1);
    assert!(observed.offloaded_items >= 33);
    pool.stop();
  }

  /// Wave 12.1 (`W12-0`, `Daemon` wiring): Do: start a real `Daemon`, inspect `worker_count()` on
  /// its shard, run a batch through the daemon-installed `BulkPoolEnd`, and stop the daemon.
  /// Expect: `worker_count()` matches `derived_workers(cpus_at_once, shards)`, batch returns exact
  /// oracle results, and `daemon.stop()` joins cleanly.
  #[test]
  fn daemon_installs_bulk_pool_and_stops_cleanly() {
    let profile = crate::daemon::test_profile();
    let expected_workers = derived_workers(profile.facts.cpus_at_once(), 1).get();
    let daemon = crate::daemon::audit_daemon();
    let (batch_tx, batch_rx) = mpsc::sync_channel::<Vec<u64>>(1);
    let observed = crate::daemon::observe_first(&daemon, move |_state| {
      let workers = worker_count();
      let handle = slates_rt::futures::spawn(async move {
        let out = run_batch((0u64..16).collect(), |v| v * 5 + 1).await;
        let _ = batch_tx.send(out);
      })
      .expect("spawn batch on real daemon shard");
      let _ = slates_rt::futures::detach(handle);
      workers
    });
    assert_eq!(
      observed, expected_workers,
      "daemon shard TLS exposes derived_workers(cpus_at_once, shards)"
    );
    let batch_out = batch_rx
      .recv()
      .expect("batch completed on real daemon shard");
    assert_eq!(batch_out, (0u64..16).map(|v| v * 5 + 1).collect::<Vec<_>>());
    daemon.stop();
  }
}
