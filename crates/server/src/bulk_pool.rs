//! Unified parked non-spinning bulk-compute helper pool (Wave 12.1, R2, R3, R8, R9).
//!
//! Unlocks logical CPUs in budget outside the daemon's spinning shard count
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
//!   no shard TLS pool is installed, `run_batch` / `run_batch_with_state` / `run_closures` /
//!   `spawn_job` execute cooperatively inline under A-783 quantum + step-ceiling pacing with
//!   deterministic input-index ordering. When polled with a non-`slates-rt` waker, batch
//!   entrypoints fall back inline while already-offloaded [`JobHandle::join`] and
//!   [`DedicatedHandle::join`] preserve live or buffered replies via `try_recv` + `yield_now`
//!   instead of discarding them.
//! - **Dedicated-worker isolation:** Both non-blocking batch `try_send` and async `send().await`
//!   hold a [`WaiterGuard`] (`waiters > 0`). [`try_reserve_dedicated`] atomically claims an
//!   uncontended worker (`CAS(gen << 32 -> (gen << 32) | DEDICATED_BIT)` requiring `waiters == 0`),
//!   forming a linearizable fence: every prior batch `try_send` happened-before
//!   [`BulkMsg::Dedicated`] in FIFO inbox order, and zero batch items can enqueue behind it while
//!   reserved. [`DedicatedWorker::spawn`] / [`spawn_dedicated`] return
//!   `Result<DedicatedHandle<R>, F>`: `Ok` is guaranteed offloaded on an exclusive helper OS
//!   thread, failure returns `Err(job)` intact, and an unrun drop on shutdown/abort returns a
//!   typed [`DedicatedError`] — never executing a blocking streaming closure inline on a shard.
//! - **Unwind-safe shutdown & cancellation safety:** Helper threads are spawned via
//!   `slates_rt::registry::spawn_waited` (`WaitedThread`) and hold an RAII [`WorkerExitGuard`]
//!   that sets `STOPPING_BIT` on any exit or panic (and before sending panic replies or releasing
//!   `DEDICATED_BIT`). [`BulkPool`] is constructed before `Runtime` in `Daemon::start_with_fleet`,
//!   sets `STOPPING_BIT`, runs a non-blocking `try_send(BulkMsg::Stop)` pass across all workers
//!   before blocking on full inboxes, and joins every thread cleanly in `stop()` / `Drop`.
//!   Dropping an awaiting batch future, [`JobHandle`], or [`DedicatedHandle`] mid-flight releases
//!   `Room` waiters and slot waiter counts immediately without leaking or stalling later work.

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Poll, Waker};

use slates_machine::{Derived, derived};
use slates_rt::registry::{WaitedThread, current_shard, spawn_waited};
use slates_rt::sync::cell::MAX_CELLS;
use slates_rt::sync::{ChannelReceiver, Sender, SyncError, channel_with};
use slates_rt::{RuntimeConfig, ShardCapacity};

/// Derived: double-buffered per-worker inbox depth (one job executing on the helper thread while
/// one queued successor overlaps cross-thread handoff latency; R3).
pub(crate) const INBOX_SLOTS: usize = 2;

/// Shape: upper bound on concurrent parked helper threads across all live [`BulkPool`] instances
/// in one process, decoupled from 32-bit shard waker limits (`SlotToken::index` is `u16`;
/// 4,096 slots x 128 B = 512 KiB static BSS, untouched pages unmapped; accommodates 64-core
/// parallel `cargo test` runs: `64 * 63 = 4,032 < 4,096`).
const MAX_POOL_SLOTS: usize = 4096;

/// Format: bit shift placing a worker slot's 32-bit generation in the upper half of its packed
/// `AtomicU64` coordination word (even = free, odd = claimed by a live helper thread).
const GEN_SHIFT: u32 = 32;

/// Format: bit 31 of a worker slot's coordination word; marks a worker exclusively reserved by a
/// [`DedicatedWorker`] so batch dispatch skips it.
const DEDICATED_BIT: u64 = 1_u64 << 31;

/// Format: bit 30 of a worker slot's coordination word; set by [`BulkPool::stop`] or helper exit
/// before channel teardown so shard senders stop enqueueing new jobs immediately.
const STOPPING_BIT: u64 = 1_u64 << 30;

/// Format: low 30 bits of a worker slot's coordination word counting shard tasks currently
/// dispatching via `try_send` or parked in async `Sender::send().await` on that worker's inbox;
/// [`SlotToken::try_claim_dedicated`] requires `waiters == 0` so no batch send can race past
/// `DEDICATED_BIT`.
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
  fn is_batch_available(self) -> bool {
    self.slot().is_some_and(|slot| {
      let word = slot.word.load(Ordering::Acquire);
      (word >> GEN_SHIFT) == self.generation && (word & (DEDICATED_BIT | STOPPING_BIT)) == 0
    })
  }

  /// Increments the active batch-sender count (`waiters`) if this worker is live, non-dedicated,
  /// and non-stopping. Held across both non-blocking `try_send` and async `send().await`; the
  /// returned [`WaiterGuard`] decrements atomically on drop (including cancellation).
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

/// RAII guard decrementing a worker's active batch-sender count on completion or drop.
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

/// RAII guard held for the entire lifetime of a helper OS thread so normal exit, channel close,
/// or panic unwind always sets `STOPPING_BIT` on its slot.
struct WorkerExitGuard(SlotToken);

impl Drop for WorkerExitGuard {
  fn drop(&mut self) {
    let _ = slates_hg::revlog_chunk::let_go();
    self.0.mark_stopping();
  }
}

/// Armed around a dedicated job body so an unwind sets `STOPPING_BIT` BEFORE [`DedicatedGuard`]
/// drops and clears `DEDICATED_BIT`, preventing any shard from claiming the dying worker.
struct WorkerPanicGuard(Option<SlotToken>);

impl WorkerPanicGuard {
  fn disarm(&mut self) {
    self.0 = None;
  }
}

impl Drop for WorkerPanicGuard {
  fn drop(&mut self) {
    if let Some(token) = self.0 {
      token.mark_stopping();
    }
  }
}

