//! Persistent per-push multi-shard verification pool for Git receive-pack (§4.17.1, A-968 pattern,
//! R2, R3, R8, R9).
//!
//! Replaces per-batch `ComputeScatter::launch_remote` + `Box::pin` task spawning (`3,040` remote
//! chunk spawns and `60.6%` idle remote shards in `w10_git_push_m26.sample.txt`) with one
//! persistent cooperative worker task per remote shard (`!= origin`), fed via bounded FIFO
//! channels (`VERIFY_WORKER_BURST_CREDITS`), dynamic byte-lightest worker dispatch, LPT-heaviest
//! slice ordering, and bounded origin-shard tail stealing (`StealStop`).
//!
//! **Invariants:**
//! - Zero `Arc`/`Rc`/`Mutex`/`RwLock` (R2); zero `unsafe`; zero per-batch task spawns or
//!   `Box::pin` futures; zero busy-spin when `others_waiting()` (`StealStop::OthersWaiting` parks
//!   event-driven on `out_rx.recv().await`).
//! - Remote worker bursts and origin-shard stealing yield within `verify_worker_ceiling_ns`
//!   (`<= STEP_QUANTUM_CEILING_NS`, R9); single groups heavier than `quantum_slice_bytes` run
//!   strictly on remote workers.
//! - Dropping `GitVerifyPool` drops every channel, causing all remote workers to exit cleanly with
//!   zero leaks or orphaned tasks. Single-shard daemons (`workers.is_empty()`) degenerate to
//!   cooperative local verification on the same code path (R8).

use std::collections::VecDeque;

use slates_git::Admission;
use slates_git::object_name::ObjectFormat;
use slates_git::receive::VerifiedGroup;
use slates_git::unpack::Unverified;

use super::{DispatchMeta, LaunchMode};

/// Derived: steady-state in-flight slice credits per remote worker shard (`2`: one executing plus
/// one queued successor so remote workers never park between adjacent slices; R3).
pub(super) const VERIFY_WORKER_CREDITS: usize = 2;

/// Derived: burst in-flight slice credits per remote worker shard (`8`, SplinterDB's target fanout
/// `engine-structure.md §4`), pre-loaded into each worker's bounded channel before owner-shard
/// unpack and settle steps so remote shards stay continuously saturated (R3).
pub(super) const VERIFY_WORKER_BURST_CREDITS: usize = 8;

/// One quantum-sized group of unpacked Git pack objects moved to a worker shard for parallel
/// SHA-1DC/SHA-256 naming, BLAKE3 content hashing, strict `fsck`, commit/tag parsing, and
/// worker-local tree-target deduplication.
pub(super) struct VerifyGroup {
  pub(super) format: ObjectFormat,
  pub(super) room: u64,
  pub(super) bytes: u64,
  pub(super) objects: Vec<Unverified>,
}

/// Executes verification for one [`VerifyGroup`] (SHA-1DC/SHA-256, BLAKE3, strict `fsck`,
/// commit/tag metadata extraction, and worker-local tree-target deduplication).
pub(super) fn run_verify_group(group: VerifyGroup) -> VerifiedGroup {
  slates_git::receive::verify_unpacked_group(group.format, group.room, group.objects)
}

/// Releases every admission hold carried by `group` without admitting its objects.
pub(super) fn release_verified_group(group: VerifiedGroup, admission: &mut Admission) {
  for item in group.items {
    admission.release(item.hold);
  }
}

/// Releases every admission hold carried by unverified `group` on pipeline teardown.
pub(super) fn release_unverified_group(group: VerifyGroup, admission: &mut Admission) {
  for object in group.objects {
    admission.release(object.hold);
  }
}

/// Derived cooperative step ceiling for persistent verify workers and origin-shard stealing:
/// bounded by both the runtime's `step_ceiling_ns()` and `STEP_QUANTUM_CEILING_NS` (half
/// `LOADED_LATENCY_BAR`, A-928) so back-to-back burst groups never hold a shard past one
/// cooperative turn (R3, R9).
pub(super) fn verify_worker_ceiling_ns(step_ceiling: Option<u64>, quantum_ns: u64) -> u64 {
  let cap = crate::config::STEP_QUANTUM_CEILING_NS;
  match step_ceiling {
    Some(0) | None => quantum_ns.min(cap),
    Some(step) => step.min(cap),
  }
}

/// Pure derivation of the target byte size for one dynamically-dispatched [`VerifyGroup`]: bounded
/// by `quantum_group` so every group completes within one cooperative turn, and capped to
/// `batch_bytes / (workers * VERIFY_WORKER_CREDITS)` so even moderate batches split into at least
/// `VERIFY_WORKER_CREDITS` balanced groups per remote shard without leaving workers idle (R3).
pub(super) fn compute_verify_group_bytes(
  quantum_group: u64,
  batch_bytes: u64,
  workers: usize,
) -> u64 {
  let slots = u64::try_from(workers.max(1).saturating_mul(VERIFY_WORKER_CREDITS)).unwrap_or(1);
  let balanced = batch_bytes.checked_div(slots).unwrap_or(0).max(1);
  quantum_group.max(1).min(balanced).max(1)
}

/// Groups consecutive unpacked objects into [`VerifyGroup`]s (at least one object per group,
/// bounded by `cap` bytes so each group completes within one shard step quantum while
/// deduplicating adjacent tree revisions on the worker shard).
pub(super) fn group_unverified(
  raw: Vec<Unverified>,
  format: ObjectFormat,
  room: u64,
  cap: u64,
) -> Vec<VerifyGroup> {
  let cap = cap.max(1);
  let mut groups = Vec::new();
  let mut current = Vec::new();
  let mut current_bytes = 0u64;
  for object in raw {
    let size = u64::try_from(object.content.len())
      .unwrap_or(u64::MAX)
      .max(1);
    if !current.is_empty() && current_bytes.saturating_add(size) > cap {
      groups.push(VerifyGroup {
        format,
        room,
        bytes: current_bytes,
        objects: core::mem::take(&mut current),
      });
      current_bytes = 0;
    }
    current_bytes = current_bytes.saturating_add(size);
    current.push(object);
  }
  if !current.is_empty() {
    groups.push(VerifyGroup {
      format,
      room,
      bytes: current_bytes,
      objects: current,
    });
  }
  groups
}

/// One byte-weighted verification group dispatched to a persistent remote worker shard.
pub(super) struct GitVerifyTask {
  pub(super) batch_seq: u64,
  pub(super) group_idx: usize,
  pub(super) group: VerifyGroup,
}

/// Completed [`GitVerifyTask`] returned from a remote worker shard over the shared completion ring.
pub(super) struct GitVerifyDone {
  pub(super) worker_idx: usize,
  pub(super) batch_seq: u64,
  pub(super) group_idx: usize,
  pub(super) weight: u64,
  pub(super) verified: VerifiedGroup,
}

/// Bounded channel handle and live credit accounting for one persistent remote worker shard.
pub(super) struct VerifyWorkerSlot {
  pub(super) in_tx: slates_rt::sync::Sender<GitVerifyTask>,
  pub(super) in_flight: usize,
  pub(super) in_flight_weight: u64,
}

/// Completed batch ready to settle on the owner shard in exact pack order.
pub(super) struct FinishedBatch {
  pub(super) verified: Vec<VerifiedGroup>,
  pub(super) origin_groups: u64,
  pub(super) has_shadow: bool,
  pub(super) window: u64,
}

/// Why one cooperative owner-shard stealing turn ended in [`GitVerifyPool::steal_front_turn`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StealStop {
  /// No stealable groups remained (or the front batch became ready).
  Exhausted,
  /// Hit the shard's cooperative step ceiling after stealing at least one group.
  HitCeiling,
  /// Another task or client is waiting on this shard; park on remote completions instead of spinning.
  OthersWaiting,
}

/// Moves every real [`slates_git::Hold`] out of `groups` onto the owner shard, replacing each
/// remote task's hold with a zero-byte stub so early [`GitVerifyPool::clear_and_release`] can
/// release 100% of in-flight admission bytes immediately even while remote workers execute.
fn detach_group_holds(groups: &mut [VerifyGroup]) -> Vec<Vec<slates_git::Hold>> {
  let mut zero = Admission::new(0);
  groups
    .iter_mut()
    .map(|group| {
      let mut holds = Vec::with_capacity(group.objects.len());
      for object in &mut group.objects {
        if let Ok(stub) = zero.hold(0) {
          holds.push(core::mem::replace(&mut object.hold, stub));
        }
      }
      holds
    })
    .collect()
}

/// Reassembly buffer for one queued verification batch in exact pack order.
struct QueuedBatch {
  seq: u64,
  slots: Vec<Option<VerifiedGroup>>,
  /// Owner-shard admission holds detached from remote groups before cross-shard dispatch, indexed
  /// by `group_idx` and restored into each `VerifiedGroup` on completion.
  holds: Vec<Vec<slates_git::Hold>>,
  remaining: usize,
  origin_groups: u64,
  local_tasks: Vec<(usize, VerifyGroup)>,
  single_shard: bool,
  has_shadow: bool,
  bytes: u64,
  window: u64,
  quantum_ns: u64,
}