/// Derived worker count for the daemon's parked bulk-compute helper pool: logical CPUs in budget
/// outside the spinning shard count, naturally zero when `cpus_at_once <= shards` (R3, R8).
pub(crate) fn derived_workers(cpus_at_once: usize, shards: u16) -> Derived<usize> {
  derived!(
    cpus_at_once.saturating_sub(usize::from(shards)),
    "logical CPUs in budget outside spinning shards",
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

/// Derived: number of disjoint `BulkPool` roles concurrently needed by pipelined VCS intake (`1`
/// dedicated streaming inflate helper + `1` parallel batch compute pool for SHA-1DC and delta-forest
/// callbacks), capping concurrent dedicated reservations at `live_workers / BULK_POOL_ROLES` when
/// `live_workers >= 2` so at least half of live helpers always stay available for batch callbacks
/// under concurrent pushes (R3).
const BULK_POOL_ROLES: usize = 2;

/// Pure derivation of the maximum concurrent dedicated helpers reservable from `live_workers`:
/// `live_workers` when `<= 1` (single-helper degenerate pool, R8) and
/// `live_workers / BULK_POOL_ROLES` when `live_workers >= 2`, reserving at least
/// `live_workers - cap >= 1` live helpers strictly for batch callbacks.
pub(crate) fn max_dedicated_workers(live_workers: usize) -> usize {
  if live_workers <= 1 {
    live_workers
  } else {
    live_workers.checked_div(BULK_POOL_ROLES).unwrap_or(0)
  }
}

/// Opaque handle allowing a [`BulkCallback`] RAII guard to mark its helper worker stopping on
/// panic unwind BEFORE emitting its `Aborted` reply (matching `DispatchedJob::drop`).
#[derive(Clone, Copy)]
pub(crate) struct WorkerStopToken(SlotToken);

impl WorkerStopToken {
  /// Marks the executing helper worker stopping so shards immediately stop dispatching to it.
  pub(crate) fn mark_stopping(self) {
    self.0.mark_stopping();
  }
}

/// Type-erased unit of work passed to a parked helper thread (`Some((worker_idx, token))` when
/// executed on helper `worker_idx`, `None` when executed inline on fallback).
type BoxedJob = Box<dyn FnOnce(Option<(usize, SlotToken)>) + Send + 'static>;

/// Type-erased callback dispatched to a parked helper thread with its `worker_idx` and
/// [`WorkerStopToken`] (used by streaming multi-worker schedulers like `GitVerifyPool` and
/// `DeltaForestPool` that bring their own shared completion channel without `Arc` or locks; R2).
pub(crate) type BulkCallback = Box<dyn FnOnce(usize, WorkerStopToken) + Send + 'static>;

/// Message carried over one helper thread's bounded inbox channel.
enum BulkMsg {
  /// Standard batch or one-shot job.
  Run(BoxedJob),
  /// Streaming scheduler callback carrying its own completion/abort channel.
  Callback(BulkCallback),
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
    let count = workers.get().min(MAX_POOL_SLOTS);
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
  /// cloned shard senders still exist: marks every slot stopping, wakes idle/non-full workers in
  /// a non-blocking pass before blocking on full inboxes, joins every [`WaitedThread`], and then
  /// releases every generational slot.
  pub(crate) fn stop(&mut self) {
    let mut handles = std::mem::take(&mut self.handles);
    mark_all_stopping(&handles);
    let deferred = try_send_stop_pass(&mut handles);
    for tx in deferred {
      send_stop(&tx);
    }
    join_and_release_all(handles);
  }
}

impl Drop for BulkPool {
  fn drop(&mut self) {
    self.stop();
  }
}

/// Marks every worker slot stopping so shard senders refuse new work before shutdown messages.
fn mark_all_stopping(handles: &[WorkerHandle]) {
  for handle in handles {
    handle.token.mark_stopping();
  }
}

/// Non-blocking first pass of [`BulkPool::stop`]: delivers [`BulkMsg::Stop`] to every idle or
/// non-full worker immediately so they exit in parallel, returning full senders for the blocking
/// second pass.
fn try_send_stop_pass(handles: &mut [WorkerHandle]) -> Vec<Sender<BulkMsg>> {
  let mut deferred = Vec::new();
  for handle in handles {
    let Some(tx) = handle.tx.take() else {
      continue;
    };
    match tx.try_send(BulkMsg::Stop) {
      Ok(()) | Err(SyncError::Closed(_)) => {}
      Err(SyncError::Full(_) | SyncError::NotOnShardThread(_)) => deferred.push(tx),
    }
  }
  deferred
}

/// Joins every helper thread in `handles` and releases its generational slot afterward.
fn join_and_release_all(handles: Vec<WorkerHandle>) {
  for mut handle in handles {
    if let Some(thread) = handle.thread.take()
      && thread.join().is_err()
    {
      slates_machine::log_line!("slates-server: a bulk pool helper thread panicked");
    }
    handle.token.release();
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
  match spawn_waited(builder, move || worker_loop(inbox, worker_idx, token)) {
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

/// Executes one received [`BulkMsg`] on helper `worker_idx`, returning `false` on [`BulkMsg::Stop`].
fn run_worker_msg(msg: BulkMsg, worker_idx: usize, token: SlotToken) -> bool {
  match msg {
    BulkMsg::Run(job) => {
      job(Some((worker_idx, token)));
      true
    }
    BulkMsg::Callback(job) => {
      let mut panic_stop = WorkerPanicGuard(Some(token));
      job(worker_idx, WorkerStopToken(token));
      panic_stop.disarm();
      true
    }
    BulkMsg::Dedicated { job, guard } => {
      let _guard = guard;
      let mut panic_stop = WorkerPanicGuard(Some(token));
      job(Some((worker_idx, token)));
      panic_stop.disarm();
      true
    }
    BulkMsg::Stop => false,
  }
}

/// Parked OS-thread worker loop: drains queued jobs, releases thread-local `revlog_chunk` zstd
/// scratch whenever the inbox empties before parking in `blocking_recv()` (zero idle TLS RSS),
/// and exits cleanly on [`BulkMsg::Stop`] or channel close. [`WorkerExitGuard`] releases TLS and
/// sets `STOPPING_BIT` on any exit or panic unwind.
fn worker_loop(mut inbox: ChannelReceiver<BulkMsg>, worker_idx: usize, token: SlotToken) {
  let _exit_guard = WorkerExitGuard(token);
  loop {
    let msg = match inbox.try_recv() {
      Ok(Some(msg)) => msg,
      Ok(None) => {
        let _ = slates_hg::revlog_chunk::let_go();
        match inbox.blocking_recv() {
          Ok(msg) => msg,
          Err(_) => break,
        }
      }
      Err(_) => break,
    };
    if !run_worker_msg(msg, worker_idx, token) {
      break;
    }
  }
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

/// Test-only RAII guard clearing this shard thread's [`BulkPoolEnd`] so differential tests can
/// compare `0`-worker inline execution against the live `BulkPool` path with zero production mode
/// switches (R8).
#[cfg(test)]
pub(crate) struct TestInlineGuard {
  saved: Option<BulkPoolEnd>,
}

#[cfg(test)]
impl TestInlineGuard {
  /// Temporarily disables `BulkPool` dispatch on the calling shard thread until dropped.
  pub(crate) fn disable() -> Self {
    let saved = END.with(|slot| slot.try_borrow_mut().ok().and_then(|mut slot| slot.take()));
    NEXT_WORKER.with(|cursor| cursor.set(0));
    Self { saved }
  }
}

#[cfg(test)]
impl Drop for TestInlineGuard {
  fn drop(&mut self) {
    install(self.saved.take());
  }
}

/// Updates this thread's [`COUNTS`] via `update`.
fn update_counts(update: impl FnOnce(&mut BulkCounts)) {
  COUNTS.with(|counts| {
    let mut now = counts.get();
    update(&mut now);
    counts.set(now);
  });
}

/// Total endpoint slots installed on this shard thread when running inside a `slates-rt` shard
/// with at least one batch-available worker; returns `0` off-shard or when all workers are
/// stopping or exclusively dedicated so callers take the direct inline path without boxing.
fn active_shard_endpoints() -> usize {
  if current_shard().is_none() {
    return 0;
  }
  END.with(|slot| {
    slot.try_borrow().ok().map_or(0, |slot| {
      slot.as_ref().map_or(0, |end| {
        if end.endpoints.iter().any(|ep| ep.token.is_batch_available()) {
          end.endpoints.len()
        } else {
          0
        }
      })
    })
  })
}

/// Whether at least one installed worker endpoint is currently live, non-dedicated, and
/// non-stopping.
pub(crate) fn has_batch_available_worker() -> bool {
  END.with(|slot| {
    slot.try_borrow().ok().is_some_and(|slot| {
      slot
        .as_ref()
        .is_some_and(|end| end.endpoints.iter().any(|ep| ep.token.is_batch_available()))
    })
  })
}

/// Whether at least one installed worker endpoint is batch-available and not marked busy in
/// `skip_busy`.
pub(crate) fn has_eligible_worker(skip_busy: &[bool]) -> bool {
  END.with(|slot| {
    slot.try_borrow().ok().is_some_and(|slot| {
      slot.as_ref().is_some_and(|end| {
        end.endpoints.iter().enumerate().any(|(idx, ep)| {
          !skip_busy.get(idx).copied().unwrap_or(false) && ep.token.is_batch_available()
        })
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

/// Attempts a non-blocking send onto endpoint `idx` while holding a [`WaiterGuard`]. Holding
/// `waiters > 0` across `ep.tx.try_send` prevents [`SlotToken::try_claim_dedicated`] from
/// succeeding concurrently, establishing a happens-before edge so every prior batch item is
/// enqueued strictly ahead of [`BulkMsg::Dedicated`] in FIFO inbox order.
fn try_send_on_endpoint(
  endpoints: &[WorkerEndpoint],
  skip_busy: &[bool],
  idx: usize,
  msg: BulkMsg,
) -> Result<(), BulkMsg> {
  if skip_busy.get(idx).copied().unwrap_or(false) {
    return Err(msg);
  }
  let Some(ep) = endpoints.get(idx) else {
    return Err(msg);
  };
  let Some(_waiter) = ep.token.try_enter_waiter() else {
    return Err(msg);
  };
  ep.tx.try_send(msg).map_err(unpack_sync_error)
}

/// Scans `endpoints` from this shard's rotating cursor, skipping `preferred` (already attempted)
/// and any workers marked busy in `skip_busy`.
fn scan_endpoints_from_cursor(
  endpoints: &[WorkerEndpoint],
  preferred: Option<usize>,
  skip_busy: &[bool],
  mut msg: BulkMsg,
) -> Result<usize, BulkMsg> {
  let len = endpoints.len();
  let start = take_cursor(len);
  for offset in 0..len {
    let idx = start.saturating_add(offset).checked_rem(len).unwrap_or(0);
    if preferred == Some(idx) {
      continue;
    }
    match try_send_on_endpoint(endpoints, skip_busy, idx, msg) {
      Ok(()) => return Ok(idx),
      Err(unsent) => msg = unsent,
    }
  }
  Err(msg)
}

/// Non-blocking dispatch scan over `endpoints`, trying `preferred` first and then scanning from
/// this shard's rotating cursor, skipping workers already marked busy in `skip_busy`.
fn try_dispatch_in_endpoints(
  endpoints: &[WorkerEndpoint],
  preferred: Option<usize>,
  skip_busy: &[bool],
  mut msg: BulkMsg,
) -> Result<usize, BulkMsg> {
  if endpoints.is_empty() {
    return Err(msg);
  }
  if let Some(pref) = preferred {
    match try_send_on_endpoint(endpoints, skip_busy, pref, msg) {
      Ok(()) => return Ok(pref),
      Err(unsent) => msg = unsent,
    }
  }
  scan_endpoints_from_cursor(endpoints, preferred, skip_busy, msg)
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

/// Pure predicate mirroring `slates_rt::waker::polling_task` via public APIs: `true` iff `waker`
/// belongs to the shard's currently running `slates-rt` task (including 32-bit slot-only wakers).
fn is_current_slates_waker(waker: &Waker) -> bool {
  let Some(carried) = slates_rt::waker::word_of(waker) else {
    return false;
  };
  let Some(current) = slates_rt::futures::current_task() else {
    return false;
  };
  let current = current.0;
  current.shard() == carried.shard()
    && current.slot() == carried.slot()
    && (carried.generation() == current.generation()
      || carried.generation() == slates_mem::Encoded::ANY_GENERATION)
}

/// Zero-cost `poll_fn` probe returning `true` iff this future is currently polled by the active
/// `slates-rt` shard task with its own waker. Returns `false` off-shard or under foreign wakers
/// such as `Waker::noop()`.
async fn polling_on_slates_task() -> bool {
  std::future::poll_fn(|cx| Poll::Ready(is_current_slates_waker(cx.waker()))).await
}

/// Cooperative step ceiling for inline execution on a shard (`<= STEP_QUANTUM_CEILING_NS`, R9).
fn inline_step_ceiling_ns() -> u64 {
  let cap = crate::config::STEP_QUANTUM_CEILING_NS;
  match slates_rt::futures::step_ceiling_ns() {
    Some(0) | None => cap,
    Some(step) => step.min(cap),
  }
}

/// A-783 cooperative inline pacer shared by [`run_inline_paced`] and [`BatchRunner`] inline
/// recovery: checks `others_waiting()` only once a shard quantum (`step_budget_ns`) has elapsed
/// since the last check, and enforces `inline_step_ceiling_ns()` as a hard turn cap (R9).
struct InlinePacer {
  can_yield: bool,
  quantum_ns: u64,
  ceiling_ns: u64,
  turn_began_ns: u64,
  last_check_ns: u64,
}

impl InlinePacer {
  fn new(can_yield: bool) -> Self {
    let ceiling_ns = inline_step_ceiling_ns();
    let quantum_ns = slates_rt::futures::step_budget_ns()
      .filter(|&step| step > 0)
      .map_or(ceiling_ns, |step| step.min(ceiling_ns));
    let now = if can_yield {
      slates_rt::futures::now_ns()
    } else {
      0
    };
    Self {
      can_yield,
      quantum_ns,
      ceiling_ns,
      turn_began_ns: now,
      last_check_ns: now,
    }
  }

  fn reset_turn(&mut self) {
    if self.can_yield {
      let now = slates_rt::futures::now_ns();
      self.turn_began_ns = now;
      self.last_check_ns = now;
    }
  }

  async fn maybe_yield(&mut self) {
    if !self.can_yield {
      return;
    }
    let now = slates_rt::futures::now_ns();
    let hit_ceiling = now.saturating_sub(self.turn_began_ns) >= self.ceiling_ns;
    let should_yield = if hit_ceiling {
      true
    } else if now.saturating_sub(self.last_check_ns) >= self.quantum_ns {
      self.last_check_ns = now;
      slates_rt::futures::others_waiting()
    } else {
      false
    };
    if should_yield {
      slates_rt::futures::yield_now().await;
      self.reset_turn();
    }
  }
}

/// Runs `items` cooperatively inline with one reusable `S::default()` scratch value (R8 unified
/// fallback for `workers == 0`, absent TLS, off-shard or foreign-waker calls, all workers
/// dedicated, or exhausted sync cells).
async fn run_inline_paced<T, R, S, F>(items: Vec<T>, work: F, can_yield: bool) -> Vec<R>
where
  S: Default,
  F: Fn(&mut S, T) -> R,
{
  let mut pacer = InlinePacer::new(can_yield);
  let mut scratch = S::default();
  let mut out = Vec::with_capacity(items.len());
  let mut iter = items.into_iter().peekable();
  while let Some(item) = iter.next() {
    out.push(work(&mut scratch, item));
    update_counts(|counts| {
      counts.inline_items = counts.inline_items.saturating_add(1);
    });
    if iter.peek().is_some() {
      pacer.maybe_yield().await;
    }
  }
  out
}

/// Outcome carried back on a per-batch MPSC reply channel.
enum BatchOutcome<T, R> {
  /// Completed normally with result `R`.
  Done(R),
  /// Dropped unrun (carries `Some(item)` for paced inline recovery) or unwound inside the user
  /// closure in a debug/test build (`None`, where release builds abort on panic).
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
  worker_token: Option<SlotToken>,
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
      worker_token: None,
    };
    BulkMsg::Run(Box::new(move |ctx| job.run(ctx)))
  }

  fn run(mut self, ctx: Option<(usize, SlotToken)>) {
    let Some((item, mut scratch, work)) = self.payload.take() else {
      return;
    };
    let (ran_on, worker_token) = match ctx {
      Some((idx, token)) => (Some(idx), Some(token)),
      None => (None, None),
    };
    self.worker_token = worker_token;
    let result = work(&mut scratch, item);
    self.worker_token = None;
    if let Some(tx) = self.reply_tx.take() {
      // Reply channel capacity is `max_in_flight + 1`, so `try_send` succeeds unless the caller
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
      None => {
        if let Some(token) = self.worker_token.take() {
          token.mark_stopping();
        }
        (None, None)
      }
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
  /// next reply or passed directly into `Sender::send().await` without re-boxing. Declared after
  /// `reply_rx` so cancellation closes `reply_rx` first.
  staged_unsent: Option<BulkMsg>,
  /// Unrun items recovered via `BatchOutcome::Aborted(Some(item))`, bounded by `max_in_flight`
  /// and executed inline under `self.pacer`.
  inline_queue: Vec<(usize, T)>,
  slots: Vec<Option<R>>,
  scratch_pool: Vec<S>,
  /// Per-worker busy flags for THIS batch: caps each batch to at most 1 in-flight item per worker
  /// so a straggler item on one worker never head-of-line blocks sibling items of the same batch
  /// while other workers dynamically steal the remaining work.
  worker_busy: Vec<bool>,
  workers_seen: Vec<bool>,
  pacer: InlinePacer,
  fallback_inline_only: bool,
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
      inline_queue: Vec::new(),
      slots,
      scratch_pool: Vec::with_capacity(worker_slots),
      worker_busy,
      workers_seen,
      pacer: InlinePacer::new(true),
      fallback_inline_only: false,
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

  /// Marks `worker_idx` busy for this batch and increments `in_flight`.
  fn mark_dispatched(&mut self, worker_idx: usize) {
    if let Some(busy) = self.worker_busy.get_mut(worker_idx) {
      *busy = true;
    }
    self.in_flight = self.in_flight.saturating_add(1);
  }

  /// Non-blockingly dispatches pending items up to `self.max_in_flight`, preferring `preferred`
  /// first when a hot worker just replied and avoiding boxing when no eligible worker exists.
  fn fill_nonblocking(&mut self, mut preferred: Option<usize>) {
    while self.in_flight < self.max_in_flight {
      if self.staged_unsent.is_none() && !has_eligible_worker(&self.worker_busy) {
        break;
      }
      let Some(msg) = self.next_message() else {
        break;
      };
      match try_dispatch_msg(preferred.take(), &self.worker_busy, msg) {
        Ok(worker_idx) => self.mark_dispatched(worker_idx),
        Err(unsent) => {
          self.staged_unsent = Some(unsent);
          break;
        }
      }
    }
  }

  /// Stores one finished item result into `self.slots[item_idx]` and updates batch counters.
  fn store_result(&mut self, item_idx: usize, result: R, ran_on: Option<usize>) {
    if let Some(slot) = self.slots.get_mut(item_idx) {
      *slot = Some(result);
    }
    self.completed = self.completed.saturating_add(1);
    if let Some(worker_idx) = ran_on {
      self.offloaded_items = self.offloaded_items.saturating_add(1);
      if let Some(seen) = self.workers_seen.get_mut(worker_idx) {
        *seen = true;
      }
    } else {
      self.inline_items = self.inline_items.saturating_add(1);
    }
  }

  /// Runs one pending or recovered item directly inline without boxing or channel traffic.
  fn run_item_inline(&mut self, item_idx: usize, item: T) {
    let mut scratch = self.scratch_pool.pop().unwrap_or_default();
    let result = (self.work)(&mut scratch, item);
    self.scratch_pool.push(scratch);
    self.store_result(item_idx, result, None);
  }

  /// Executes an unsent boxed message inline (`ctx = None`) and drains every buffered reply from
  /// `self.reply_rx`. Reply capacity is `max_in_flight + 1`, so `job(None)` never hits `Full`
  /// even when all `max_in_flight` worker replies are already queued in `self.reply_rx`.
  fn finish_unsent_inline(&mut self, unsent: BulkMsg) {
    if let BulkMsg::Run(job) = unsent {
      self.in_flight = self.in_flight.saturating_add(1);
      job(None);
      while let Ok(Some(reply)) = self.reply_rx.try_recv() {
        self.apply_reply(reply);
      }
    }
  }

  /// Records the outcome of one completed or aborted reply without blocking or unpaced work.
  fn record_outcome(
    &mut self,
    item_idx: usize,
    ran_on: Option<usize>,
    outcome: BatchOutcome<T, R>,
  ) {
    match outcome {
      BatchOutcome::Done(result) => self.store_result(item_idx, result, ran_on),
      BatchOutcome::Aborted(Some(item)) => {
        self.worker_busy.fill(false);
        self.inline_queue.push((item_idx, item));
      }
      BatchOutcome::Aborted(None) => {
        self.worker_busy.fill(false);
        self.completed = self.completed.saturating_add(1);
      }
    }
  }

  /// Records one completed reply, recycles its scratch state, clears that worker's busy bit, and
  /// queues any unrun item onto `self.inline_queue` for paced recovery.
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
    self.record_outcome(reply.item_idx, reply.ran_on, reply.outcome);
    if self.in_flight == 0 {
      self.worker_busy.fill(false);
    }
  }

  /// Executes all recovered `Aborted(Some(item))` items inline, paced against A-783 quantum and
  /// `inline_step_ceiling_ns()`.
  async fn drain_inline_queue(&mut self) {
    while let Some((item_idx, item)) = self.inline_queue.pop() {
      self.run_item_inline(item_idx, item);
      if self.completed < self.len {
        self.pacer.maybe_yield().await;
      }
    }
  }

  /// Runs pending items directly inline without boxing or channel round-trips while no
  /// batch-available worker exists (or `fallback_inline_only` is active).
  async fn run_inline_while_unavailable(&mut self) {
    while self.fallback_inline_only || !has_batch_available_worker() {
      let Some((item_idx, item)) = self.pending.next() else {
        break;
      };
      self.run_item_inline(item_idx, item);
      if self.completed < self.len {
        self.pacer.maybe_yield().await;
      }
    }
  }

  /// Runs the dynamic work-stealing loop until every item in `0..self.len` completes.
  async fn run(mut self) -> Vec<R> {
    self.fill_nonblocking(None);
    while self.completed < self.len {
      if !self.inline_queue.is_empty() {
        self.drain_inline_queue().await;
      } else if self.in_flight > 0 {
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

  /// Non-blocking drain used only if a caller swapped to a non-slates waker mid-batch after items
  /// were already in flight, ensuring zero in-flight items are silently lost.
  async fn poll_in_flight_nonblocking(&mut self) -> bool {
    let mut progressed = false;
    while let Ok(Some(reply)) = self.reply_rx.try_recv() {
      self.apply_reply(reply);
      progressed = true;
    }
    if !progressed && self.in_flight > 0 {
      slates_rt::futures::yield_now().await;
    }
    true
  }

  /// Receives the next buffered reply without resetting `pacer`, or suspends in `recv().await`
  /// and resets `pacer` on resume.
  async fn next_reply(&mut self) -> Result<BatchReply<T, R, S>, SyncError<()>> {
    match self.reply_rx.try_recv() {
      Ok(Some(reply)) => Ok(reply),
      Ok(None) => {
        let waited = self.reply_rx.recv().await;
        self.pacer.reset_turn();
        waited
      }
      Err(err) => Err(err),
    }
  }

  /// Awaits one completion from any worker and immediately feeds that hot worker next.
  async fn step_await_reply(&mut self) -> bool {
    if self.fallback_inline_only {
      return self.poll_in_flight_nonblocking().await;
    }
    match self.next_reply().await {
      Ok(reply) => {
        let hot_worker = reply.ran_on;
        self.apply_reply(reply);
        if self.inline_queue.is_empty() {
          self.fill_nonblocking(hot_worker);
        }
        true
      }
      Err(SyncError::NotOnShardThread(())) => {
        self.fallback_inline_only = true;
        self.poll_in_flight_nonblocking().await
      }
      Err(_) => false,
    }
  }

  /// Sends one already-boxed message via async backpressure (`Sender::send().await`), falling
  /// back inline on send failure or waker mismatch.
  async fn send_backpressure_msg(&mut self, msg: BulkMsg) {
    let Some((worker_idx, tx, _waiter)) = claim_async_sender() else {
      self.finish_unsent_inline(msg);
      if self.completed < self.len {
        self.pacer.maybe_yield().await;
      }
      return;
    };
    let result = tx.send(msg).await;
    self.pacer.reset_turn();
    match result {
      Ok(()) => self.mark_dispatched(worker_idx),
      Err(SyncError::NotOnShardThread(unsent)) => {
        self.fallback_inline_only = true;
        self.finish_unsent_inline(unsent);
      }
      Err(err) => {
        self.finish_unsent_inline(unpack_sync_error(err));
        if self.completed < self.len {
          self.pacer.maybe_yield().await;
        }
      }
    }
  }

  /// Backpressure step when `in_flight == 0`: executes directly inline without boxing when no
  /// batch-available worker exists, otherwise awaits room via `Sender::send().await` (bounded by
  /// `derived_waiters`, zero `SyncError::Full` at `N >= 64`).
  async fn step_backpressure(&mut self) {
    if self.fallback_inline_only || !has_batch_available_worker() {
      if let Some(unsent) = self.staged_unsent.take() {
        self.finish_unsent_inline(unsent);
        if self.completed < self.len {
          self.pacer.maybe_yield().await;
        }
        return;
      }
      self.run_inline_while_unavailable().await;
      return;
    }
    let Some(msg) = self.next_message() else {
      return;
    };
    match try_dispatch_msg(None, &self.worker_busy, msg) {
      Ok(worker_idx) => self.mark_dispatched(worker_idx),
      Err(unsent) => self.send_backpressure_msg(unsent).await,
    }
  }

  /// Safety drain if the main loop ever exited on a closed reply channel.
  async fn drain_remaining_inline(&mut self) {
    self.drain_inline_queue().await;
    if let Some(unsent) = self.staged_unsent.take() {
      self.finish_unsent_inline(unsent);
      self.drain_inline_queue().await;
    }
    while let Some((item_idx, item)) = self.pending.next() {
      self.run_item_inline(item_idx, item);
      if self.completed < self.len {
        self.pacer.maybe_yield().await;
      }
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
/// across items in the batch (and one total on the inline path), dropping all scratch values as
/// soon as the batch finishes or cancels.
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
  let on_slates_task = polling_on_slates_task().await;
  let worker_slots = if on_slates_task {
    active_shard_endpoints()
  } else {
    0
  };
  if worker_slots == 0 {
    return run_inline_paced(items, work, on_slates_task).await;
  }
  let max_in_flight = len.min(worker_slots).max(1);
  // Reserve one extra reply slot beyond `max_in_flight` so `finish_unsent_inline` never meets
  // `Full` even if every worker's reply is already buffered in `reply_rx`.
  let reply_cap = max_in_flight.saturating_add(1);
  let Ok(reply_pair) = channel_with::<BatchReply<T, R, S>>(reply_cap, worker_slots) else {
    return run_inline_paced(items, work, true).await;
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

/// Self-reporting wrapper for a single finite offloaded job (`spawn_job`).
struct SingleJob<R> {
  work: Option<Box<dyn FnOnce() -> R + Send>>,
  reply_tx: Option<Sender<JobReply<R>>>,
  worker_token: Option<SlotToken>,
}

impl<R: Send + 'static> SingleJob<R> {
  fn into_boxed(work: Box<dyn FnOnce() -> R + Send>, reply_tx: Sender<JobReply<R>>) -> BoxedJob {
    let job = Self {
      work: Some(work),
      reply_tx: Some(reply_tx),
      worker_token: None,
    };
    Box::new(move |ctx| job.run(ctx))
  }

  fn run(mut self, ctx: Option<(usize, SlotToken)>) {
    let Some(work) = self.work.take() else {
      return;
    };
    self.worker_token = ctx.map(|(_, token)| token);
    let result = work();
    self.worker_token = None;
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
      None => {
        if let Some(token) = self.worker_token.take() {
          token.mark_stopping();
        }
        JobReply::Panicked
      }
    };
    let _ = tx.try_send(reply);
  }
}

/// Receives one reply from `rx`: checks `try_recv` first (zero-await fast path when already
/// buffered), awaits event-driven wakeups on `slates-rt` shard tasks via `recv().await`, and
/// degrades to cooperative `try_recv` + `yield_now` polling on `SyncError::NotOnShardThread` so
/// live or already-buffered replies are never silently discarded under foreign wakers or off-shard
/// polls.
async fn recv_reply<T>(rx: &mut ChannelReceiver<T>) -> Result<T, SyncError<()>> {
  if let Some(value) = rx.try_recv()? {
    return Ok(value);
  }
  match rx.recv().await {
    Ok(value) => Ok(value),
    Err(SyncError::NotOnShardThread(())) => loop {
      if let Some(value) = rx.try_recv()? {
        return Ok(value);
      }
      slates_rt::futures::yield_now().await;
    },
    Err(error) => Err(error),
  }
}

/// Typed refusal returned by [`JobHandle::try_recv`] when a job cannot yield a value (the helper
/// unwound in a test build, its reply channel closed, or the result was already consumed).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct JobAborted;

/// Executes a recovered or inline-fallback [`JobHandle`] closure and updates shard counters.
fn run_job_inline<R>(job: Box<dyn FnOnce() -> R + Send>) -> R {
  update_counts(|counts| {
    counts.inline_items = counts.inline_items.saturating_add(1);
  });
  job()
}

/// Resolves one [`JobReply`] received by [`JobHandle`], running any `Unrun` closure inline and
/// updating shard counters. Returns `None` if the helper closure unwound in a test build.
fn resolve_job_reply<R>(reply: JobReply<R>) -> Option<R> {
  match reply {
    JobReply::Done(value) => {
      update_counts(|counts| {
        counts.offloaded_items = counts.offloaded_items.saturating_add(1);
      });
      Some(value)
    }
    JobReply::Unrun(job) => Some(run_job_inline(job)),
    JobReply::Panicked => None,
  }
}

/// Internal backing state of a [`JobHandle`].
enum JobState<R> {
  Offloaded(ChannelReceiver<JobReply<R>>),
  Inline(Box<dyn FnOnce() -> R + Send>),
  Done,
}

/// Non-blocking handle to one finite compute job returned by [`spawn_job`]. Dropping cancels
/// observation safely with zero leaks.
pub(crate) struct JobHandle<R> {
  state: JobState<R>,
}

impl<R: Send + 'static> JobHandle<R> {
  /// Whether this job was dispatched onto a parked helper OS thread (false when running inline).
  pub(crate) fn is_offloaded(&self) -> bool {
    matches!(self.state, JobState::Offloaded(_))
  }

  /// Non-blocking poll for completion without awaiting: returns `Ok(Some(result))` once ready,
  /// `Ok(None)` while still running on a helper thread, or `Err(JobAborted)` on terminal failure
  /// (helper panic, closed channel, or result already consumed).
  pub(crate) fn try_recv(&mut self) -> Result<Option<R>, JobAborted> {
    let state = std::mem::replace(&mut self.state, JobState::Done);
    match state {
      JobState::Done => Err(JobAborted),
      JobState::Inline(job) => Ok(Some(run_job_inline(job))),
      JobState::Offloaded(mut rx) => match rx.try_recv() {
        Ok(None) => {
          self.state = JobState::Offloaded(rx);
          Ok(None)
        }
        Ok(Some(reply)) => resolve_job_reply(reply).map(Some).ok_or(JobAborted),
        Err(_) => Err(JobAborted),
      },
    }
  }

  /// Cooperatively awaits completion of this job on the shard (or executes inline on fallback).
  /// Uses event-driven wakeups on `slates-rt` shard tasks and falls back to `try_recv` +
  /// `yield_now` under non-`slates-rt` wakers so live or buffered replies are never discarded.
  /// Returns `None` only if the helper closure unwound in a test build, its reply channel closed,
  /// or the result was already taken via [`Self::try_recv`].
  pub(crate) async fn join(self) -> Option<R> {
    match self.state {
      JobState::Done => None,
      JobState::Inline(job) => Some(run_job_inline(job)),
      JobState::Offloaded(mut rx) => match recv_reply(&mut rx).await {
        Ok(reply) => resolve_job_reply(reply),
        Err(_) => None,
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
      state: JobState::Inline(boxed),
    };
  }
  let Ok((reply_tx, mut reply_rx)) =
    channel_with::<JobReply<R>>(SINGLE_JOB_REPLY_SLOTS, SINGLE_JOB_REPLY_SLOTS)
  else {
    return JobHandle {
      state: JobState::Inline(boxed),
    };
  };
  let msg = BulkMsg::Run(SingleJob::into_boxed(boxed, reply_tx));
  match try_dispatch_msg(None, &[], msg) {
    Ok(_) => JobHandle {
      state: JobState::Offloaded(reply_rx),
    },
    Err(unsent) => {
      drop(unsent);
      let state = match reply_rx.try_recv() {
        Ok(Some(JobReply::Unrun(closure))) => JobState::Inline(closure),
        _ => JobState::Done,
      };
      JobHandle { state }
    }
  }
}

/// Typed refusal returned by [`DedicatedHandle`] when an exclusively reserved helper did not
/// complete with a value. Dedicated streaming closures are never executed inline on the shard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DedicatedError {
  /// The helper worker stopped before the dedicated job began executing.
  Stopped,
  /// The dedicated closure panicked on its helper thread or its reply channel closed.
  Aborted,
}

/// Reply sent from a dedicated helper thread back to [`DedicatedHandle`].
enum DedicatedReply<R> {
  Done(R),
  Stopped,
  Panicked,
}

/// Self-reporting wrapper for an exclusive dedicated job. Receives `F` via a 1-slot handoff
/// channel only after [`BulkMsg::Dedicated`] is accepted into the worker's inbox, allowing
/// [`DedicatedWorker::spawn`] to return `Err(job)` of the exact generic type `F` on any send
/// failure without boxing or `Any` downcasting.
struct DedicatedJob<R, F> {
  handoff_rx: std::sync::mpsc::Receiver<F>,
  reply_tx: Option<Sender<DedicatedReply<R>>>,
  started: bool,
  worker_token: Option<SlotToken>,
}

impl<R, F> DedicatedJob<R, F>
where
  R: Send + 'static,
  F: FnOnce() -> R + Send + 'static,
{
  fn into_boxed(
    handoff_rx: std::sync::mpsc::Receiver<F>,
    reply_tx: Sender<DedicatedReply<R>>,
  ) -> BoxedJob {
    let job = Self {
      handoff_rx,
      reply_tx: Some(reply_tx),
      started: false,
      worker_token: None,
    };
    Box::new(move |ctx| job.run(ctx))
  }

  fn run(mut self, ctx: Option<(usize, SlotToken)>) {
    let Ok(work) = self.handoff_rx.recv() else {
      self.reply_tx = None;
      return;
    };
    self.started = true;
    self.worker_token = ctx.map(|(_, token)| token);
    let result = work();
    self.worker_token = None;
    if let Some(tx) = self.reply_tx.take() {
      let _ = tx.try_send(DedicatedReply::Done(result));
    }
  }
}

impl<R, F> Drop for DedicatedJob<R, F> {
  fn drop(&mut self) {
    let Some(tx) = self.reply_tx.take() else {
      return;
    };
    let reply = if self.started {
      if let Some(token) = self.worker_token.take() {
        token.mark_stopping();
      }
      DedicatedReply::Panicked
    } else {
      DedicatedReply::Stopped
    };
    let _ = tx.try_send(reply);
  }
}

/// Resolves one [`DedicatedReply`] received by [`DedicatedHandle`] and updates shard counters.
fn resolve_dedicated_reply<R>(reply: DedicatedReply<R>) -> Result<R, DedicatedError> {
  match reply {
    DedicatedReply::Done(value) => {
      update_counts(|counts| {
        counts.offloaded_items = counts.offloaded_items.saturating_add(1);
      });
      Ok(value)
    }
    DedicatedReply::Stopped => Err(DedicatedError::Stopped),
    DedicatedReply::Panicked => Err(DedicatedError::Aborted),
  }
}

/// Non-blocking handle to a job guaranteed offloaded on an exclusively reserved parked helper OS
/// thread (returned by [`DedicatedWorker::spawn`] and [`spawn_dedicated`]). Has no inline state
/// and never executes an unrun closure on the shard thread.
pub(crate) struct DedicatedHandle<R> {
  rx: ChannelReceiver<DedicatedReply<R>>,
}

impl<R: Send + 'static> DedicatedHandle<R> {
  /// Non-blocking poll for completion without awaiting.
  pub(crate) fn try_recv(&mut self) -> Result<Option<R>, DedicatedError> {
    match self.rx.try_recv() {
      Ok(Some(reply)) => resolve_dedicated_reply(reply).map(Some),
      Ok(None) => Ok(None),
      Err(_) => Err(DedicatedError::Aborted),
    }
  }

  /// Cooperatively awaits completion of this dedicated job on the shard. Uses event-driven
  /// wakeups on `slates-rt` shard tasks and falls back to `try_recv` + `yield_now` under
  /// non-`slates-rt` wakers so live or buffered replies are never discarded. Never runs an unrun
  /// streaming closure inline on the shard thread.
  pub(crate) async fn join(mut self) -> Result<R, DedicatedError> {
    match recv_reply(&mut self.rx).await {
      Ok(reply) => resolve_dedicated_reply(reply),
      Err(_) => Err(DedicatedError::Aborted),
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
  /// up to `INBOX_SLOTS` prior batch items are still draining ahead of it. Returns `Ok(handle)`
  /// strictly when `job` is offloaded on the helper OS thread; any liveness, waker, sync-cell, or
  /// send failure releases the reservation and returns `Err(job)` intact.
  pub(crate) async fn spawn<R, F>(self, job: F) -> Result<DedicatedHandle<R>, F>
  where
    R: Send + 'static,
    F: FnOnce() -> R + Send + 'static,
  {
    if !self.endpoint.token.is_live() || !polling_on_slates_task().await {
      return Err(job);
    }
    let Ok((reply_tx, reply_rx)) =
      channel_with::<DedicatedReply<R>>(SINGLE_JOB_REPLY_SLOTS, SINGLE_JOB_REPLY_SLOTS)
    else {
      return Err(job);
    };
    let (handoff_tx, handoff_rx) = std::sync::mpsc::sync_channel::<F>(SINGLE_JOB_REPLY_SLOTS);
    let msg = BulkMsg::Dedicated {
      job: DedicatedJob::into_boxed(handoff_rx, reply_tx),
      guard: self.guard,
    };
    let sent = match self.endpoint.tx.try_send(msg) {
      Ok(()) => Ok(()),
      Err(SyncError::Full(msg)) => self.endpoint.tx.send(msg).await,
      Err(err) => Err(err),
    };
    if sent.is_err() || !self.endpoint.token.is_live() {
      return Err(job);
    }
    match handoff_tx.try_send(job) {
      Ok(()) => {
        update_counts(|counts| {
          counts.dedicated_spawned = counts.dedicated_spawned.saturating_add(1);
        });
        Ok(DedicatedHandle { rx: reply_rx })
      }
      Err(
        std::sync::mpsc::TrySendError::Disconnected(job) | std::sync::mpsc::TrySendError::Full(job),
      ) => Err(job),
    }
  }
}

/// Non-blockingly reserves one idle, uncontended parked helper worker for exclusive streaming
/// execution (e.g., `W12-B1`'s raw pack inflate), enforcing [`max_dedicated_workers`] by reserving
/// the lowest `live - cap` live helper slots strictly for batch callbacks so concurrent pushes
/// never starve batch verification or delta workers. Returns `None` on `workers == 0`, absent TLS,
/// off-shard calls, or when every eligible dedicated slot is reserved or has active batch senders.
pub(crate) fn try_reserve_dedicated() -> Option<DedicatedWorker> {
  current_shard()?;
  END.with(|slot| {
    let slot = slot.try_borrow().ok()?;
    let end = slot.as_ref()?;
    let eligible = dedicated_eligible_tail(&end.endpoints);
    // Prefer claiming from the highest index downward so dedicated helpers sit opposite
    // round-robin batch startup at index 0.
    for ep in eligible.iter().rev() {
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

/// Returns the suffix of `endpoints` eligible for dedicated reservation after reserving the lowest
/// `live - max_dedicated_workers(live)` live workers strictly for batch callbacks.
fn dedicated_eligible_tail(endpoints: &[WorkerEndpoint]) -> &[WorkerEndpoint] {
  let live = endpoints.iter().filter(|ep| ep.token.is_live()).count();
  let cap = max_dedicated_workers(live);
  if cap == 0 {
    return &[];
  }
  let batch_reserve = live.saturating_sub(cap);
  let mut seen_live = 0usize;
  for (idx, ep) in endpoints.iter().enumerate() {
    if ep.token.is_live() {
      if seen_live >= batch_reserve {
        return endpoints.get(idx..).unwrap_or_default();
      }
      seen_live = seen_live.saturating_add(1);
    }
  }
  &[]
}

/// Reserves one exclusive parked helper and spawns `job` on it, or returns `Err(job)` cleanly if
/// no uncontended helper worker is available or dispatch fails (R8 inline fallback).
pub(crate) async fn spawn_dedicated<R, F>(job: F) -> Result<DedicatedHandle<R>, F>
where
  R: Send + 'static,
  F: FnOnce() -> R + Send + 'static,
{
  let Some(worker) = try_reserve_dedicated() else {
    return Err(job);
  };
  worker.spawn(job).await
}

/// Total helper worker slots installed on this shard when running inside `slates-rt` with at least
/// one live (non-stopping) worker (`0` off-shard or when `workers == 0` / all stopped). Sized from
/// installed live endpoints rather than transient `is_batch_available()`, because
/// [`has_eligible_worker`] and [`try_dispatch_callback`] re-check `is_batch_available()`
/// dynamically per dispatch as dedicated helpers release.
pub(crate) fn batch_worker_slots() -> usize {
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

/// Non-blockingly dispatches `job` onto an idle, unreserved parked helper worker (preferring
/// `preferred`, skipping indices marked busy in `skip_busy`). Returns `Some(worker_idx)` when
/// enqueued onto that worker's bounded inbox, or `None` (dropping `job` so any RAII callback guard
/// reports `Aborted`) if no eligible helper is available or every eligible inbox is full (R2, R8).
pub(crate) fn try_dispatch_callback(
  preferred: Option<usize>,
  skip_busy: &[bool],
  job: BulkCallback,
) -> Option<usize> {
  if current_shard().is_none() || !has_eligible_worker(skip_busy) {
    return None;
  }
  try_dispatch_msg(preferred, skip_busy, BulkMsg::Callback(job)).ok()
}

/// Records shard-local non-vacuity counters for a completed external streaming batch dispatched
/// via [`try_dispatch_callback`].
pub(crate) fn record_external_offload(offloaded_items: u64, workers_used: usize) {
  if offloaded_items == 0 {
    return;
  }
  update_counts(|counts| {
    counts.offloaded_items = counts.offloaded_items.saturating_add(offloaded_items);
    counts.offloaded_batches = counts.offloaded_batches.saturating_add(1);
    if workers_used > 1 {
      counts.multi_worker_batches = counts.multi_worker_batches.saturating_add(1);
    }
    counts.max_workers_used = counts.max_workers_used.max(workers_used);
  });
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
    job_out: Result<Option<u64>, JobAborted>,
    second_try_recv: Result<Option<u64>, JobAborted>,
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
    let second_try_recv = handle.try_recv();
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
      second_try_recv,
      second_join,
      dedicated_rejected,
      observed: counts(),
    }
  }

  /// Wave 12.1 (`W12-0`, R8): Do: derive a 0-worker pool (`cpus_at_once <= shards`), verify no
  /// threads spawn and `pool.end()` is `None` (leaving shard TLS uninstalled), then execute
  /// `run_batch`, `run_batch_with_state`, `run_closures`, `spawn_job`, and `spawn_dedicated`.
  /// Expect: exact identical oracle results inline, `worker_count() == 0`, `spawn_dedicated`
  /// returns `Err(job)` intact, and `inline_items > 0` with `offloaded_items == 0`.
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
        job_out: Ok(Some(42)),
        second_try_recv: Err(JobAborted),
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

  /// Wave 12.1 (`W12-0`): Do: start a gated batch occupying both helper threads, fill all 4 inbox
  /// slots (`2 workers x INBOX_SLOTS = 2`) with two more batches, and spawn a 4th batch that MUST
  /// park inside `step_backpressure()` -> `tx.send().await` holding `WaiterGuard`; assert
  /// non-vacuity (`WAITERS_MASK > 0`) BEFORE cancelling all four tasks mid-flight, release the
  /// gate, and run a fresh batch. Expect: zero panic, zero leaked waiter/dedicated bits, zero
  /// deadlock, and subsequent batches complete cleanly with exact oracle results.
  #[test]
  fn bulk_pool_cancellation_drop_leaks_nothing() {
    let workers = derived!(2, "2 helpers for cancellation test", ["test"]);
    let waiters = derived!(64, "test waiters", ["test"]);
    let mut pool = BulkPool::start_with(workers, waiters);
    let tokens: Vec<SlotToken> = pool.handles.iter().map(|h| h.token).collect();

    let config = test_runtime_config(1, 64);
    let runtime = Runtime::start(&config).expect("runtime starts");
    install_pool_on_all_shards(&runtime, &pool);
    let shard = runtime.shard_ids()[0];

    let (started_tx, started_rx) = mpsc::sync_channel::<()>(4);
    let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
    let (release_tx2, release_rx2) = mpsc::sync_channel::<()>(1);
    let (worker_done_tx, worker_done_rx) = mpsc::sync_channel::<()>(4);
    let recv_task_id = spawn_gated_batch_task(
      &runtime,
      shard,
      started_tx,
      [release_rx, release_rx2],
      worker_done_tx,
    );
    started_rx.recv().expect("first helper entered gated job");
    started_rx.recv().expect("second helper entered gated job");

    // 2 gated jobs executing + 2 batches x 2 items fill all 4 inbox slots; 4th batch MUST enter
    // `step_backpressure()` -> `tx.send().await` and hold a `WaiterGuard` (`WAITERS_MASK > 0`).
    let extra_ids = spawn_fill_and_send_waiters(&runtime, shard);
    assert!(
      any_slot_has_waiters(&tokens),
      "non-vacuity: 4th batch task must be parked in tx.send().await holding WaiterGuard"
    );

    for task_id in extra_ids.into_iter().rev() {
      runtime.cancel(task_id).expect("cancel extra task");
    }
    runtime.cancel(recv_task_id).expect("cancel recv-waiter");

    let _ = release_tx.send(());
    let _ = release_tx2.send(());
    worker_done_rx.recv().expect("gated worker 1 finished");
    worker_done_rx.recv().expect("gated worker 2 finished");

    let after = run_followup_batch(&runtime, shard);
    assert_eq!(after, (0u64..16).map(|x| x + 10).collect::<Vec<_>>());
    assert_zero_leaked_slot_bits(&tokens);

    runtime.shutdown().expect("runtime shuts down");
    pool.stop();
  }

  /// Spawns task 1 occupying both helper worker threads behind deterministic gates.
  fn spawn_gated_batch_task(
    runtime: &Runtime,
    shard: slates_rt::ShardId,
    started_tx: mpsc::SyncSender<()>,
    gates: [mpsc::Receiver<()>; 2],
    worker_done_tx: mpsc::SyncSender<()>,
  ) -> slates_rt::TaskId {
    let (id_tx, id_rx) = mpsc::sync_channel::<slates_rt::TaskId>(1);
    runtime
      .spawn_on(shard, async move {
        let jobs: Vec<Box<dyn FnOnce() -> usize + Send>> = gates
          .into_iter()
          .enumerate()
          .map(|(idx, rx)| {
            let started = started_tx.clone();
            let done = worker_done_tx.clone();
            Box::new(move || {
              let _ = started.send(());
              let _ = rx.recv();
              let _ = done.send(());
              idx
            }) as Box<dyn FnOnce() -> usize + Send>
          })
          .collect();
        let id = slates_rt::futures::spawn(async move {
          let _ = run_closures(jobs).await;
        })
        .expect("cancellable recv-waiter spawns");
        let _ = id_tx.send(id);
      })
      .expect("gated launcher spawns");
    id_rx.recv().expect("received gated task id")
  }

  /// Spawns two inbox-filling batches (4 queued items across 2 workers) plus a 4th batch that
  /// parks in `tx.send().await`, waiting on a FIFO shard barrier so all three complete poll 1.
  fn spawn_fill_and_send_waiters(
    runtime: &Runtime,
    shard: slates_rt::ShardId,
  ) -> [slates_rt::TaskId; 3] {
    let (ids_tx, ids_rx) = mpsc::sync_channel::<[slates_rt::TaskId; 3]>(1);
    let (parked_tx, parked_rx) = mpsc::sync_channel::<()>(1);
    runtime
      .spawn_on(shard, async move {
        let fill_1 = slates_rt::futures::spawn(async move {
          let _ = run_batch((0u64..4).collect(), |x| x).await;
        })
        .expect("fill_1 spawns");
        let fill_2 = slates_rt::futures::spawn(async move {
          let _ = run_batch((0u64..4).collect(), |x| x + 1).await;
        })
        .expect("fill_2 spawns");
        let send_waiter = slates_rt::futures::spawn(async move {
          let _ = run_batch((0u64..4).collect(), |x| x + 2).await;
        })
        .expect("send_waiter spawns");
        let barrier = slates_rt::futures::spawn(async move {
          let _ = parked_tx.send(());
        })
        .expect("barrier spawns");
        let _ = slates_rt::futures::detach(barrier);
        let _ = ids_tx.send([fill_1, fill_2, send_waiter]);
      })
      .expect("fill/send launcher spawns");
    let ids = ids_rx.recv().expect("received fill/send task ids");
    parked_rx
      .recv()
      .expect("all three extra batches polled and parked");
    ids
  }

  /// Runs a follow-up 16-item batch on `shard` and clears shard TLS afterward.
  fn run_followup_batch(runtime: &Runtime, shard: slates_rt::ShardId) -> Vec<u64> {
    let (after_tx, after_rx) = mpsc::sync_channel::<Vec<u64>>(1);
    runtime
      .spawn_on(shard, async move {
        let out = run_batch((0u64..16).collect(), |x| x + 10).await;
        install(None);
        let _ = after_tx.send(out);
      })
      .expect("follow-up batch spawns");
    after_rx.recv().expect("follow-up batch completed")
  }

  /// Returns `true` if any worker slot currently has a non-zero `WAITERS_MASK`.
  fn any_slot_has_waiters(tokens: &[SlotToken]) -> bool {
    tokens.iter().any(|token| {
      (token
        .slot()
        .expect("valid slot")
        .word
        .load(Ordering::Acquire)
        & WAITERS_MASK)
        > 0
    })
  }

  /// Asserts zero leaked waiter or dedicated bits remain on every worker slot in `tokens`.
  fn assert_zero_leaked_slot_bits(tokens: &[SlotToken]) {
    for token in tokens {
      let word = token
        .slot()
        .expect("valid slot")
        .word
        .load(Ordering::Acquire);
      assert_eq!(word & WAITERS_MASK, 0, "zero leaked waiter count");
      assert_eq!(word & DEDICATED_BIT, 0, "zero leaked dedicated flag");
    }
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
      let mut dedicated = spawn_dedicated(move || {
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
      assert_eq!(dedicated.try_recv(), Ok(None));

      // Run a full batch while the dedicated helper is blocked waiting for `stream_tx`.
      let batch = run_batch((0u64..32).collect(), |v| v * 7).await;

      stream_tx.send(10).expect("chunk 1 sent");
      stream_tx.send(25).expect("chunk 2 sent");
      drop(stream_tx);
      let sum = dedicated.join().await.expect("dedicated helper returned");

      // Releasing the dedicated helper allows reclaiming up to `max_dedicated_workers(3) == 1`
      // dedicated slot while keeping the remaining 2 workers strictly available for batch work.
      let r0 = loop {
        if let Some(worker) = try_reserve_dedicated() {
          break worker;
        }
        slates_rt::futures::yield_now().await;
      };
      assert!(
        try_reserve_dedicated().is_none(),
        "dedicated cap must reserve batch workers against concurrent dedicated starvation"
      );
      let while_capped = run_batch((0u64..8).collect(), |v| v * 3).await;
      assert_eq!(while_capped, (0u64..8).map(|v| v * 3).collect::<Vec<_>>());
      drop(r0);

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
  /// Expect: `worker_count()` matches `derived_workers(cpus_at_once, shards).min(MAX_POOL_SLOTS)`,
  /// batch returns exact oracle results, and `daemon.stop()` joins cleanly.
  #[test]
  fn daemon_installs_bulk_pool_and_stops_cleanly() {
    let profile = crate::daemon::test_profile();
    let expected_workers = derived_workers(profile.facts.cpus_at_once(), 1)
      .get()
      .min(MAX_POOL_SLOTS);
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

  /// Wave 12.1 (`W12-0` R1 P2 #3): Do: poll `run_batch` and `run_batch_with_state` on a shard
  /// thread using `Waker::noop()`. Expect: zero silent item loss or index shifting — every item
  /// returns intact in exact input order on the first poll via the inline path.
  #[test]
  fn bulk_pool_non_slates_waker_preserves_all_items() {
    let workers = derived!(2, "2 helpers for non-slates waker test", ["test"]);
    let waiters = derived!(32, "test waiters", ["test"]);
    let mut pool = BulkPool::start_with(workers, waiters);
    let expected_batch: Vec<u64> = (0u64..12).map(|v| v * 11 + 3).collect();
    let expected_state: Vec<usize> = vec![0, 1, 3, 6, 10, 15, 21, 28];

    let (got_batch, got_state, observed) = run_on_runtime(1, 32, &pool, async move {
      let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
      let mut batch_fut = Box::pin(run_batch((0u64..12).collect(), |v| v * 11 + 3));
      let Poll::Ready(batch_out) = batch_fut.as_mut().poll(&mut cx) else {
        panic!("non-slates waker must resolve inline on first poll");
      };
      let mut state_fut = Box::pin(run_batch_with_state(
        (0usize..8).collect(),
        |acc: &mut usize, x| {
          *acc += x;
          *acc
        },
      ));
      let Poll::Ready(state_out) = state_fut.as_mut().poll(&mut cx) else {
        panic!("non-slates waker stateful batch must resolve inline on first poll");
      };
      (batch_out, state_out, counts())
    });

    assert_eq!(got_batch, expected_batch);
    assert_eq!(got_state, expected_state);
    assert_eq!((observed.offloaded_items, observed.inline_items), (0, 20));
    pool.stop();
  }

  /// Polls `fut` once using `Waker::noop()` without holding `Context` across an `.await`.
  fn poll_once_noop<R, F: std::future::Future<Output = R>>(
    fut: &mut std::pin::Pin<Box<F>>,
  ) -> Poll<R> {
    let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
    fut.as_mut().poll(&mut cx)
  }

  /// Polls `fut` with `Waker::noop()` until `Poll::Ready`, yielding the shard task between polls.
  async fn poll_with_noop_waker<R, F: std::future::Future<Output = R>>(
    mut pinned: std::pin::Pin<Box<F>>,
  ) -> R {
    loop {
      if let Poll::Ready(value) = poll_once_noop(&mut pinned) {
        return value;
      }
      slates_rt::futures::yield_now().await;
    }
  }

  /// Exercises already-buffered and in-flight `JobHandle::join` under `Waker::noop()` on a
  /// 1-worker pool.
  async fn run_noop_job_join_cases() -> (Poll<Option<u64>>, bool, Option<u64>) {
    let buffered = spawn_job(|| 42u64);
    assert!(buffered.is_offloaded(), "job 1 offloaded");
    let sentinel = spawn_job(|| 1u64);
    assert!(sentinel.is_offloaded(), "FIFO sentinel offloaded");
    assert_eq!(sentinel.join().await, Some(1));
    let mut buffered_fut = Box::pin(buffered.join());
    let buffered_poll = poll_once_noop(&mut buffered_fut);

    let (started_tx, started_rx) = mpsc::sync_channel::<()>(1);
    let (gate_tx, gate_rx) = mpsc::sync_channel::<()>(1);
    let live = spawn_job(move || {
      let _ = started_tx.send(());
      let _ = gate_rx.recv();
      42u64
    });
    assert!(live.is_offloaded(), "gated job offloaded");
    while started_rx.try_recv().is_err() {
      slates_rt::futures::yield_now().await;
    }
    let mut live_fut = Box::pin(live.join());
    let first = poll_once_noop(&mut live_fut);
    let _ = gate_tx.send(());
    let (first_pending, live_val) = match first {
      Poll::Pending => (true, poll_with_noop_waker(live_fut).await),
      Poll::Ready(early) => (false, early),
    };
    (buffered_poll, first_pending, live_val)
  }

  /// Exercises already-buffered and in-flight `DedicatedHandle::join` under `Waker::noop()` on a
  /// 1-worker pool.
  async fn run_noop_dedicated_join_cases() -> (
    Poll<Result<u64, DedicatedError>>,
    bool,
    Result<u64, DedicatedError>,
  ) {
    let buffered = spawn_dedicated(|| 77u64)
      .await
      .ok()
      .expect("buffered dedicated claimed");
    // Re-acquiring the sole worker proves `DedicatedGuard` dropped after `Done(77)` was sent.
    loop {
      if let Some(worker) = try_reserve_dedicated() {
        drop(worker);
        break;
      }
      slates_rt::futures::yield_now().await;
    }
    let mut buffered_fut = Box::pin(buffered.join());
    let buffered_poll = poll_once_noop(&mut buffered_fut);

    let (started_tx, started_rx) = mpsc::sync_channel::<()>(1);
    let (gate_tx, gate_rx) = mpsc::sync_channel::<()>(1);
    let live = spawn_dedicated(move || {
      let _ = started_tx.send(());
      let _ = gate_rx.recv();
      77u64
    })
    .await
    .ok()
    .expect("live dedicated claimed");
    while started_rx.try_recv().is_err() {
      slates_rt::futures::yield_now().await;
    }
    let mut live_fut = Box::pin(live.join());
    let first = poll_once_noop(&mut live_fut);
    let _ = gate_tx.send(());
    let (first_pending, live_val) = match first {
      Poll::Pending => (true, poll_with_noop_waker(live_fut).await),
      Poll::Ready(early) => (false, early),
    };
    (buffered_poll, first_pending, live_val)
  }

  /// Wave 12.1 (`W12-0` R2 P2): Do: poll both already-buffered and in-flight offloaded
  /// `JobHandle::join` and `DedicatedHandle::join` with `Waker::noop()`. Expect: already-buffered
  /// replies return immediately on the first poll (`Poll::Ready(Some(42))` / `Poll::Ready(Ok(77))`)
  /// and in-flight handles return `Poll::Pending` then converge to `Some(42)` / `Ok(77)` without
  /// silently discarding results.
  #[test]
  fn bulk_pool_non_slates_waker_preserves_job_and_dedicated_join() {
    let workers = derived!(
      1,
      "1 helper for FIFO buffered + live noop-waker test",
      ["test"]
    );
    let waiters = derived!(16, "test waiters", ["test"]);
    let mut pool = BulkPool::start_with(workers, waiters);

    let (job_res, ded_res) = run_on_runtime(1, 16, &pool, async move {
      let job_res = run_noop_job_join_cases().await;
      let ded_res = run_noop_dedicated_join_cases().await;
      (job_res, ded_res)
    });

    assert_eq!(
      (job_res, ded_res),
      (
        (Poll::Ready(Some(42)), true, Some(42)),
        (Poll::Ready(Ok(77)), true, Ok(77)),
      ),
      "JobHandle::join and DedicatedHandle::join under Waker::noop() must preserve buffered and live results"
    );
    pool.stop();
  }

  /// Wave 12.1 (`W12-0` R1 P2 #4): Do: panic worker `W - 1` (the highest-index helper claimed
  /// first by `spawn_dedicated`). Expect: `join()` returns `Err(DedicatedError::Aborted)`,
  /// `worker_count()` drops deterministically from `W` to `W - 1`, and subsequent
  /// `spawn_dedicated` and `run_batch` offload cleanly onto remaining live workers `0..W - 1`.
  #[test]
  fn bulk_pool_worker_panic_marks_stopping_and_keeps_live_workers() {
    let workers = derived!(3, "3 helpers for worker panic test", ["test"]);
    let waiters = derived!(32, "test waiters", ["test"]);
    let mut pool = BulkPool::start_with(workers, waiters);

    let (before_count, after_count, dedicated_val, batch_out, observed) =
      run_on_runtime(1, 32, &pool, async move {
        let before = worker_count();
        let doomed = spawn_dedicated(|| -> u64 { panic!("deliberate test panic on worker W-1") })
          .await
          .ok()
          .expect("claimed worker W-1");
        assert_eq!(doomed.join().await, Err(DedicatedError::Aborted));
        let after = worker_count();
        let live = spawn_dedicated(|| 77u64)
          .await
          .ok()
          .expect("subsequent dedicated offload claims live worker");
        let val = live.join().await;
        let batch = run_batch((0u64..16).collect(), |v| v * 3 + 2).await;
        (before, after, val, batch, counts())
      });

    assert_eq!(before_count, 3);
    assert_eq!(after_count, 2, "panicked worker drops worker_count by 1");
    assert_eq!(dedicated_val, Ok(77));
    assert_eq!(batch_out, (0u64..16).map(|v| v * 3 + 2).collect::<Vec<_>>());
    assert_eq!((observed.offloaded_items, observed.inline_items), (17, 0));
    pool.stop();
  }

  /// Wave 12.1 (`W12-0` R1 P1 #2): Do: (a) reserve a dedicated worker, stop the pool, and call
  /// `spawn`; (b) poll `DedicatedWorker::spawn` with `Waker::noop()`; (c) queue a blocking
  /// streaming closure behind a panicking job on a 1-worker pool so the dedicated message drops
  /// unrun. Expect: (a) and (b) return `Err(job)` intact (never `Ok(Inline)`), and (c) returns
  /// `Err(DedicatedError::Stopped)` without running the blocking closure inline on the shard.
  #[test]
  fn bulk_pool_dedicated_spawn_failure_returns_err_and_unrun_never_inline() {
    assert_dedicated_spawn_after_stop_returns_err();
    assert_dedicated_spawn_foreign_waker_returns_err();
    assert_dedicated_unrun_drop_never_executes_inline();
  }

  /// Subcase (a): `DedicatedWorker::spawn` after `BulkPool::stop()` returns `Err(job)` intact.
  fn assert_dedicated_spawn_after_stop_returns_err() {
    let workers = derived!(2, "2 helpers for dedicated stop refusal", ["test"]);
    let waiters = derived!(32, "test waiters", ["test"]);
    let mut pool = BulkPool::start_with(workers, waiters);
    let config = test_runtime_config(1, 32);
    let runtime = Runtime::start(&config).expect("runtime starts");
    install_pool_on_all_shards(&runtime, &pool);
    let shard = runtime.shard_ids()[0];

    let (reserved_tx, reserved_rx) = mpsc::sync_channel::<()>(1);
    let (stopped_tx, stopped_rx) = mpsc::sync_channel::<()>(1);
    let (done_tx, done_rx) = mpsc::sync_channel::<Option<u64>>(1);
    runtime
      .spawn_on(shard, async move {
        let reserved = try_reserve_dedicated().expect("worker reserved before stop");
        let _ = reserved_tx.send(());
        while stopped_rx.try_recv().is_err() {
          slates_rt::futures::yield_now().await;
        }
        let recovered = match reserved.spawn(|| 123u64).await {
          Ok(_) => None,
          Err(job) => Some(job()),
        };
        let _ = done_tx.send(recovered);
      })
      .expect("spawn task");

    reserved_rx.recv().expect("worker reserved");
    pool.stop();
    stopped_tx.send(()).expect("signal pool stopped");
    assert_eq!(done_rx.recv().expect("spawn finished"), Some(123));

    let _ = collect_and_clear_all_shards(&runtime);
    runtime.shutdown().expect("runtime shuts down");
  }

  /// Subcase (b): polling `DedicatedWorker::spawn` with `Waker::noop()` returns `Err(job)` and
  /// releases `DEDICATED_BIT`.
  fn assert_dedicated_spawn_foreign_waker_returns_err() {
    let workers = derived!(1, "1 helper for foreign waker dedicated test", ["test"]);
    let waiters = derived!(16, "test waiters", ["test"]);
    let mut pool = BulkPool::start_with(workers, waiters);

    let (recovered, follow_up) = run_on_runtime(1, 16, &pool, async move {
      let job = {
        let reserved = try_reserve_dedicated().expect("worker reserved");
        let mut fut = Box::pin(reserved.spawn(|| 456u64));
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let Poll::Ready(Err(job)) = fut.as_mut().poll(&mut cx) else {
          panic!("foreign waker DedicatedWorker::spawn must refuse immediately with Err(job)");
        };
        job
      };
      // Guard dropped cleanly: follow-up dedicated spawn on a real slates task succeeds.
      let ok = spawn_dedicated(|| 789u64)
        .await
        .ok()
        .expect("slot released after Err(job)")
        .join()
        .await;
      (job(), ok)
    });

    assert_eq!(recovered, 456);
    assert_eq!(follow_up, Ok(789));
    pool.stop();
  }

  /// Subcase (c): a blocking dedicated closure dropped unrun when its worker unwinds on a prior
  /// job returns `Err(DedicatedError::Stopped)` instead of running inline and deadlocking the
  /// shard.
  fn assert_dedicated_unrun_drop_never_executes_inline() {
    let workers = derived!(1, "1 helper for unrun dedicated drop test", ["test"]);
    let waiters = derived!(16, "test waiters", ["test"]);
    let mut pool = BulkPool::start_with(workers, waiters);

    let (started_tx, started_rx) = mpsc::sync_channel::<()>(1);
    let (panic_gate_tx, panic_gate_rx) = mpsc::sync_channel::<()>(1);
    let (_never_tx, never_rx) = mpsc::sync_channel::<u64>(1);

    let outcome = run_on_runtime(1, 16, &pool, async move {
      let _doomed = spawn_job(move || -> u64 {
        let _ = started_tx.send(());
        let _ = panic_gate_rx.recv();
        panic!("prior job unwinds worker before queued dedicated job runs");
      });
      // Wait until the helper thread has dequeued the doomed job and its inbox has room.
      while started_rx.try_recv().is_err() {
        slates_rt::futures::yield_now().await;
      }
      // Queue a blocking streaming closure that would deadlock forever if executed inline.
      let dedicated = spawn_dedicated(move || never_rx.recv().unwrap_or(0))
        .await
        .ok()
        .expect("dedicated job queued behind active job");
      panic_gate_tx.send(()).expect("release panicking job");
      dedicated.join().await
    });

    assert_eq!(outcome, Err(DedicatedError::Stopped));
    pool.stop();
  }

  /// Continuous batch worker task for `bulk_pool_multi_shard_dedicated_isolation_race`.
  async fn run_racing_batches(
    shard_tag: u64,
    progress: &'static std::sync::atomic::AtomicU64,
    stop: &'static std::sync::atomic::AtomicBool,
  ) -> u64 {
    let mut completed = 0u64;
    while !stop.load(Ordering::Acquire) {
      let base = shard_tag.saturating_mul(100_000).saturating_add(completed);
      let inputs: Vec<u64> = (0u64..8).map(|i| base.saturating_add(i)).collect();
      let got = run_batch(inputs, |v| v.wrapping_mul(17).wrapping_add(5)).await;
      for (idx, value) in got.into_iter().enumerate() {
        let expected = base
          .saturating_add(idx as u64)
          .wrapping_mul(17)
          .wrapping_add(5);
        assert_eq!(value, expected, "batch output corrupted during race");
      }
      completed = completed.saturating_add(1);
      progress.store(completed, Ordering::Release);
    }
    completed
  }

  /// Runs one dedicated-streaming isolation round: claims an uncontended worker, starts a
  /// blocking streaming helper, verifies both sibling batch shards complete 3+ batches while the
  /// dedicated helper is actively blocked, then feeds chunks and joins.
  async fn run_one_racing_dedicated_round(
    round: u64,
    progress: [&'static std::sync::atomic::AtomicU64; 2],
  ) -> u64 {
    let reserved = loop {
      if let Some(worker) = try_reserve_dedicated() {
        break worker;
      }
      slates_rt::futures::yield_now().await;
    };
    let (stream_tx, stream_rx) = mpsc::sync_channel::<u64>(2);
    let (started_tx, started_rx) = mpsc::sync_channel::<()>(1);
    let handle = reserved
      .spawn(move || {
        let _ = started_tx.send(());
        let mut acc = 0u64;
        while let Ok(chunk) = stream_rx.recv() {
          acc = acc.saturating_add(chunk);
        }
        acc
      })
      .await
      .ok()
      .expect("dedicated worker spawn succeeds");
    while started_rx.try_recv().is_err() {
      slates_rt::futures::yield_now().await;
    }
    let snap0 = progress[0].load(Ordering::Acquire);
    let snap1 = progress[1].load(Ordering::Acquire);
    while progress[0].load(Ordering::Acquire) < snap0.saturating_add(3)
      || progress[1].load(Ordering::Acquire) < snap1.saturating_add(3)
    {
      slates_rt::futures::yield_now().await;
    }
    stream_tx.send(round + 1).expect("send chunk 1");
    stream_tx.send(100).expect("send chunk 2");
    drop(stream_tx);
    let sum = handle.join().await.expect("dedicated helper completed");
    assert_eq!(sum, round + 101);
    sum
  }

  /// Dedicated streaming racer task for `bulk_pool_multi_shard_dedicated_isolation_race`.
  async fn run_racing_dedicated(
    rounds: u64,
    progress: [&'static std::sync::atomic::AtomicU64; 2],
  ) -> u64 {
    let mut total_sums = 0u64;
    for round in 0..rounds {
      total_sums = total_sums.saturating_add(run_one_racing_dedicated_round(round, progress).await);
    }
    total_sums
  }

  /// Wave 12.1 (`W12-0` R1 P1 #1): Do: race 2 shards continuously calling `run_batch` against a
  /// 3rd shard repeatedly claiming `try_reserve_dedicated` and blocking its dedicated streaming
  /// worker until both batch shards complete 3+ more batches while the dedicated worker is blocked.
  /// Expect: zero deadlock across 50 rounds (proving `WaiterGuard` around `try_send` closes the
  /// multi-shard TOCTOU race) and exact oracle results on every batch and dedicated helper.
  #[test]
  fn bulk_pool_multi_shard_dedicated_isolation_race() {
    static PROGRESS_0: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    static PROGRESS_1: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    static STOP_BATCHES: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    PROGRESS_0.store(0, Ordering::Release);
    PROGRESS_1.store(0, Ordering::Release);
    STOP_BATCHES.store(false, Ordering::Release);

    let config = test_runtime_config(3, 32);
    let control = ShardCapacity {
      tasks: 32,
      timers: 32,
    };
    let workers = derived!(3, "3 helpers for multi-shard isolation race", ["test"]);
    let mut pool = BulkPool::start_with(workers, derived_waiters(&config, control));
    let runtime = Runtime::start(&config).expect("3-shard runtime starts");
    install_pool_on_all_shards(&runtime, &pool);
    let shards = runtime.shard_ids().to_vec();

    let (b0_tx, b0_rx) = mpsc::sync_channel::<u64>(1);
    let (b1_tx, b1_rx) = mpsc::sync_channel::<u64>(1);
    let (ded_tx, ded_rx) = mpsc::sync_channel::<u64>(1);
    runtime
      .spawn_on(shards[0], async move {
        let _ = b0_tx.send(run_racing_batches(1, &PROGRESS_0, &STOP_BATCHES).await);
      })
      .expect("batch shard 0 spawns");
    runtime
      .spawn_on(shards[1], async move {
        let _ = b1_tx.send(run_racing_batches(2, &PROGRESS_1, &STOP_BATCHES).await);
      })
      .expect("batch shard 1 spawns");
    let rounds = 50u64;
    runtime
      .spawn_on(shards[2], async move {
        let _ = ded_tx.send(run_racing_dedicated(rounds, [&PROGRESS_0, &PROGRESS_1]).await);
      })
      .expect("dedicated shard 2 spawns");

    let guard = std::time::Duration::from_secs(20);
    let total_sums = ded_rx
      .recv_timeout(guard)
      .expect("dedicated isolation race must not deadlock");
    STOP_BATCHES.store(true, Ordering::Release);
    let b0_done = b0_rx.recv_timeout(guard).expect("batch shard 0 exited");
    let b1_done = b1_rx.recv_timeout(guard).expect("batch shard 1 exited");

    let expected_sums: u64 = (0..rounds).map(|r| r + 101).sum();
    assert_eq!(total_sums, expected_sums);
    assert!(b0_done >= rounds * 3 && b1_done >= rounds * 3);

    let _ = collect_and_clear_all_shards(&runtime);
    runtime.shutdown().expect("runtime shuts down");
    pool.stop();
  }

  /// Wave 12.1 (`W12-0` R1 P3/P4/P5): Do: reserve ALL workers with blocking dedicated streaming
  /// helpers and run `run_batch` on the same shard before unblocking them; also check
  /// `derived_workers` formula wording matches `Facts::cpus_at_once()`. Expect: `run_batch`
  /// switches directly to inline execution without deadlocking or per-item channel round-trips,
  /// returns exact oracle results, and `derived_workers` names logical CPUs in budget.
  #[test]
  fn bulk_pool_all_workers_dedicated_runs_inline_and_formula_matches_cpus_at_once() {
    let derived = derived_workers(18, 4);
    assert_eq!(derived.get(), 14);
    assert_eq!(
      derived.formula,
      "logical CPUs in budget outside spinning shards"
    );

    // (a) Single-worker pool: dedicating the sole worker triggers clean direct inline fallback
    // (`inline_items == 16, offloaded_items == 0`).
    let single_workers = derived!(1, "1 helper reserved dedicated", ["test"]);
    let waiters = derived!(32, "test waiters", ["test"]);
    let mut single_pool = BulkPool::start_with(single_workers, waiters);
    let (batch_out, sum0, observed) = run_on_runtime(1, 32, &single_pool, async move {
      let (tx0, rx0) = mpsc::sync_channel::<u64>(1);
      let d0 = spawn_dedicated(move || rx0.recv().unwrap_or(0))
        .await
        .ok()
        .expect("dedicated 0 on 1-worker pool");

      // Sole worker is dedicated: `run_batch` must run inline cleanly without deadlocking.
      let batch = run_batch((0u64..16).collect(), |v| v * 9 + 1).await;
      let after_batch = counts();

      tx0.send(11).expect("feed d0");
      let s0 = d0.join().await.expect("d0 joined");
      (batch, s0, after_batch)
    });
    assert_eq!(batch_out, (0u64..16).map(|v| v * 9 + 1).collect::<Vec<_>>());
    assert_eq!(sum0, 11);
    assert_eq!((observed.inline_items, observed.offloaded_items), (16, 0));
    single_pool.stop();

    // (b) Multi-worker pool (2 helpers): dedicated cap (`max_dedicated_workers(2) == 1`) reserves
    // worker 0 strictly for batch callbacks so a 2nd dedicated reservation is refused and
    // `run_batch` still offloads cleanly without starvation.
    let two_workers = derived!(2, "2 helpers with dedicated cap 1", ["test"]);
    let mut two_pool = BulkPool::start_with(two_workers, waiters);
    let (batch2, sum1, second_refused, obs2) = run_on_runtime(1, 32, &two_pool, async move {
      let (tx0, rx0) = mpsc::sync_channel::<u64>(1);
      let d0 = spawn_dedicated(move || rx0.recv().unwrap_or(0))
        .await
        .ok()
        .expect("dedicated 0 on 2-worker pool");
      let refused = spawn_dedicated(|| 0u64).await.is_err();
      let batch = run_batch((0u64..16).collect(), |v| v * 9 + 1).await;
      let after_batch = counts();
      tx0.send(22).expect("feed d0");
      let s0 = d0.join().await.expect("d0 joined");
      (batch, s0, refused, after_batch)
    });
    assert!(
      second_refused,
      "2nd dedicated reservation on 2-worker pool must be capped"
    );
    assert_eq!(batch2, (0u64..16).map(|v| v * 9 + 1).collect::<Vec<_>>());
    assert_eq!(sum1, 22);
    assert_eq!((obs2.inline_items, obs2.offloaded_items), (0, 16));
    two_pool.stop();
  }

  /// Polls `handle.try_recv()` cooperatively until it returns `Ok(Some(v))` or `Err(JobAborted)`.
  async fn poll_job_try_recv<R: Send + 'static>(
    handle: &mut JobHandle<R>,
  ) -> Result<R, JobAborted> {
    loop {
      match handle.try_recv() {
        Ok(Some(value)) => return Ok(value),
        Ok(None) => slates_rt::futures::yield_now().await,
        Err(aborted) => return Err(aborted),
      }
    }
  }

  /// Verifies offloaded `spawn_job` happy paths for both `try_recv()` and `join()`.
  fn assert_spawn_job_offloaded_happy_path() {
    let workers = derived!(2, "2 helpers for offloaded spawn_job happy path", ["test"]);
    let waiters = derived!(16, "test waiters", ["test"]);
    let mut pool = BulkPool::start_with(workers, waiters);

    let (try_val, second_try, after_join, joined_val, observed) =
      run_on_runtime(1, 16, &pool, async move {
        let (started_tx, started_rx) = mpsc::sync_channel::<()>(1);
        let (gate_tx, gate_rx) = mpsc::sync_channel::<()>(1);
        let mut via_try = spawn_job(move || {
          let _ = started_tx.send(());
          let _ = gate_rx.recv();
          101u64
        });
        assert!(via_try.is_offloaded(), "gated spawn_job must offload");
        while started_rx.try_recv().is_err() {
          slates_rt::futures::yield_now().await;
        }
        assert_eq!(via_try.try_recv(), Ok(None), "pending while helper gated");
        gate_tx.send(()).expect("release gated spawn_job");
        let try_val = poll_job_try_recv(&mut via_try).await;
        let second_try = via_try.try_recv();
        let after_join = via_try.join().await;

        let via_join = spawn_job(|| 202u64);
        assert!(via_join.is_offloaded(), "second spawn_job must offload");
        let joined_val = via_join.join().await;
        (try_val, second_try, after_join, joined_val, counts())
      });

    assert_eq!(try_val, Ok(101));
    assert_eq!(second_try, Err(JobAborted));
    assert_eq!(after_join, None);
    assert_eq!(joined_val, Some(202));
    assert_eq!((observed.offloaded_items, observed.inline_items), (2, 0));
    pool.stop();
  }

  /// Verifies `JobHandle::try_recv` surfaces terminal `Err(JobAborted)` when a helper unwinds so
  /// non-blocking callers never spin forever.
  fn assert_spawn_job_try_recv_reports_panic() {
    let workers = derived!(1, "1 helper for spawn_job try_recv panic test", ["test"]);
    let waiters = derived!(16, "test waiters", ["test"]);
    let mut pool = BulkPool::start_with(workers, waiters);

    let (first, second, after_join) = run_on_runtime(1, 16, &pool, async move {
      let mut doomed = spawn_job(|| -> u64 { panic!("deliberate spawn_job panic") });
      assert!(doomed.is_offloaded(), "panicking spawn_job must offload");
      let first = poll_job_try_recv(&mut doomed).await;
      let second = doomed.try_recv();
      let after_join = doomed.join().await;
      (first, second, after_join)
    });

    assert_eq!(first, Err(JobAborted));
    assert_eq!(second, Err(JobAborted));
    assert_eq!(after_join, None);
    pool.stop();
  }

  /// Queues an offloaded `spawn_job` behind a panicking job on a 1-worker pool so the worker
  /// drops the queued message unrun (`JobReply::Unrun`), verifying inline recovery through either
  /// `try_recv()` or `join()`.
  fn assert_spawn_job_unrun_recovers_inline(use_try_recv: bool) {
    let workers = derived!(1, "1 helper for spawn_job Unrun recovery test", ["test"]);
    let waiters = derived!(16, "test waiters", ["test"]);
    let mut pool = BulkPool::start_with(workers, waiters);

    let (was_offloaded, recovered, observed) = run_on_runtime(1, 16, &pool, async move {
      let (started_tx, started_rx) = mpsc::sync_channel::<()>(1);
      let (panic_gate_tx, panic_gate_rx) = mpsc::sync_channel::<()>(1);
      let _doomed = spawn_job(move || -> u64 {
        let _ = started_tx.send(());
        let _ = panic_gate_rx.recv();
        panic!("prior job unwinds worker before queued spawn_job runs");
      });
      while started_rx.try_recv().is_err() {
        slates_rt::futures::yield_now().await;
      }
      let mut queued = spawn_job(|| 303u64);
      let was_offloaded = queued.is_offloaded();
      panic_gate_tx.send(()).expect("release panicking job");
      let recovered = if use_try_recv {
        let value = poll_job_try_recv(&mut queued).await.ok();
        assert_eq!(queued.try_recv(), Err(JobAborted));
        value
      } else {
        queued.join().await
      };
      (was_offloaded, recovered, counts())
    });

    assert!(was_offloaded, "queued spawn_job entered worker inbox");
    assert_eq!(recovered, Some(303), "Unrun job recovered inline");
    assert_eq!((observed.offloaded_items, observed.inline_items), (0, 1));
    pool.stop();
  }

  /// Wave 12.1 (`W12-0` R2 P3 #2 + P4 #1): Do: exercise offloaded `spawn_job` happy paths
  /// (`is_offloaded() == true`, `try_recv()`, `join()`), helper panic visibility through
  /// `try_recv() -> Err(JobAborted)`, and `JobReply::Unrun` inline recovery when a helper stops
  /// before executing a queued job. Expect: exact results, terminal abort reporting without
  /// spinning, and inline recovery with accurate `offloaded_items`/`inline_items` counters.
  #[test]
  fn bulk_pool_spawn_job_offloaded_try_recv_join_and_unrun_recovery() {
    assert_spawn_job_offloaded_happy_path();
    assert_spawn_job_try_recv_reports_panic();
    assert_spawn_job_unrun_recovers_inline(false);
    assert_spawn_job_unrun_recovers_inline(true);
  }

  /// P2-8b & R2 P4-1 RED->GREEN: Parked `BulkPool` helper threads MUST call
  /// `slates_hg::revlog_chunk::let_go()` when their queue drains before blocking in
  /// `blocking_recv()`, retaining zero TLS zstd scratch/context heap while idle. Uses a bounded
  /// read-only poll loop (never mutating TLS before observing `0`) so busy CI hosts never flake.
  #[test]
  fn p2_8_bulk_pool_helpers_release_revlog_chunk_tls_before_parking() {
    let workers = derived!(1, "1 helper for TLS let_go-before-park test", ["test"]);
    let waiters = derived!(16, "test waiters", ["test"]);
    let poll_slice_ns = derived!(
      1_000_000_u64,
      "1 ms timing-wheel poll slice for helper park check",
      ["test"]
    );
    let poll_deadline = derived!(
      std::time::Duration::from_secs(5),
      "5 s bounded deadline for 1 helper thread to park under CI contention",
      ["test"]
    );
    let mut pool = BulkPool::start_with(workers, waiters);

    let (warm_bytes, warm_held, after_park_held, after_park_let_go) =
      run_on_runtime(1, 16, &pool, async move {
        let (warm_bytes, warm_held) = spawn_job(|| {
          let mut out = Vec::new();
          let plain = vec![b'a'; 1024];
          slates_hg::revlog_chunk::chunk_storage(&plain, &mut out).expect("chunk_storage");
          (out.len(), slates_hg::revlog_chunk::held_scratch_bytes())
        })
        .join()
        .await
        .expect("warm job");
        let started = std::time::Instant::now();
        let mut observed = warm_held;
        while started.elapsed() < poll_deadline.get() {
          slates_rt::futures::sleep(poll_slice_ns.get())
            .await
            .expect("timing wheel sleep");
          observed = spawn_job(slates_hg::revlog_chunk::held_scratch_bytes)
            .join()
            .await
            .expect("read-only TLS probe job");
          if observed == 0 {
            break;
          }
        }
        let after_park_let_go = spawn_job(slates_hg::revlog_chunk::let_go)
          .join()
          .await
          .expect("final let_go probe job");
        (warm_bytes, warm_held, observed, after_park_let_go)
      });

    assert!(
      warm_bytes > 0 && warm_held > 0,
      "non-vacuity: warm chunk_storage wrote frame ({warm_bytes}B) and populated TLS scratch ({warm_held}B)"
    );
    assert_eq!(
      after_park_held, 0,
      "parked BulkPool helper must release revlog_chunk TLS scratch before parking, still held {after_park_held}B"
    );
    assert_eq!(
      after_park_let_go, 0,
      "parked BulkPool helper must retain 0 bytes on final let_go, got {after_park_let_go}"
    );
    pool.stop();
  }
}