impl QueuedBatch {
  /// Allocates an empty reassembly buffer for `len` groups.
  fn new(
    seq: u64,
    len: usize,
    holds: Vec<Vec<slates_git::Hold>>,
    local_tasks: Vec<(usize, VerifyGroup)>,
    (single_shard, has_shadow): (bool, bool),
    (bytes, window, quantum_ns): (u64, u64, u64),
  ) -> Self {
    let mut slots = Vec::with_capacity(len);
    slots.resize_with(len, || None);
    Self {
      seq,
      slots,
      holds,
      remaining: len,
      origin_groups: 0,
      local_tasks,
      single_shard,
      has_shadow,
      bytes,
      window,
      quantum_ns,
    }
  }

  /// Stores one verified group at its exact pack-order slot, restoring its detached owner-shard
  /// admission holds when present.
  fn place(&mut self, group_idx: usize, mut verified: VerifiedGroup) {
    if let Some(slot) = self.slots.get_mut(group_idx)
      && slot.is_none()
    {
      if let Some(group_holds) = self.holds.get_mut(group_idx) {
        let taken = core::mem::take(group_holds);
        for (item, hold) in verified.items.iter_mut().zip(taken) {
          item.hold = hold;
        }
      }
      *slot = Some(verified);
      self.remaining = self.remaining.saturating_sub(1);
    }
  }

  /// Extracts all verified groups in exact pack order once `remaining == 0`.
  fn into_finished(self) -> Option<FinishedBatch> {
    let verified: Vec<VerifiedGroup> = self.slots.into_iter().collect::<Option<_>>()?;
    Some(FinishedBatch {
      verified,
      origin_groups: self.origin_groups,
      has_shadow: self.has_shadow,
      window: self.window,
    })
  }

  /// Releases all admission holds still held inside this batch on error or teardown.
  fn release_all(self, admission: &mut Admission) {
    for group_holds in self.holds {
      for hold in group_holds {
        admission.release(hold);
      }
    }
    for (_, group) in self.local_tasks {
      release_unverified_group(group, admission);
    }
    for group in self.slots.into_iter().flatten() {
      release_verified_group(group, admission);
    }
  }
}

/// Persistent cooperative pacing clock carried across consecutive ready tasks in
/// [`run_verify_worker`] and local fallback so burst slices yield within
/// [`verify_worker_ceiling_ns`].
struct VerifyWorkerPace {
  ceiling_ns: u64,
  ask_ns: u64,
  turn_began: u64,
  next_ask: u64,
}

impl VerifyWorkerPace {
  /// Initializes pacing state for the current shard thread.
  fn new(quantum_ns: u64) -> Self {
    let ceiling_ns = verify_worker_ceiling_ns(slates_rt::futures::step_ceiling_ns(), quantum_ns);
    let ask_ns = slates_rt::futures::wake_cost_ns()
      .unwrap_or(quantum_ns)
      .max(quantum_ns)
      .min(ceiling_ns);
    let now = slates_rt::futures::now_ns();
    Self {
      ceiling_ns,
      ask_ns,
      turn_began: now,
      next_ask: now.saturating_add(ask_ns),
    }
  }

  /// Resets the turn clock after yielding or waking from a parked `recv`.
  fn reset(&mut self) {
    let now = slates_rt::futures::now_ns();
    self.turn_began = now;
    self.next_ask = now.saturating_add(self.ask_ns);
  }

  /// Yields cooperatively if `ceiling_ns` elapsed or another task/client waits past `ask_ns`.
  async fn maybe_yield(&mut self) {
    let now = slates_rt::futures::now_ns();
    if should_yield_verify_worker(
      now,
      self.turn_began,
      self.ceiling_ns,
      &mut self.next_ask,
      self.ask_ns,
    ) {
      slates_rt::futures::yield_now().await;
      self.reset();
    }
  }
}

/// Evaluates cooperative yield condition for [`VerifyWorkerPace::maybe_yield`].
fn should_yield_verify_worker(
  now: u64,
  turn_began: u64,
  ceiling_ns: u64,
  next_ask: &mut u64,
  ask_ns: u64,
) -> bool {
  if now.saturating_sub(turn_began) >= ceiling_ns {
    return true;
  }
  if now < *next_ask {
    return false;
  }
  let waiting = slates_rt::futures::others_waiting();
  let after_ask = slates_rt::futures::now_ns();
  let ask_cost = after_ask.saturating_sub(now);
  *next_ask = after_ask.saturating_add(ask_ns.max(ask_cost));
  waiting
}

/// Executes `local` groups cooperatively on the owner shard (1-shard R8 or sub-window tail),
/// yielding within [`verify_worker_ceiling_ns`] or whenever another task waits.
async fn run_local_groups_paced(
  local: Vec<(usize, VerifyGroup)>,
  quantum_ns: u64,
) -> Vec<(usize, VerifiedGroup)> {
  let mut out = Vec::with_capacity(local.len());
  if local.is_empty() {
    return out;
  }
  let mut pace = VerifyWorkerPace::new(quantum_ns);
  let mut iter = local.into_iter().peekable();
  while let Some((index, group)) = iter.next() {
    out.push((index, run_verify_group(group)));
    if iter.peek().is_some() {
      pace.maybe_yield().await;
    }
  }
  out
}

/// Persistent cooperative worker task running on one remote shard for the lifetime of a
/// [`GitVerifyPool`], draining tasks strictly in FIFO order while capping continuous un-yielded
/// burst work to [`verify_worker_ceiling_ns`] and exiting cleanly the instant either channel drops.
async fn run_verify_worker(
  worker_idx: usize,
  mut in_rx: slates_rt::sync::ChannelReceiver<GitVerifyTask>,
  out_tx: slates_rt::sync::Sender<GitVerifyDone>,
  quantum_ns: u64,
) {
  let mut pace = VerifyWorkerPace::new(quantum_ns);
  let mut processed_any = false;
  loop {
    let task = match in_rx.try_recv() {
      Ok(Some(task)) => {
        if processed_any {
          pace.maybe_yield().await;
        }
        task
      }
      Ok(None) => {
        let Ok(task) = in_rx.recv().await else {
          return;
        };
        pace.reset();
        task
      }
      Err(_) => return,
    };
    let weight = task.group.bytes.max(1);
    let verified = run_verify_group(task.group);
    processed_any = true;
    let done = GitVerifyDone {
      worker_idx,
      batch_seq: task.batch_seq,
      group_idx: task.group_idx,
      weight,
      verified,
    };
    if out_tx.try_send(done).is_err() {
      return;
    }
  }
}

/// Deduplicated remote worker shards (`!= origin`) in deterministic order.
fn remote_verify_shards(origin: u16, shards: &[u16]) -> Vec<u16> {
  let mut remote = Vec::with_capacity(shards.len());
  for &shard in shards {
    if shard != origin && !remote.contains(&shard) {
      remote.push(shard);
    }
  }
  remote
}

/// Extracts the unsent value from a bounded-channel [`slates_rt::sync::SyncError`].
fn unpack_send_error<T>(err: slates_rt::sync::SyncError<T>) -> T {
  match err {
    slates_rt::sync::SyncError::Full(value)
    | slates_rt::sync::SyncError::Closed(value)
    | slates_rt::sync::SyncError::NotOnShardThread(value) => value,
  }
}

/// Spawns one persistent [`run_verify_worker`] task on remote `shard`, returning its bounded
/// credit slot on success or `None` on backpressure/channel refusal.
fn spawn_verify_worker_slot(
  shard: u16,
  worker_idx: usize,
  out_tx: slates_rt::sync::Sender<GitVerifyDone>,
  quantum_ns: u64,
) -> Option<VerifyWorkerSlot> {
  let (in_tx, in_rx) =
    slates_rt::sync::channel::<GitVerifyTask>(VERIFY_WORKER_BURST_CREDITS).ok()?;
  let task = slates_rt::task::SpawnRequest::new(
    Box::pin(async move {
      run_verify_worker(worker_idx, in_rx, out_tx, quantum_ns).await;
    }),
    None,
  );
  if slates_rt::registry::send_control(shard, slates_rt::control::Control::Spawn(Box::new(task)))
    .is_err()
  {
    return None;
  }
  Some(VerifyWorkerSlot {
    in_tx,
    in_flight: 0,
    in_flight_weight: 0,
  })
}

/// Persistent per-push multi-shard verification pool for Git receive-pack (module docs).
#[derive(Default)]
pub(super) struct GitVerifyPool {
  workers: Vec<VerifyWorkerSlot>,
  out_rx: Option<slates_rt::sync::ChannelReceiver<GitVerifyDone>>,
  initialized: bool,
  batches: VecDeque<QueuedBatch>,
  pending_tasks: VecDeque<GitVerifyTask>,
  next_seq: u64,
  quantum_ns: u64,
  quantum_slice_bytes: u64,
}

impl GitVerifyPool {
  /// Lazily spawns one persistent worker per remote shard using `meta`.
  pub(super) fn ensure_workers(&mut self, meta: &DispatchMeta) {
    if self.initialized {
      return;
    }
    self.initialized = true;
    self.quantum_ns = meta.quantum_ns;
    self.quantum_slice_bytes = meta.quantum_slice_bytes.max(1);
    let remote = remote_verify_shards(meta.origin, &meta.shards);
    if remote.is_empty() {
      return;
    }
    let out_cap = remote
      .len()
      .saturating_mul(VERIFY_WORKER_BURST_CREDITS)
      .max(1);
    let Ok((out_tx, out_rx)) = slates_rt::sync::channel::<GitVerifyDone>(out_cap) else {
      return;
    };
    for shard in remote {
      let worker_idx = self.workers.len();
      if let Some(slot) =
        spawn_verify_worker_slot(shard, worker_idx, out_tx.clone(), meta.quantum_ns)
      {
        self.workers.push(slot);
      }
    }
    if !self.workers.is_empty() {
      self.out_rx = Some(out_rx);
    }
  }

  /// Drops all worker channels so persistent remote workers exit immediately once intake ends.
  pub(super) fn shutdown(&mut self) {
    self.workers.clear();
    self.out_rx = None;
    self.initialized = false;
  }

  /// Drains ready completions, releases every admission hold carried by queued batches (including
  /// detached holds for tasks already in remote worker channels or executing remotely) and pending
  /// tasks, then shuts down all persistent remote workers.
  pub(super) fn clear_and_release(&mut self, admission: &mut Admission) {
    if let Some(out_rx) = self.out_rx.as_mut() {
      while let Ok(Some(done)) = out_rx.try_recv() {
        release_verified_group(done.verified, admission);
      }
    }
    while let Some(task) = self.pending_tasks.pop_front() {
      release_unverified_group(task.group, admission);
    }
    while let Some(batch) = self.batches.pop_front() {
      batch.release_all(admission);
    }
    self.shutdown();
  }

  /// Whether at least one persistent remote worker shard is active (`false` on 1-shard R8).
  pub(super) fn has_remote_workers(&self) -> bool {
    !self.workers.is_empty()
  }

  /// Number of batches currently queued in flight.
  pub(super) fn in_flight_len(&self) -> usize {
    self.batches.len()
  }

  /// Whether no batches are currently queued in flight.
  pub(super) fn is_empty(&self) -> bool {
    self.batches.is_empty()
  }

  /// Total uncompressed bytes currently held across all in-flight batches (primary copies).
  pub(super) fn in_flight_bytes(&self) -> u64 {
    self
      .batches
      .iter()
      .fold(0u64, |acc, batch| acc.saturating_add(batch.bytes))
  }

  /// Single-window byte budget snapshotted on the oldest queued batch, if any.
  pub(super) fn front_window(&self) -> Option<u64> {
    self.batches.front().map(|batch| batch.window)
  }

  /// Total slices currently in flight across all remote workers.
  fn total_in_flight(&self) -> usize {
    self
      .workers
      .iter()
      .fold(0usize, |acc, worker| acc.saturating_add(worker.in_flight))
  }

  /// Whether the front queued batch has received every group's verified output.
  fn front_is_ready(&self) -> bool {
    self
      .batches
      .front()
      .is_some_and(|batch| batch.remaining == 0 && batch.local_tasks.is_empty())
  }

  /// Enqueues `raw` as one pack-order batch, slicing LPT-heaviest first onto persistent remote
  /// workers (or retaining locally on 1-shard R8 / `LaunchMode::Local`). Returns `Ok(concurrent)`
  /// indicating whether a prior batch was already in flight, or `Err(())` if a remote worker
  /// channel closed unexpectedly.
  pub(super) fn enqueue_batch(
    &mut self,
    meta: &DispatchMeta,
    mode: LaunchMode,
    raw: Vec<Unverified>,
    batch_bytes: u64,
    has_shadow: bool,
  ) -> Result<bool, ()> {
    self.ensure_workers(meta);
    if raw.is_empty() {
      return Ok(false);
    }
    let use_remote = mode != LaunchMode::Local && self.has_remote_workers();
    let seq = self.next_seq;
    self.next_seq = self.next_seq.saturating_add(1);
    let was_non_empty = !self.batches.is_empty();
    if !use_remote {
      let groups = group_unverified(raw, meta.format, meta.room, meta.group_bytes);
      let len = groups.len();
      let local_tasks = groups.into_iter().enumerate().collect();
      self.batches.push_back(QueuedBatch::new(
        seq,
        len,
        Vec::new(),
        local_tasks,
        (!self.has_remote_workers(), has_shadow),
        (batch_bytes, meta.window_budget, meta.quantum_ns),
      ));
      return Ok(false);
    }
    let slice_cap = compute_verify_group_bytes(meta.group_bytes, batch_bytes, self.workers.len());
    let mut groups = group_unverified(raw, meta.format, meta.room, slice_cap);
    let holds = detach_group_holds(&mut groups);
    let len = groups.len();
    self.batches.push_back(QueuedBatch::new(
      seq,
      len,
      holds,
      Vec::new(),
      (false, has_shadow),
      (batch_bytes, meta.window_budget, meta.quantum_ns),
    ));
    let mut indexed: Vec<(usize, VerifyGroup)> = groups.into_iter().enumerate().collect();
    indexed.sort_unstable_by(|left, right| {
      right
        .1
        .bytes
        .cmp(&left.1.bytes)
        .then_with(|| left.0.cmp(&right.0))
    });
    for (group_idx, group) in indexed {
      self.pending_tasks.push_back(GitVerifyTask {
        batch_seq: seq,
        group_idx,
        group,
      });
    }
    if !self.pump_burst() {
      return Err(());
    }
    Ok(was_non_empty)
  }

  /// Non-blockingly drains completed remote groups, refills idle workers, and pops the front batch
  /// if it is already complete. Returns `Err(())` only if a remote worker channel closed.
  pub(super) fn try_pop_ready_front(&mut self) -> Result<Option<FinishedBatch>, ()> {
    if !self.workers.is_empty() && !self.pump_burst() {
      return Err(());
    }
    if self.front_is_ready() {
      Ok(self.pop_front_done())
    } else {
      Ok(None)
    }
  }

  /// Records one completed remote group and decrements its worker's in-flight credits.
  fn apply_worker_done(&mut self, done: GitVerifyDone) {
    if let Some(worker) = self.workers.get_mut(done.worker_idx) {
      worker.in_flight = worker.in_flight.saturating_sub(1);
      worker.in_flight_weight = worker.in_flight_weight.saturating_sub(done.weight);
    }
    if let Some(batch) = self
      .batches
      .iter_mut()
      .find(|batch| batch.seq == done.batch_seq)
    {
      batch.place(done.group_idx, done.verified);
    }
  }

  /// Returns the index of the byte-lightest remote worker with free credit below `credit_cap`.
  fn lightest_free_worker(&self, credit_cap: usize) -> Option<usize> {
    self
      .workers
      .iter()
      .enumerate()
      .filter(|(_, worker)| worker.in_flight < credit_cap)
      .min_by_key(|(idx, worker)| (worker.in_flight_weight, worker.in_flight, *idx))
      .map(|(idx, _)| idx)
  }

  /// Non-blockingly drains completions and refills remote workers up to [`VERIFY_WORKER_CREDITS`].
  fn pump(&mut self) -> bool {
    self.pump_with_cap(VERIFY_WORKER_CREDITS)
  }

  /// Non-blockingly drains completions and burst-feeds remote workers up to
  /// [`VERIFY_WORKER_BURST_CREDITS`].
  fn pump_burst(&mut self) -> bool {
    self.pump_with_cap(VERIFY_WORKER_BURST_CREDITS)
  }

  /// Drains completed remote groups and dispatches pending tasks up to `credit_cap` per worker.
  fn pump_with_cap(&mut self, credit_cap: usize) -> bool {
    if !self.drain_ready_completions() {
      return false;
    }
    self.dispatch_ready_tasks(credit_cap)
  }

  /// Drains all currently queued completions from `self.out_rx` without parking. Returns `false`
  /// when `out_rx` has closed while remote workers exist.
  fn drain_ready_completions(&mut self) -> bool {
    loop {
      let Some(out_rx) = self.out_rx.as_mut() else {
        return self.workers.is_empty();
      };
      match out_rx.try_recv() {
        Ok(Some(done)) => self.apply_worker_done(done),
        Ok(None) => return true,
        Err(_) => {
          self.out_rx = None;
          return false;
        }
      }
    }
  }

  /// Sends pending tasks to remote workers with available credit below `credit_cap`, picking the
  /// byte-lightest worker first so heavy groups balance evenly across all remote shards.
  fn dispatch_ready_tasks(&mut self, credit_cap: usize) -> bool {
    let mut dispatched = 0u64;
    while let Some(worker_idx) = self.lightest_free_worker(credit_cap) {
      let Some(task) = self.pending_tasks.pop_front() else {
        break;
      };
      let weight = task.group.bytes.max(1);
      let Some(worker) = self.workers.get_mut(worker_idx) else {
        self.pending_tasks.push_front(task);
        break;
      };
      match worker.in_tx.try_send(task) {
        Ok(()) => {
          worker.in_flight = worker.in_flight.saturating_add(1);
          worker.in_flight_weight = worker.in_flight_weight.saturating_add(weight);
          dispatched = dispatched.saturating_add(1);
        }
        Err(err) => {
          let closed = matches!(err, slates_rt::sync::SyncError::Closed(_));
          self.pending_tasks.push_front(unpack_send_error(err));
          if closed {
            return false;
          }
          break;
        }
      }
    }
    if dispatched > 0 {
      let _ = crate::state::with_state(|state| {
        state.count(crate::xshard::COMPUTE_SCATTER_REMOTE_CHUNKS, dispatched);
      });
    }
    true
  }

  /// Whether `task` fits within `self.quantum_slice_bytes` so the owner shard can steal it without
  /// stalling past `STEP_QUANTUM_CEILING_NS` (R9).
  fn task_stealable(&self, task: &GitVerifyTask) -> bool {
    task.group.bytes <= self.quantum_slice_bytes
  }

  /// Index of a stealable task in `self.pending_tasks`, preferring the lightest tail task of the
  /// front batch first and only stealing from a later batch while strictly more than
  /// `workers.len() * VERIFY_WORKER_CREDITS` tasks remain pending so remote workers never starve.
  fn stealable_task_pos(&self) -> Option<usize> {
    let front_seq = self.batches.front()?.seq;
    if let Some(front_pos) = self
      .pending_tasks
      .iter()
      .rposition(|task| task.batch_seq == front_seq && self.task_stealable(task))
    {
      return Some(front_pos);
    }
    let reserve = self.workers.len().saturating_mul(VERIFY_WORKER_CREDITS);
    if self.pending_tasks.len() > reserve {
      return self.pending_tasks.len().checked_sub(1).filter(|&pos| {
        self
          .pending_tasks
          .get(pos)
          .is_some_and(|task| self.task_stealable(task))
      });
    }
    None
  }

  /// Cooperatively steals and verifies one tail group on the owner shard, placing its result
  /// directly into its owning [`QueuedBatch`] and counting it toward `origin_groups`.
  fn steal_one_task(&mut self) -> bool {
    let Some(pos) = self.stealable_task_pos() else {
      return false;
    };
    let Some(task) = self.pending_tasks.remove(pos) else {
      return false;
    };
    let verified = run_verify_group(task.group);
    if let Some(batch) = self
      .batches
      .iter_mut()
      .find(|batch| batch.seq == task.batch_seq)
    {
      batch.place(task.group_idx, verified);
      batch.origin_groups = batch.origin_groups.saturating_add(1);
    }
    true
  }

  /// Runs one cooperative owner-shard stealing turn bounded by `ceiling_ns` and `!waiting()`,
  /// pumping remote workers after every stolen group and stopping immediately once `front_is_ready`.
  pub(super) fn steal_front_turn(
    &mut self,
    ceiling_ns: u64,
    now: impl Fn() -> u64,
    waiting: impl Fn() -> bool,
  ) -> Option<(u64, StealStop)> {
    let began = now();
    let mut stolen = 0u64;
    while self.stealable_task_pos().is_some() {
      if waiting() {
        return Some((stolen, StealStop::OthersWaiting));
      }
      if !self.steal_one_task() {
        break;
      }
      stolen = stolen.saturating_add(1);
      if !self.pump() {
        return None;
      }
      if self.front_is_ready() {
        return Some((stolen, StealStop::Exhausted));
      }
      if now().saturating_sub(began) >= ceiling_ns {
        return Some((stolen, StealStop::HitCeiling));
      }
    }
    Some((stolen, StealStop::Exhausted))
  }

  /// Pops the completed front batch in exact pack order.
  fn pop_front_done(&mut self) -> Option<FinishedBatch> {
    self.batches.pop_front()?.into_finished()
  }

  /// Awaits one remote worker completion event on `self.out_rx` (guarded against deadlocks when
  /// zero tasks are in flight).
  async fn await_one_completion(&mut self) -> bool {
    if self.total_in_flight() == 0 {
      return false;
    }
    let Some(out_rx) = self.out_rx.as_mut() else {
      return false;
    };
    let Ok(done) = out_rx.recv().await else {
      self.out_rx = None;
      return false;
    };
    self.apply_worker_done(done);
    true
  }

  /// Runs a local-only front batch (1-shard R8 or sub-window tail) cooperatively on the owner shard.
  async fn finish_front_local(&mut self) -> Option<FinishedBatch> {
    let mut batch = self.batches.pop_front()?;
    let local = core::mem::take(&mut batch.local_tasks);
    let counted = usize::from(batch.single_shard).saturating_mul(local.len());
    batch.origin_groups = batch
      .origin_groups
      .saturating_add(u64::try_from(counted).unwrap_or(u64::MAX));
    let done = run_local_groups_paced(local, batch.quantum_ns).await;
    for (group_idx, verified) in done {
      batch.place(group_idx, verified);
    }
    batch.into_finished()
  }

  /// Awaits the front batch in exact pack order while keeping remote workers continuously fed and
  /// cooperatively stealing small tail groups on the owner shard strictly within
  /// [`verify_worker_ceiling_ns`] whenever `!others_waiting()`. Parks event-driven on
  /// `await_one_completion()` whenever another task waits (`StealStop::OthersWaiting`) or no
  /// stealable groups remain (`StealStop::Exhausted`).
  pub(super) async fn await_front_batch(&mut self, allow_steal: bool) -> Option<FinishedBatch> {
    let is_local = self
      .batches
      .front()
      .is_some_and(|batch| !batch.local_tasks.is_empty());
    if is_local || self.workers.is_empty() {
      return self.finish_front_local().await;
    }
    let ceiling_ns =
      verify_worker_ceiling_ns(slates_rt::futures::step_ceiling_ns(), self.quantum_ns);
    loop {
      if !self.pump_burst() {
        return None;
      }
      if self.front_is_ready() {
        return self.pop_front_done();
      }
      if allow_steal && self.stealable_task_pos().is_some() {
        let (_, stop) = self.steal_front_turn(
          ceiling_ns,
          slates_rt::futures::now_ns,
          slates_rt::futures::others_waiting,
        )?;
        if self.front_is_ready() {
          return self.pop_front_done();
        }
        if stop == StealStop::HitCeiling {
          slates_rt::futures::yield_now().await;
          continue;
        }
      }
      if !self.await_one_completion().await {
        return None;
      }
    }
  }
}

#[cfg(test)]
impl GitVerifyPool {
  /// Constructs a manual in-memory [`GitVerifyPool`] backed by caller-owned channels (no spawned
  /// worker tasks) for deterministic unit tests of stealing, weight caps, and event-driven parks.
  pub(super) fn from_test_parts(
    workers: Vec<VerifyWorkerSlot>,
    out_rx: slates_rt::sync::ChannelReceiver<GitVerifyDone>,
    quantum_ns: u64,
    quantum_slice_bytes: u64,
  ) -> Self {
    Self {
      workers,
      out_rx: Some(out_rx),
      initialized: true,
      batches: VecDeque::new(),
      pending_tasks: VecDeque::new(),
      next_seq: 0,
      quantum_ns,
      quantum_slice_bytes: quantum_slice_bytes.max(1),
    }
  }

  /// Queues a batch directly into `self.pending_tasks` without pumping workers (for deterministic
  /// stealing unit tests).
  pub(super) fn push_test_batch(&mut self, mut groups: Vec<VerifyGroup>) -> u64 {
    let seq = self.next_seq;
    self.next_seq = self.next_seq.saturating_add(1);
    let holds = detach_group_holds(&mut groups);
    let len = groups.len();
    let bytes = groups
      .iter()
      .fold(0u64, |acc, group| acc.saturating_add(group.bytes));
    self.batches.push_back(QueuedBatch::new(
      seq,
      len,
      holds,
      Vec::new(),
      (false, false),
      (bytes, bytes.max(1), self.quantum_ns),
    ));
    for (group_idx, group) in groups.into_iter().enumerate() {
      self.pending_tasks.push_back(GitVerifyTask {
        batch_seq: seq,
        group_idx,
        group,
      });
    }
    seq
  }

  /// Number of un-dispatched tasks remaining in `pending_tasks` (test helper).
  pub(super) fn pending_tasks_len(&self) -> usize {
    self.pending_tasks.len()
  }

  /// Number of active remote worker slots (test helper).
  pub(super) fn worker_count(&self) -> usize {
    self.workers.len()
  }

  /// Pumps pending tasks up to steady-state credits (test helper).
  pub(super) fn test_pump(&mut self) -> bool {
    self.pump()
  }
}
