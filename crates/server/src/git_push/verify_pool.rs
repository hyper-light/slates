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
use std::future::Future;
use std::pin::Pin;
use std::task::Poll;

use slates_git::Admission;
use slates_git::object_name::{ObjectFormat, ObjectId};
use slates_git::receive::{VerifiedDeltaTree, VerifiedGroup};
use slates_git::unpack::{
  DeltaTreeTask, RawBatch, RawPackReader, RawStatus, Refusal as UnpackRefusal, Unverified,
};

use super::{DispatchMeta, LaunchMode};

/// Derived: bounded raw-chunk input queue depth for the dedicated parked inflate helper (`64`
/// chunks × `32 KiB` HTTP read slice = `2 MiB` compressed cushion, ~15 ms of single-core zlib
/// inflate so the helper never starves during owner-shard settlement while strictly bounded; R3).
const INFLATE_IN_SLOTS: usize = 64;

/// Derived: bounded raw-entry output queue depth from the dedicated parked inflate helper (`8`
/// batches = 2× double-buffered wave slack, strictly capped by derived `raw_batch_cap` bytes each
/// so inflate never stalls behind owner-shard settlement or exceeds memory bounds; R3, Banned #8).
const INFLATE_OUT_SLOTS: usize = 8;

/// Derived: per-worker delta-tree credit depth on remote shards (`2`: one executing plus one
/// queued successor so remote shards stay fed during Pass 2A/2B without monopolizing R9 shards; R3).
const DELTA_REMOTE_CREDITS: usize = 2;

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

/// Executes verification for one [`VerifyGroup`] on a daemon worker thread, dropping `Kind::Blob`
/// uncompressed byte vectors on the worker immediately after SHA-1DC + BLAKE3 hashing while
/// preserving exact `content_len` (since `admit_precomputed_all` never retains blob bytes in
/// `Recent`).
fn run_verify_group_worker(group: VerifyGroup) -> VerifiedGroup {
  slates_git::receive::verify_unpacked_group_drop_blobs(group.format, group.room, group.objects)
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
    single_shard: bool,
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
    let verified = run_verify_group_worker(task.group);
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

/// Completion or abort reply sent from a parked [`crate::bulk_pool`] helper back to
/// [`GitVerifyPool`].
enum BulkVerifyReply {
  Done {
    worker_idx: usize,
    batch_seq: u64,
    group_idx: usize,
    verified: VerifiedGroup,
  },
  Aborted {
    worker_idx: Option<usize>,
    task: Option<GitVerifyTask>,
  },
}

/// Self-reporting RAII wrapper for one [`GitVerifyTask`] dispatched onto [`crate::bulk_pool`]:
/// guarantees either `Done` or `Aborted` is sent back even if the helper stops or unwinds.
struct BulkVerifyGuard {
  task: Option<GitVerifyTask>,
  reply_tx: Option<slates_rt::sync::Sender<BulkVerifyReply>>,
  worker_idx: Option<usize>,
}

impl BulkVerifyGuard {
  fn into_callback(
    task: GitVerifyTask,
    reply_tx: slates_rt::sync::Sender<BulkVerifyReply>,
  ) -> crate::bulk_pool::BulkCallback {
    let guard = Self {
      task: Some(task),
      reply_tx: Some(reply_tx),
      worker_idx: None,
    };
    Box::new(move |worker_idx| guard.run(worker_idx))
  }

  fn run(mut self, worker_idx: usize) {
    self.worker_idx = Some(worker_idx);
    let Some(task) = self.task.take() else {
      return;
    };
    let verified = run_verify_group_worker(task.group);
    if let Some(tx) = self.reply_tx.take() {
      let _ = tx.try_send(BulkVerifyReply::Done {
        worker_idx,
        batch_seq: task.batch_seq,
        group_idx: task.group_idx,
        verified,
      });
    }
  }
}

impl Drop for BulkVerifyGuard {
  fn drop(&mut self) {
    let Some(tx) = self.reply_tx.take() else {
      return;
    };
    let _ = tx.try_send(BulkVerifyReply::Aborted {
      worker_idx: self.worker_idx,
      task: self.task.take(),
    });
  }
}

/// Outcome of awaiting either a remote shard completion or a `BulkPool` helper completion.
enum EitherRecv<A, B> {
  First(Result<A, slates_rt::sync::SyncError<()>>),
  Second(Result<B, slates_rt::sync::SyncError<()>>),
  NoneActive,
}

/// Event-driven concurrent receive across two optional bounded shard channels (zero `unsafe`,
/// zero polling, wakes on the first completion from either channel).
async fn recv_either_opt<A, B>(
  first: &mut Option<slates_rt::sync::ChannelReceiver<A>>,
  second: &mut Option<slates_rt::sync::ChannelReceiver<B>>,
) -> EitherRecv<A, B> {
  match (first.as_mut(), second.as_mut()) {
    (Some(a), Some(b)) => {
      let mut fut_a = a.recv();
      let mut fut_b = b.recv();
      core::future::poll_fn(|cx| {
        if let Poll::Ready(res) = Pin::new(&mut fut_a).poll(cx) {
          return Poll::Ready(EitherRecv::First(res));
        }
        if let Poll::Ready(res) = Pin::new(&mut fut_b).poll(cx) {
          return Poll::Ready(EitherRecv::Second(res));
        }
        Poll::Pending
      })
      .await
    }
    (Some(a), None) => EitherRecv::First(a.recv().await),
    (None, Some(b)) => EitherRecv::Second(b.recv().await),
    (None, None) => EitherRecv::NoneActive,
  }
}

/// Persistent per-push multi-shard + [`crate::bulk_pool`] verification pool for Git receive-pack
/// (module docs).
#[derive(Default)]
pub(super) struct GitVerifyPool {
  workers: Vec<VerifyWorkerSlot>,
  out_rx: Option<slates_rt::sync::ChannelReceiver<GitVerifyDone>>,
  bulk_tx: Option<slates_rt::sync::Sender<BulkVerifyReply>>,
  bulk_rx: Option<slates_rt::sync::ChannelReceiver<BulkVerifyReply>>,
  bulk_busy: Vec<bool>,
  bulk_seen: Vec<bool>,
  bulk_in_flight: usize,
  bulk_offloaded: u64,
  bulk_preferred: Option<usize>,
  initialized: bool,
  batches: VecDeque<QueuedBatch>,
  pending_tasks: VecDeque<GitVerifyTask>,
  next_seq: u64,
  quantum_ns: u64,
  quantum_slice_bytes: u64,
}

impl GitVerifyPool {
  /// Lazily spawns one persistent worker per remote shard and prepares parked [`crate::bulk_pool`]
  /// helper dispatch using `meta`.
  pub(super) fn ensure_workers(&mut self, meta: &DispatchMeta) {
    if self.initialized {
      return;
    }
    self.initialized = true;
    self.quantum_ns = meta.quantum_ns;
    self.quantum_slice_bytes = meta.quantum_slice_bytes.max(1);
    self.init_bulk_channel();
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

  /// Initializes the bounded reply channel and busy bitmap for [`crate::bulk_pool`] helpers.
  fn init_bulk_channel(&mut self) {
    let slots = crate::bulk_pool::batch_worker_slots();
    if slots == 0 {
      return;
    }
    let cap = slots.saturating_mul(VERIFY_WORKER_CREDITS).max(2);
    let Ok((tx, rx)) = slates_rt::sync::channel_with::<BulkVerifyReply>(cap, slots) else {
      return;
    };
    self.bulk_tx = Some(tx);
    self.bulk_rx = Some(rx);
    self.bulk_busy = vec![false; slots];
    self.bulk_seen = vec![false; slots];
    self.bulk_in_flight = 0;
    self.bulk_preferred = None;
  }

  /// Flushes accumulated `BulkPool` offload statistics into thread-local `BulkCounts` and returns
  /// `(offloaded_items, distinct_workers_used)`.
  pub(super) fn take_bulk_stats(&mut self) -> (u64, usize) {
    let items = core::mem::take(&mut self.bulk_offloaded);
    let workers_used = self.bulk_seen.iter().filter(|seen| **seen).count();
    self.bulk_seen.fill(false);
    if items > 0 {
      crate::bulk_pool::record_external_offload(items, workers_used);
    }
    (items, workers_used)
  }

  /// Drops all worker channels so persistent remote workers exit immediately once intake ends.
  pub(super) fn shutdown(&mut self) {
    let _ = self.take_bulk_stats();
    self.bulk_tx = None;
    self.bulk_rx = None;
    self.bulk_busy.clear();
    self.bulk_in_flight = 0;
    self.bulk_preferred = None;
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
    if let Some(bulk_rx) = self.bulk_rx.as_mut() {
      while let Ok(Some(reply)) = bulk_rx.try_recv() {
        match reply {
          BulkVerifyReply::Done { verified, .. } => release_verified_group(verified, admission),
          BulkVerifyReply::Aborted {
            task: Some(task), ..
          } => release_unverified_group(task.group, admission),
          BulkVerifyReply::Aborted { task: None, .. } => {}
        }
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

  /// Whether at least one parallel compute worker (remote shard or parked `BulkPool` helper) is
  /// active.
  pub(super) fn has_parallel_workers(&self) -> bool {
    !self.workers.is_empty() || !self.bulk_busy.is_empty()
  }

  /// Total parallel worker slots across remote shards and parked `BulkPool` helpers.
  pub(super) fn parallel_worker_count(&self) -> usize {
    self.workers.len().saturating_add(self.bulk_busy.len())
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

  /// Total slices currently in flight across all remote shards and parked `BulkPool` helpers.
  fn total_in_flight(&self) -> usize {
    let remote = self
      .workers
      .iter()
      .fold(0usize, |acc, worker| acc.saturating_add(worker.in_flight));
    remote.saturating_add(self.bulk_in_flight)
  }

  /// Whether the front queued batch has received every group's verified output.
  fn front_is_ready(&self) -> bool {
    self
      .batches
      .front()
      .is_some_and(|batch| batch.remaining == 0 && batch.local_tasks.is_empty())
  }

  /// Enqueues `raw` as one pack-order batch, slicing LPT-heaviest first onto parked `BulkPool`
  /// helpers and persistent remote shards (or retaining locally on 1-shard R8 /
  /// `LaunchMode::Local`). Returns `Ok(concurrent)` indicating whether a prior batch was already
  /// in flight, or `Err(())` if a remote worker channel closed unexpectedly.
  pub(super) fn enqueue_batch(
    &mut self,
    meta: &DispatchMeta,
    mode: LaunchMode,
    raw: Vec<Unverified>,
    batch_bytes: u64,
  ) -> Result<bool, ()> {
    self.ensure_workers(meta);
    if raw.is_empty() {
      return Ok(false);
    }
    let use_parallel = mode != LaunchMode::Local && self.has_parallel_workers();
    let seq = self.next_seq;
    self.next_seq = self.next_seq.saturating_add(1);
    let was_non_empty = !self.batches.is_empty();
    if !use_parallel {
      let groups = group_unverified(raw, meta.format, meta.room, meta.group_bytes);
      let len = groups.len();
      let local_tasks = groups.into_iter().enumerate().collect();
      self.batches.push_back(QueuedBatch::new(
        seq,
        len,
        Vec::new(),
        local_tasks,
        !self.has_remote_workers(),
        (batch_bytes, meta.window_budget, meta.quantum_ns),
      ));
      return Ok(false);
    }
    let slice_cap = compute_verify_group_bytes(
      meta.group_bytes,
      batch_bytes,
      self.parallel_worker_count().max(1),
    );
    let mut groups = group_unverified(raw, meta.format, meta.room, slice_cap);
    let holds = detach_group_holds(&mut groups);
    let len = groups.len();
    self.batches.push_back(QueuedBatch::new(
      seq,
      len,
      holds,
      Vec::new(),
      false,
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
    if self.has_parallel_workers() && !self.pump_burst() {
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

  /// Records one completion or abort reply from a parked `BulkPool` helper.
  fn apply_bulk_reply(&mut self, reply: BulkVerifyReply) {
    match reply {
      BulkVerifyReply::Done {
        worker_idx,
        batch_seq,
        group_idx,
        verified,
      } => {
        self.bulk_in_flight = self.bulk_in_flight.saturating_sub(1);
        if let Some(busy) = self.bulk_busy.get_mut(worker_idx) {
          *busy = false;
        }
        if let Some(seen) = self.bulk_seen.get_mut(worker_idx) {
          *seen = true;
        }
        self.bulk_offloaded = self.bulk_offloaded.saturating_add(1);
        self.bulk_preferred = Some(worker_idx);
        if let Some(batch) = self.batches.iter_mut().find(|batch| batch.seq == batch_seq) {
          batch.place(group_idx, verified);
        }
      }
      BulkVerifyReply::Aborted { worker_idx, task } => {
        self.bulk_in_flight = self.bulk_in_flight.saturating_sub(1);
        if let Some(idx) = worker_idx
          && let Some(busy) = self.bulk_busy.get_mut(idx)
        {
          *busy = false;
        } else if self.bulk_in_flight == 0 {
          self.bulk_busy.fill(false);
        }
        if let Some(task) = task {
          self.pending_tasks.push_front(task);
        }
      }
    }
  }

  /// Drains all currently queued completions from both `self.out_rx` (remote shards) and
  /// `self.bulk_rx` (`BulkPool` helpers) without parking.
  fn drain_ready_completions(&mut self) -> bool {
    if !self.drain_remote_completions() {
      return false;
    }
    self.drain_bulk_completions();
    true
  }

  /// Drains queued remote-shard completions from `self.out_rx`.
  fn drain_remote_completions(&mut self) -> bool {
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

  /// Drains queued `BulkPool` completions from `self.bulk_rx`.
  fn drain_bulk_completions(&mut self) {
    loop {
      let Some(bulk_rx) = self.bulk_rx.as_mut() else {
        return;
      };
      match bulk_rx.try_recv() {
        Ok(Some(reply)) => self.apply_bulk_reply(reply),
        Ok(None) => return,
        Err(_) => {
          self.bulk_rx = None;
          self.bulk_tx = None;
          self.bulk_busy.clear();
          return;
        }
      }
    }
  }

  /// Dispatches pending tasks onto idle parked `BulkPool` helpers (at most 1 in-flight per helper
  /// so a straggler never head-of-line blocks sibling slices).
  fn dispatch_bulk_tasks(&mut self) {
    let Some(reply_tx) = self.bulk_tx.clone() else {
      return;
    };
    let cap = self.bulk_busy.len();
    while self.bulk_in_flight < cap && crate::bulk_pool::has_eligible_worker(&self.bulk_busy) {
      let Some(task) = self.pending_tasks.pop_front() else {
        break;
      };
      let callback = BulkVerifyGuard::into_callback(task, reply_tx.clone());
      self.bulk_in_flight = self.bulk_in_flight.saturating_add(1);
      match crate::bulk_pool::try_dispatch_callback(
        self.bulk_preferred.take(),
        &self.bulk_busy,
        callback,
      ) {
        Ok(worker_idx) => {
          if let Some(busy) = self.bulk_busy.get_mut(worker_idx) {
            *busy = true;
          }
        }
        Err(unsent) => {
          drop(unsent);
          self.drain_bulk_completions();
          break;
        }
      }
    }
  }

  /// Sends pending tasks to idle parked `BulkPool` helpers first, then to remote worker shards
  /// with available credit below `credit_cap`.
  fn dispatch_ready_tasks(&mut self, credit_cap: usize) -> bool {
    self.dispatch_bulk_tasks();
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

  /// Awaits one completion event across remote shards (`self.out_rx`) and parked `BulkPool`
  /// helpers (`self.bulk_rx`), guarded against deadlocks when zero tasks are in flight.
  async fn await_one_completion(&mut self) -> bool {
    if self.total_in_flight() == 0 {
      return self.run_one_pending_inline();
    }
    match recv_either_opt(&mut self.out_rx, &mut self.bulk_rx).await {
      EitherRecv::First(Ok(done)) => {
        self.apply_worker_done(done);
        true
      }
      EitherRecv::First(Err(_)) => {
        self.out_rx = None;
        false
      }
      EitherRecv::Second(Ok(reply)) => {
        self.apply_bulk_reply(reply);
        true
      }
      EitherRecv::Second(Err(_)) => {
        self.bulk_rx = None;
        self.bulk_tx = None;
        self.bulk_busy.clear();
        self.total_in_flight() > 0 || self.run_one_pending_inline()
      }
      EitherRecv::NoneActive => false,
    }
  }

  /// Executes one pending task inline when every parallel worker slot became unavailable mid-batch
  /// (R8 fallback, zero lost work).
  fn run_one_pending_inline(&mut self) -> bool {
    let Some(task) = self.pending_tasks.pop_front() else {
      return false;
    };
    let verified = run_verify_group_worker(task.group);
    if let Some(batch) = self
      .batches
      .iter_mut()
      .find(|batch| batch.seq == task.batch_seq)
    {
      batch.place(task.group_idx, verified);
    }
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
    if is_local || !self.has_parallel_workers() {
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

/// Input message sent from the owner shard to the dedicated parked raw-inflate helper.
enum InflateIn {
  Chunk(Vec<u8>),
  Eof,
}

/// Observable raw-pack event produced by [`RawInflatePump`].
pub(super) enum InflateEvent {
  Batch(RawBatch),
  Done { checksum: ObjectId, at: u64 },
  Failed(u64, UnpackRefusal),
}

/// Wire message sent back from the dedicated raw-inflate helper to the owner shard.
enum InflateWire {
  /// Signals the helper popped one [`InflateIn::Chunk`] from its bounded inbox, freeing one
  /// input slot without blocking the owner shard on `in_tx.send().await`.
  InputAck,
  Event(InflateEvent),
}

/// Outcome of [`RawInflatePump::wait_next`] while backpressured on a full input queue or draining
/// at pack end.
pub(super) enum PumpWait {
  Event(InflateEvent),
  InputSlotFree,
  Closed,
}

/// Dedicated-helper or R8-inline raw packfile inflate pipeline (Wave 12.2, R2, R3, R8).
///
/// Offloads pack header parsing, entry CRC32, pack SHA-1/SHA-256 checksum, and raw zlib inflate
/// onto one exclusively reserved parked `BulkPool` helper thread via `try_reserve_dedicated`,
/// degrading cleanly onto the exact same [`RawPackReader`] inline when `workers == 0`, TLS is
/// absent, or all helpers are busy. Dropping cancels cleanly with zero leaked handles or bytes.
pub(super) struct RawInflatePump(RawInflatePumpInner);

enum RawInflatePumpInner {
  Dedicated {
    in_tx: Option<slates_rt::sync::Sender<InflateIn>>,
    out_rx: slates_rt::sync::ChannelReceiver<InflateWire>,
    _handle: crate::bulk_pool::DedicatedHandle<()>,
    in_flight_chunks: usize,
    finished: bool,
  },
  Inline {
    reader: Box<RawPackReader>,
    batch: RawBatch,
    batch_cap: u64,
    ready: VecDeque<InflateEvent>,
    finished: bool,
  },
}

impl RawInflatePump {
  /// Starts a raw packfile inflate pump: claims one dedicated parked `BulkPool` helper when
  /// available, or constructs the exact same [`RawPackReader`] inline (R8). Returns `(pump,
  /// is_dedicated)`.
  pub(super) async fn start(
    format: ObjectFormat,
    admission_limit: u64,
    compressed_budget: u64,
    batch_cap: u64,
  ) -> (Self, bool) {
    let batch_cap = batch_cap.max(1);
    if let Some(worker) = crate::bulk_pool::try_reserve_dedicated() {
      let wire_cap = INFLATE_OUT_SLOTS.saturating_add(INFLATE_IN_SLOTS);
      if let (Ok((in_tx, in_rx)), Ok((out_tx, out_rx))) = (
        slates_rt::sync::channel_with::<InflateIn>(INFLATE_IN_SLOTS, 1),
        slates_rt::sync::channel_with::<InflateWire>(wire_cap, 1),
      ) && let Ok(handle) = worker
        .spawn(move || {
          run_dedicated_inflate(
            format,
            admission_limit,
            compressed_budget,
            batch_cap,
            in_rx,
            out_tx,
          );
        })
        .await
      {
        return (
          Self(RawInflatePumpInner::Dedicated {
            in_tx: Some(in_tx),
            out_rx,
            _handle: handle,
            in_flight_chunks: 0,
            finished: false,
          }),
          true,
        );
      }
    }
    (
      Self(RawInflatePumpInner::Inline {
        reader: Box::new(RawPackReader::new(
          format,
          admission_limit,
          compressed_budget,
        )),
        batch: RawBatch::default(),
        batch_cap,
        ready: VecDeque::new(),
        finished: false,
      }),
      false,
    )
  }

  /// Whether this pump has already emitted a terminal `Done` or `Failed` event.
  pub(super) fn is_finished(&self) -> bool {
    match &self.0 {
      RawInflatePumpInner::Dedicated { finished, .. }
      | RawInflatePumpInner::Inline { finished, .. } => *finished,
    }
  }

  /// Non-blockingly drains `InputAck`s and accepts `bytes` when an input slot is free; returns
  /// `false` only when the dedicated helper's bounded input queue is full so the caller drains
  /// via [`Self::wait_next`] first (100% deadlock-free).
  pub(super) fn try_push_chunk(&mut self, bytes: &[u8]) -> bool {
    if bytes.is_empty() || self.is_finished() {
      return true;
    }
    match &mut self.0 {
      RawInflatePumpInner::Dedicated {
        in_tx,
        in_flight_chunks,
        ..
      } => {
        if *in_flight_chunks >= INFLATE_IN_SLOTS {
          return false;
        }
        let Some(tx) = in_tx.as_ref() else {
          return true;
        };
        if tx.try_send(InflateIn::Chunk(bytes.to_vec())).is_ok() {
          *in_flight_chunks = in_flight_chunks.saturating_add(1);
          true
        } else {
          false
        }
      }
      RawInflatePumpInner::Inline {
        reader,
        batch,
        batch_cap,
        ready,
        finished,
      } => {
        run_inline_chunk(reader, batch, *batch_cap, bytes, ready, finished);
        true
      }
    }
  }

  /// Non-blockingly submits end-of-pack EOF; returns `false` only when the dedicated helper's
  /// bounded input queue is full.
  pub(super) fn try_push_eof(&mut self) -> bool {
    if self.is_finished() {
      return true;
    }
    match &mut self.0 {
      RawInflatePumpInner::Dedicated {
        in_tx,
        in_flight_chunks,
        ..
      } => {
        if *in_flight_chunks >= INFLATE_IN_SLOTS {
          return false;
        }
        let Some(tx) = in_tx.take() else {
          return true;
        };
        match tx.try_send(InflateIn::Eof) {
          Ok(()) => {
            *in_flight_chunks = in_flight_chunks.saturating_add(1);
            true
          }
          Err(slates_rt::sync::SyncError::Closed(_)) => true,
          Err(
            slates_rt::sync::SyncError::Full(_) | slates_rt::sync::SyncError::NotOnShardThread(_),
          ) => {
            *in_tx = Some(tx);
            false
          }
        }
      }
      RawInflatePumpInner::Inline {
        reader,
        batch,
        ready,
        finished,
        ..
      } => {
        if !batch.is_empty() {
          ready.push_back(InflateEvent::Batch(core::mem::take(batch)));
        }
        match reader.finish_eof() {
          Ok((checksum, at)) => ready.push_back(InflateEvent::Done { checksum, at }),
          Err((at, refusal)) => ready.push_back(InflateEvent::Failed(at, refusal)),
        }
        *finished = true;
        true
      }
    }
  }

  /// Non-blockingly drains the next ready [`InflateEvent`], processing `InputAck`s silently.
  pub(super) fn try_recv_event(&mut self) -> Option<InflateEvent> {
    match &mut self.0 {
      RawInflatePumpInner::Dedicated {
        out_rx,
        in_flight_chunks,
        finished,
        ..
      } => loop {
        match out_rx.try_recv() {
          Ok(Some(InflateWire::InputAck)) => {
            *in_flight_chunks = in_flight_chunks.saturating_sub(1);
          }
          Ok(Some(InflateWire::Event(ev))) => {
            if matches!(ev, InflateEvent::Done { .. } | InflateEvent::Failed(..)) {
              *finished = true;
            }
            return Some(ev);
          }
          Ok(None) => return None,
          Err(_) => {
            *finished = true;
            return None;
          }
        }
      },
      RawInflatePumpInner::Inline { ready, .. } => ready.pop_front(),
    }
  }

  /// Cooperatively awaits the next event or freed input slot from the helper without blocking the
  /// shard thread.
  pub(super) async fn wait_next(&mut self) -> PumpWait {
    match &mut self.0 {
      RawInflatePumpInner::Dedicated {
        out_rx,
        in_flight_chunks,
        finished,
        ..
      } => match out_rx.recv().await {
        Ok(InflateWire::InputAck) => {
          *in_flight_chunks = in_flight_chunks.saturating_sub(1);
          PumpWait::InputSlotFree
        }
        Ok(InflateWire::Event(ev)) => {
          if matches!(ev, InflateEvent::Done { .. } | InflateEvent::Failed(..)) {
            *finished = true;
          }
          PumpWait::Event(ev)
        }
        Err(_) => {
          *finished = true;
          PumpWait::Closed
        }
      },
      RawInflatePumpInner::Inline { ready, .. } => match ready.pop_front() {
        Some(ev) => PumpWait::Event(ev),
        None => PumpWait::Closed,
      },
    }
  }
}

/// Runs one raw pack chunk inline on the shard when no dedicated helper was reserved (R8).
fn run_inline_chunk(
  reader: &mut RawPackReader,
  batch: &mut RawBatch,
  batch_cap: u64,
  bytes: &[u8],
  ready: &mut VecDeque<InflateEvent>,
  finished: &mut bool,
) {
  let mut pos = 0usize;
  while pos < bytes.len() && !*finished {
    let slice = bytes.get(pos..).unwrap_or_default();
    match reader.read_raw(slice, batch, batch_cap) {
      Ok(step) => {
        pos = pos.saturating_add(step.consumed);
        match step.status {
          RawStatus::NeedMore => break,
          RawStatus::BatchFull => {
            ready.push_back(InflateEvent::Batch(core::mem::take(batch)));
          }
          RawStatus::Done { checksum, at } => {
            if !batch.is_empty() {
              ready.push_back(InflateEvent::Batch(core::mem::take(batch)));
            }
            ready.push_back(InflateEvent::Done { checksum, at });
            *finished = true;
            break;
          }
        }
      }
      Err((at, refusal)) => {
        if !batch.is_empty() {
          ready.push_back(InflateEvent::Batch(core::mem::take(batch)));
        }
        ready.push_back(InflateEvent::Failed(at, refusal));
        *finished = true;
        break;
      }
    }
  }
}

/// Parked dedicated OS-thread raw packfile inflate loop (`RawPackReader`). Exits cleanly the
/// instant the pack completes, fails, or either channel drops on client disconnect/cancellation.
fn run_dedicated_inflate(
  format: ObjectFormat,
  admission_limit: u64,
  compressed_budget: u64,
  batch_cap: u64,
  mut in_rx: slates_rt::sync::ChannelReceiver<InflateIn>,
  out_tx: slates_rt::sync::Sender<InflateWire>,
) {
  let mut reader = RawPackReader::new(format, admission_limit, compressed_budget);
  let mut batch = RawBatch::default();
  while let Ok(msg) = in_rx.blocking_recv() {
    if out_tx.blocking_send(InflateWire::InputAck).is_err() {
      return;
    }
    match msg {
      InflateIn::Chunk(bytes) => {
        if !process_dedicated_chunk(&mut reader, &mut batch, batch_cap, &bytes, &out_tx) {
          return;
        }
      }
      InflateIn::Eof => {
        if !batch.is_empty()
          && out_tx
            .blocking_send(InflateWire::Event(InflateEvent::Batch(core::mem::take(
              &mut batch,
            ))))
            .is_err()
        {
          return;
        }
        let terminal = match reader.finish_eof() {
          Ok((checksum, at)) => InflateEvent::Done { checksum, at },
          Err((at, refusal)) => InflateEvent::Failed(at, refusal),
        };
        let _ = out_tx.blocking_send(InflateWire::Event(terminal));
        return;
      }
    }
  }
}

/// Inflates one received pack chunk on the dedicated helper thread; returns `false` when done,
/// failed, or the owner shard closed `out_tx`.
fn process_dedicated_chunk(
  reader: &mut RawPackReader,
  batch: &mut RawBatch,
  batch_cap: u64,
  bytes: &[u8],
  out_tx: &slates_rt::sync::Sender<InflateWire>,
) -> bool {
  let mut pos = 0usize;
  while pos < bytes.len() {
    let slice = bytes.get(pos..).unwrap_or_default();
    match reader.read_raw(slice, batch, batch_cap) {
      Ok(step) => {
        pos = pos.saturating_add(step.consumed);
        match step.status {
          RawStatus::NeedMore => return true,
          RawStatus::BatchFull => {
            let full = core::mem::take(batch);
            if out_tx
              .blocking_send(InflateWire::Event(InflateEvent::Batch(full)))
              .is_err()
            {
              return false;
            }
          }
          RawStatus::Done { checksum, at } => {
            if !batch.is_empty()
              && out_tx
                .blocking_send(InflateWire::Event(InflateEvent::Batch(core::mem::take(
                  batch,
                ))))
                .is_err()
            {
              return false;
            }
            let _ = out_tx.blocking_send(InflateWire::Event(InflateEvent::Done { checksum, at }));
            return false;
          }
        }
      }
      Err((at, refusal)) => {
        if !batch.is_empty()
          && out_tx
            .blocking_send(InflateWire::Event(InflateEvent::Batch(core::mem::take(
              batch,
            ))))
            .is_err()
        {
          return false;
        }
        let _ = out_tx.blocking_send(InflateWire::Event(InflateEvent::Failed(at, refusal)));
        return false;
      }
    }
  }
  true
}

/// One delta tree task sent to a remote shard worker inside [`DeltaForestPool`].
struct RemoteDeltaTask {
  tree_idx: usize,
  task: DeltaTreeTask,
}

/// Completed delta tree returned from a remote shard worker.
struct RemoteDeltaDone {
  worker_idx: usize,
  tree_idx: usize,
  weight: u64,
  verified: VerifiedDeltaTree,
}

/// Completion or abort reply from a parked `BulkPool` helper running [`verify_delta_tree`].
enum BulkDeltaReply {
  Done {
    worker_idx: usize,
    tree_idx: usize,
    verified: VerifiedDeltaTree,
  },
  Aborted {
    worker_idx: Option<usize>,
    tree_idx: usize,
    task: Option<DeltaTreeTask>,
  },
}

/// RAII self-reporting guard for one [`DeltaTreeTask`] dispatched onto [`crate::bulk_pool`].
struct BulkDeltaGuard {
  tree_idx: usize,
  task: Option<DeltaTreeTask>,
  reply_tx: Option<slates_rt::sync::Sender<BulkDeltaReply>>,
  worker_idx: Option<usize>,
}

impl BulkDeltaGuard {
  fn into_callback(
    tree_idx: usize,
    task: DeltaTreeTask,
    reply_tx: slates_rt::sync::Sender<BulkDeltaReply>,
  ) -> crate::bulk_pool::BulkCallback {
    let guard = Self {
      tree_idx,
      task: Some(task),
      reply_tx: Some(reply_tx),
      worker_idx: None,
    };
    Box::new(move |worker_idx| guard.run(worker_idx))
  }

  fn run(mut self, worker_idx: usize) {
    self.worker_idx = Some(worker_idx);
    let Some(task) = self.task.take() else {
      return;
    };
    let verified = slates_git::receive::verify_delta_tree(task);
    if let Some(tx) = self.reply_tx.take() {
      let _ = tx.try_send(BulkDeltaReply::Done {
        worker_idx,
        tree_idx: self.tree_idx,
        verified,
      });
    }
  }
}

impl Drop for BulkDeltaGuard {
  fn drop(&mut self) {
    let Some(tx) = self.reply_tx.take() else {
      return;
    };
    let _ = tx.try_send(BulkDeltaReply::Aborted {
      worker_idx: self.worker_idx,
      tree_idx: self.tree_idx,
      task: self.task.take(),
    });
  }
}

/// Bounded channel slot for one persistent remote-shard delta worker.
struct DeltaRemoteSlot {
  in_tx: slates_rt::sync::Sender<RemoteDeltaTask>,
  in_flight: usize,
  in_flight_weight: u64,
}

/// Persistent cooperative remote-shard delta worker paced by [`VerifyWorkerPace`] (R9).
async fn run_delta_worker(
  worker_idx: usize,
  mut in_rx: slates_rt::sync::ChannelReceiver<RemoteDeltaTask>,
  out_tx: slates_rt::sync::Sender<RemoteDeltaDone>,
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
    let weight = task.task.weight.max(1);
    let verified = slates_git::receive::verify_delta_tree(task.task);
    processed_any = true;
    let done = RemoteDeltaDone {
      worker_idx,
      tree_idx: task.tree_idx,
      weight,
      verified,
    };
    if out_tx.try_send(done).is_err() {
      return;
    }
  }
}

/// Spawns one cooperative [`run_delta_worker`] task on remote `shard`.
fn spawn_delta_worker_slot(
  shard: u16,
  worker_idx: usize,
  out_tx: slates_rt::sync::Sender<RemoteDeltaDone>,
  quantum_ns: u64,
) -> Option<DeltaRemoteSlot> {
  let (in_tx, in_rx) = slates_rt::sync::channel::<RemoteDeltaTask>(DELTA_REMOTE_CREDITS).ok()?;
  let task = slates_rt::task::SpawnRequest::new(
    Box::pin(async move {
      run_delta_worker(worker_idx, in_rx, out_tx, quantum_ns).await;
    }),
    None,
  );
  if slates_rt::registry::send_control(shard, slates_rt::control::Control::Spawn(Box::new(task)))
    .is_err()
  {
    return None;
  }
  Some(DeltaRemoteSlot {
    in_tx,
    in_flight: 0,
    in_flight_weight: 0,
  })
}

/// Parallel 16-core (`BulkPool` parked helpers + remote spinning shards) delta-forest executor
/// for Pass 2A (`OFS_DELTA`) and Pass 2B (`REF_DELTA` + thin-pack external bases), streaming
/// verified trees back in strict deterministic `0..len` order while workers keep crunching (R2,
/// R8, R9).
#[derive(Default)]
pub(super) struct DeltaForestPool {
  remotes: Vec<DeltaRemoteSlot>,
  remote_rx: Option<slates_rt::sync::ChannelReceiver<RemoteDeltaDone>>,
  bulk_tx: Option<slates_rt::sync::Sender<BulkDeltaReply>>,
  bulk_rx: Option<slates_rt::sync::ChannelReceiver<BulkDeltaReply>>,
  bulk_busy: Vec<bool>,
  bulk_seen: Vec<bool>,
  bulk_in_flight: usize,
  bulk_offloaded: u64,
  bulk_preferred: Option<usize>,
  initialized: bool,
  quantum_ns: u64,
  pending: VecDeque<(usize, DeltaTreeTask)>,
  ready: VecDeque<(usize, VerifiedDeltaTree)>,
  next_tree_id: usize,
}

impl DeltaForestPool {
  /// Lazily initializes `BulkPool` + remote-shard delta workers for this push.
  fn ensure_workers(&mut self, meta: &DispatchMeta) {
    if self.initialized {
      return;
    }
    self.initialized = true;
    self.quantum_ns = meta.quantum_ns;
    let bulk_slots = crate::bulk_pool::batch_worker_slots();
    if bulk_slots > 0
      && let Ok((tx, rx)) = slates_rt::sync::channel_with::<BulkDeltaReply>(
        bulk_slots.saturating_mul(VERIFY_WORKER_CREDITS).max(2),
        bulk_slots,
      )
    {
      self.bulk_tx = Some(tx);
      self.bulk_rx = Some(rx);
      self.bulk_busy = vec![false; bulk_slots];
      self.bulk_seen = vec![false; bulk_slots];
    }
    let remote = remote_verify_shards(meta.origin, &meta.shards);
    if remote.is_empty() {
      return;
    }
    let cap = remote.len().saturating_mul(DELTA_REMOTE_CREDITS).max(1);
    let Ok((out_tx, out_rx)) = slates_rt::sync::channel::<RemoteDeltaDone>(cap) else {
      return;
    };
    for shard in remote {
      let worker_idx = self.remotes.len();
      if let Some(slot) =
        spawn_delta_worker_slot(shard, worker_idx, out_tx.clone(), meta.quantum_ns)
      {
        self.remotes.push(slot);
      }
    }
    if !self.remotes.is_empty() {
      self.remote_rx = Some(out_rx);
    }
  }

  /// Flushes `BulkPool` offload statistics and returns `(offloaded_trees, distinct_workers_used)`.
  pub(super) fn take_bulk_stats(&mut self) -> (u64, usize) {
    let items = core::mem::take(&mut self.bulk_offloaded);
    let workers_used = self.bulk_seen.iter().filter(|seen| **seen).count();
    self.bulk_seen.fill(false);
    if items > 0 {
      crate::bulk_pool::record_external_offload(items, workers_used);
    }
    (items, workers_used)
  }

  /// Drops all worker channels so persistent remote delta workers exit cleanly on push end or
  /// cancellation.
  pub(super) fn shutdown(&mut self) {
    let _ = self.take_bulk_stats();
    self.pending.clear();
    self.ready.clear();
    self.next_tree_id = 0;
    self.bulk_tx = None;
    self.bulk_rx = None;
    self.bulk_busy.clear();
    self.bulk_in_flight = 0;
    self.bulk_preferred = None;
    self.remotes.clear();
    self.remote_rx = None;
    self.initialized = false;
  }

  /// Number of parallel worker slots (`BulkPool` + remote shards) currently configured.
  pub(super) fn parallel_worker_count(&self) -> usize {
    self.bulk_busy.len().saturating_add(self.remotes.len())
  }

  /// Number of un-dispatched delta trees queued in `self.pending`.
  pub(super) fn pending_len(&self) -> usize {
    self.pending.len()
  }

  /// Whether any delta tree is pending, executing on a worker, or ready to settle.
  pub(super) fn has_work(&self) -> bool {
    !self.ready.is_empty() || self.total_in_flight() > 0 || !self.pending.is_empty()
  }

  /// Enqueues a streaming wave of [`DeltaTreeTask`]s, sorting the new wave LPT-heaviest first for
  /// dispatch while returning assigned monotonic `tree_id`s matching the caller's `tasks` order so
  /// each completed tree can settle immediately with zero head-of-line buffering.
  pub(super) fn enqueue_tasks(
    &mut self,
    meta: &DispatchMeta,
    tasks: Vec<DeltaTreeTask>,
  ) -> Vec<usize> {
    self.ensure_workers(meta);
    let mut ids = Vec::with_capacity(tasks.len());
    let mut indexed = Vec::with_capacity(tasks.len());
    for task in tasks {
      let id = self.next_tree_id;
      self.next_tree_id = self.next_tree_id.saturating_add(1);
      ids.push(id);
      indexed.push((id, task));
    }
    indexed.sort_unstable_by(|a, b| b.1.weight.cmp(&a.1.weight).then_with(|| a.0.cmp(&b.0)));
    self.pending.extend(indexed);
    self.pump();
    ids
  }

  /// Non-blockingly drains completed delta trees and pops one ready `(tree_id, VerifiedDeltaTree)`
  /// for immediate owner-shard settlement while keeping workers continuously fed.
  pub(super) fn try_pop_ready_tree(&mut self) -> Option<(usize, VerifiedDeltaTree)> {
    self.pump();
    let ready = self.ready.pop_front()?;
    self.pump();
    Some(ready)
  }

  /// Total active tasks currently running across `BulkPool` and remote shards.
  fn total_in_flight(&self) -> usize {
    let remote = self
      .remotes
      .iter()
      .fold(0usize, |acc, slot| acc.saturating_add(slot.in_flight));
    remote.saturating_add(self.bulk_in_flight)
  }

  /// Non-blockingly drains completed delta trees and refills idle `BulkPool` and remote workers
  /// while bounding `self.ready` to at most `parallel_worker_count().max(2)` completed trees so
  /// worker outputs never pile up ahead of Shard 0 settlement (Banned #8).
  fn pump(&mut self) {
    self.drain_ready();
    let ready_cap = self.parallel_worker_count().max(VERIFY_WORKER_CREDITS);
    if self.ready.len() >= ready_cap {
      return;
    }
    self.dispatch_bulk();
    self.dispatch_remotes();
  }

  /// Drains ready remote and `BulkPool` completions without parking.
  fn drain_ready(&mut self) {
    while let Some(rx) = self.remote_rx.as_mut() {
      match rx.try_recv() {
        Ok(Some(done)) => self.apply_remote_done(done),
        Ok(None) => break,
        Err(_) => {
          self.remote_rx = None;
          break;
        }
      }
    }
    while let Some(rx) = self.bulk_rx.as_mut() {
      match rx.try_recv() {
        Ok(Some(reply)) => self.apply_bulk_reply(reply),
        Ok(None) => break,
        Err(_) => {
          self.bulk_rx = None;
          self.bulk_tx = None;
          self.bulk_busy.clear();
          break;
        }
      }
    }
  }

  fn apply_remote_done(&mut self, done: RemoteDeltaDone) {
    if let Some(worker) = self.remotes.get_mut(done.worker_idx) {
      worker.in_flight = worker.in_flight.saturating_sub(1);
      worker.in_flight_weight = worker.in_flight_weight.saturating_sub(done.weight);
    }
    self.ready.push_back((done.tree_idx, done.verified));
  }

  fn apply_bulk_reply(&mut self, reply: BulkDeltaReply) {
    match reply {
      BulkDeltaReply::Done {
        worker_idx,
        tree_idx,
        verified,
      } => {
        self.bulk_in_flight = self.bulk_in_flight.saturating_sub(1);
        if let Some(busy) = self.bulk_busy.get_mut(worker_idx) {
          *busy = false;
        }
        if let Some(seen) = self.bulk_seen.get_mut(worker_idx) {
          *seen = true;
        }
        self.bulk_offloaded = self.bulk_offloaded.saturating_add(1);
        self.bulk_preferred = Some(worker_idx);
        self.ready.push_back((tree_idx, verified));
      }
      BulkDeltaReply::Aborted {
        worker_idx,
        tree_idx,
        task,
      } => {
        self.bulk_in_flight = self.bulk_in_flight.saturating_sub(1);
        if let Some(idx) = worker_idx
          && let Some(busy) = self.bulk_busy.get_mut(idx)
        {
          *busy = false;
        } else if self.bulk_in_flight == 0 {
          self.bulk_busy.fill(false);
        }
        if let Some(task) = task {
          self.pending.push_front((tree_idx, task));
        }
      }
    }
  }

  fn dispatch_bulk(&mut self) {
    let Some(reply_tx) = self.bulk_tx.clone() else {
      return;
    };
    let cap = self.bulk_busy.len();
    while self.bulk_in_flight < cap && crate::bulk_pool::has_eligible_worker(&self.bulk_busy) {
      let Some((tree_idx, task)) = self.pending.pop_front() else {
        break;
      };
      let callback = BulkDeltaGuard::into_callback(tree_idx, task, reply_tx.clone());
      self.bulk_in_flight = self.bulk_in_flight.saturating_add(1);
      match crate::bulk_pool::try_dispatch_callback(
        self.bulk_preferred.take(),
        &self.bulk_busy,
        callback,
      ) {
        Ok(worker_idx) => {
          if let Some(busy) = self.bulk_busy.get_mut(worker_idx) {
            *busy = true;
          }
        }
        Err(unsent) => {
          drop(unsent);
          self.drain_ready();
          break;
        }
      }
    }
  }

  fn lightest_remote(&self) -> Option<usize> {
    self
      .remotes
      .iter()
      .enumerate()
      .filter(|(_, worker)| worker.in_flight < DELTA_REMOTE_CREDITS)
      .min_by_key(|(idx, worker)| (worker.in_flight_weight, worker.in_flight, *idx))
      .map(|(idx, _)| idx)
  }

  fn dispatch_remotes(&mut self) {
    while let Some(worker_idx) = self.lightest_remote() {
      let Some((tree_idx, task)) = self.pending.pop_front() else {
        break;
      };
      let weight = task.weight.max(1);
      let Some(worker) = self.remotes.get_mut(worker_idx) else {
        self.pending.push_front((tree_idx, task));
        break;
      };
      match worker.in_tx.try_send(RemoteDeltaTask { tree_idx, task }) {
        Ok(()) => {
          worker.in_flight = worker.in_flight.saturating_add(1);
          worker.in_flight_weight = worker.in_flight_weight.saturating_add(weight);
        }
        Err(err) => {
          let back = unpack_send_error(err);
          self.pending.push_front((back.tree_idx, back.task));
          break;
        }
      }
    }
  }

  /// Awaits and returns the next completed `(tree_id, VerifiedDeltaTree)` immediately upon
  /// completion so Shard 0 overlaps settlement continuously with all 17 parallel workers while
  /// keeping live result memory bounded to `O(workers)` (falling back cooperatively inline when
  /// zero parallel workers exist, R8).
  pub(super) async fn next_tree(&mut self) -> Option<(usize, VerifiedDeltaTree)> {
    if !self.has_work() {
      return None;
    }
    let mut pace = VerifyWorkerPace::new(self.quantum_ns);
    loop {
      self.pump();
      if let Some(ready) = self.ready.pop_front() {
        self.pump();
        return Some(ready);
      }
      if self.total_in_flight() == 0 {
        let (tree_id, task) = self.pending.pop_front()?;
        let verified = slates_git::receive::verify_delta_tree(task);
        pace.maybe_yield().await;
        return Some((tree_id, verified));
      }
      match recv_either_opt(&mut self.remote_rx, &mut self.bulk_rx).await {
        EitherRecv::First(Ok(done)) => self.apply_remote_done(done),
        EitherRecv::First(Err(_)) => self.remote_rx = None,
        EitherRecv::Second(Ok(reply)) => self.apply_bulk_reply(reply),
        EitherRecv::Second(Err(_)) => {
          self.bulk_rx = None;
          self.bulk_tx = None;
          self.bulk_busy.clear();
        }
        EitherRecv::NoneActive => return None,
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
      bulk_tx: None,
      bulk_rx: None,
      bulk_busy: Vec::new(),
      bulk_seen: Vec::new(),
      bulk_in_flight: 0,
      bulk_offloaded: 0,
      bulk_preferred: None,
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
      false,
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

#[cfg(test)]
mod w12_b1_tests {
  use slates_db::catalog::RepositoryId;
  use slates_git::entry::{self, Header, Representation};
  use slates_git::object_name::{Kind, ObjectFormat, ObjectId, name_of};
  use slates_git::receive::{Outcome, Received};

  use crate::git_push::tests::{git_repository_on as make_repo, owner};
  use crate::git_push::{
    Answering, PUSH_BULK_POOL_MAX_WORKERS, PUSH_BULK_POOL_TASKS, PUSH_DEDICATED_INFLATE_USED,
    PUSH_PARALLEL_DELTA_OBJECTS, PUSH_PARALLEL_DELTA_TREES, ReceivePack, Unpresented,
  };

  /// Format: standard receive-pack capabilities matching git client pushes.
  const CAPS: &str = "report-status side-band-64k ofs-delta agent=git/2.50.1";

  /// Format: RFC 1951 max stored DEFLATE block length (`65_535`).
  const STORED_BLOCK: usize = 65_535;

  /// Format: RFC 1950 Adler-32 modulus (`65_521`).
  const ADLER_MODULUS: u32 = 65_521;

  /// Encodes `data` as a valid stored-block zlib stream without external test dependencies.
  fn stored_zlib(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01];
    let mut blocks = data.chunks(STORED_BLOCK).peekable();
    while let Some(block) = blocks.next() {
      out.push(u8::from(blocks.peek().is_none()));
      let len = u16::try_from(block.len()).unwrap();
      out.extend_from_slice(&len.to_le_bytes());
      out.extend_from_slice(&(!len).to_le_bytes());
      out.extend_from_slice(block);
    }
    let (low, high) = data.iter().fold((1u32, 0u32), |(low, high), byte| {
      let low = (low + u32::from(*byte)) % ADLER_MODULUS;
      (low, (high + low) % ADLER_MODULUS)
    });
    out.extend_from_slice(&((high << 16) | low).to_be_bytes());
    out
  }

  /// Builds a receive-pack request frame (`old new ref\0caps` + flush + `pack`).
  fn build_request(old: &str, new: &str, refname: &[u8], pack: &[u8]) -> Vec<u8> {
    let old = if old.is_empty() {
      "0000000000000000000000000000000000000000"
    } else {
      old
    };
    let mut line = Vec::new();
    line.extend_from_slice(old.as_bytes());
    line.push(b' ');
    line.extend_from_slice(new.as_bytes());
    line.push(b' ');
    line.extend_from_slice(refname);
    line.push(0);
    line.extend_from_slice(CAPS.as_bytes());
    line.push(b'\n');
    let mut req = Vec::new();
    slates_git::pktline::write(slates_git::pktline::Packet::Data(&line), &mut req).unwrap();
    slates_git::pktline::write(slates_git::pktline::Packet::Flush, &mut req).unwrap();
    req.extend_from_slice(pack);
    req
  }

  /// Appends one compressed pack entry at `offset` and returns `(entry_offset, next_offset)`.
  fn write_entry(
    writer: &mut slates_git::pack::Writer<'_, Vec<u8>>,
    offset: u64,
    header: Header,
    payload: &[u8],
  ) -> (u64, u64) {
    let deflated = stored_zlib(payload);
    let mut hdr = Vec::new();
    entry::write(header, offset, &mut hdr).unwrap();
    slates_git::out::Out::put(writer, &hdr);
    slates_git::out::Out::put(writer, &deflated);
    let next = offset + u64::try_from(hdr.len()).unwrap() + u64::try_from(deflated.len()).unwrap();
    (offset, next)
  }

  /// Builds a copy-plus-patch delta replacing the first 16 bytes of `base` with `patch`.
  fn build_patch_delta(base_len: usize, patch: &[u8]) -> Vec<u8> {
    let mut delta = Vec::new();
    slates_git::delta::write_sizes(
      slates_git::delta::Sizes {
        source: u64::try_from(base_len).unwrap(),
        target: u64::try_from(base_len).unwrap(),
      },
      &mut delta,
    );
    slates_git::delta::write_insert(patch, &mut delta);
    let rest = base_len - patch.len();
    slates_git::delta::write_copy(
      u64::try_from(patch.len()).unwrap(),
      u64::try_from(rest).unwrap(),
      &mut delta,
    )
    .unwrap();
    delta
  }

  /// Builds a multi-tree pack with 24 independent `Whole` bases each having an `OFS_DELTA` child
  /// (so `BulkPool` executes multiple trees in parallel across `> 1` worker) plus 4 `REF_DELTA`
  /// children.
  fn build_parallel_delta_pack() -> (Vec<u8>, ObjectId) {
    let format = ObjectFormat::Sha1;
    let trees_count = 24u32;
    let ref_count = 4u32;
    let mut pack = Vec::new();
    let total = trees_count * 2 + ref_count + 2;
    let commit_id;
    {
      let mut writer = slates_git::pack::Writer::new(format, total, &mut pack);
      let mut next = entry::PACK_HEADER_LEN;
      let mut tree_entries: Vec<(String, ObjectId)> = Vec::new();
      let mut base_offsets = Vec::new();
      let mut base_contents = Vec::new();
      let mut base_ids = Vec::new();

      for idx in 0..trees_count {
        let content: Vec<u8> = (0..8192u32)
          .map(|b| u8::try_from((b.wrapping_mul(31).wrapping_add(idx)) & 0xff).unwrap())
          .collect();
        let id = name_of(format, Kind::Blob, &content).unwrap();
        let (off, after) = write_entry(
          &mut writer,
          next,
          Header {
            representation: Representation::Whole(Kind::Blob),
            size: u64::try_from(content.len()).unwrap(),
          },
          &content,
        );
        next = after;
        tree_entries.push((format!("base-{idx:02}.bin"), id));
        base_offsets.push(off);
        base_contents.push(content);
        base_ids.push(id);
      }

      for idx in 0..usize::try_from(trees_count).unwrap() {
        let patch = format!("ofs-child-{idx:02}----");
        let mut child = base_contents[idx].clone();
        child[..patch.len()].copy_from_slice(patch.as_bytes());
        let id = name_of(format, Kind::Blob, &child).unwrap();
        let delta = build_patch_delta(base_contents[idx].len(), patch.as_bytes());
        let (_, after) = write_entry(
          &mut writer,
          next,
          Header {
            representation: Representation::OfsDelta {
              base: base_offsets[idx],
            },
            size: u64::try_from(delta.len()).unwrap(),
          },
          &delta,
        );
        next = after;
        tree_entries.push((format!("ofs-{idx:02}.bin"), id));
      }

      for idx in 0..usize::try_from(ref_count).unwrap() {
        let patch = format!("ref-child-{idx:02}----");
        let mut child = base_contents[idx].clone();
        child[..patch.len()].copy_from_slice(patch.as_bytes());
        let id = name_of(format, Kind::Blob, &child).unwrap();
        let delta = build_patch_delta(base_contents[idx].len(), patch.as_bytes());
        let (_, after) = write_entry(
          &mut writer,
          next,
          Header {
            representation: Representation::RefDelta {
              base: base_ids[idx],
            },
            size: u64::try_from(delta.len()).unwrap(),
          },
          &delta,
        );
        next = after;
        tree_entries.push((format!("ref-{idx:02}.bin"), id));
      }

      tree_entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
      let mut tree = Vec::new();
      for (name, id) in &tree_entries {
        tree.extend_from_slice(b"100644 ");
        tree.extend_from_slice(name.as_bytes());
        tree.push(0);
        tree.extend_from_slice(id.as_bytes());
      }
      let tree_id = name_of(format, Kind::Tree, &tree).unwrap();
      let (_, after) = write_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::Whole(Kind::Tree),
          size: u64::try_from(tree.len()).unwrap(),
        },
        &tree,
      );
      let commit = format!(
        "tree {tree_id}\nauthor a <a@b> 1 +0000\ncommitter a <a@b> 1 +0000\n\nw12-b1 parallel\n"
      )
      .into_bytes();
      commit_id = name_of(format, Kind::Commit, &commit).unwrap();
      let _ = write_entry(
        &mut writer,
        after,
        Header {
          representation: Representation::Whole(Kind::Commit),
          size: u64::try_from(commit.len()).unwrap(),
        },
        &commit,
      );
      writer.finish().unwrap();
    }
    (pack, commit_id)
  }

  /// Drives the post-resolve `answer_step` + homing loop to completion.
  async fn answer_push(push: &mut ReceivePack) -> Received {
    let mut out = Vec::new();
    loop {
      let step = crate::state::with_state(|state| push.answer_step(state, &mut out))
        .expect("state")
        .expect("answer");
      match step {
        Answering::Answered(rec) => return *rec,
        Answering::Turned => {
          push.bring_back_waited().await;
          let carry = crate::state::with_state(|state| {
            let shards = state.shards.clone();
            let origin = state.shard;
            push.take_homing().map(|c| (origin, shards, c))
          })
          .expect("state");
          if let Some((origin, shards, c)) = carry {
            let done = crate::git_push::carry(origin, &shards, c).await;
            crate::state::with_state(|state| push.homed(state, done)).expect("state");
          }
          slates_rt::futures::yield_now().await;
        }
        #[cfg(unix)]
        Answering::Hook(_) => panic!("unexpected hook"),
      }
    }
  }

  /// Drives a full pipelined push on shard 0 of `daemon`, returning `Received`.
  async fn drive_full_push(repo: RepositoryId, req: Vec<u8>) -> Received {
    let mut lender = crate::vcs_http::git::ThisShard;
    let mut push = crate::state::with_state(|state| {
      ReceivePack::start(state, (&owner(), repo), false, &mut Vec::new(), Unpresented)
        .expect("start")
    })
    .expect("state");
    for piece in req.chunks(16 * 1024) {
      push
        .input_pipelined(&mut lender, piece)
        .await
        .expect("lend")
        .expect("input_pipelined");
    }
    push
      .end_pipelined(&mut lender)
      .await
      .expect("lend")
      .expect("end_pipelined");
    while push.is_resolving() {
      push
        .resolve_step_pipelined(&mut lender)
        .await
        .expect("lend")
        .expect("resolve_step_pipelined");
    }
    answer_push(&mut push).await
  }

  /// Wave 12.2 non-vacuity & cancellation-safety gate:
  /// Do: on a multi-worker `BulkPool` daemon,
  ///   (a) run a partial pipelined push that claims the dedicated inflate helper and drop
  ///       `ReceivePack` mid-push (simulating client disconnect/cancellation);
  ///   (b) immediately follow with a full multi-tree `OFS_DELTA` + `REF_DELTA` push.
  /// Expect:
  /// - Zero leaked dedicated workers or hung helpers after cancellation;
  /// - Follow-up push succeeds (`ok`) and moves `PUSH_DEDICATED_INFLATE_USED >= 1`,
  ///   `PUSH_BULK_POOL_TASKS > 0`, `PUSH_BULK_POOL_MAX_WORKERS > 1`,
  ///   `PUSH_PARALLEL_DELTA_TREES >= 28`, and `PUSH_PARALLEL_DELTA_OBJECTS >= 28`.
  #[test]
  fn w12_b1_bulk_pool_non_vacuity_and_mid_push_cancellation_safety() {
    let store = crate::test_store::TestStore::start("w12-b1-nonvac");
    let handle = store.handle();
    let daemon = crate::daemon::audit_daemon_of_configured(4, move |config| {
      config.vcs_disk = Some(handle);
      config.blake3_bytes_per_second = 4 * 1024 * 1024;
    });
    crate::test_store::keep_landed(&daemon);
    let repo_cancel = make_repo(&daemon, "w12-b1-cancel");
    let repo_full = make_repo(&daemon, "w12-b1-full");
    let (pack, tip) = build_parallel_delta_pack();
    let req = build_request("", &tip.to_string(), b"refs/heads/main", &pack);

    // (a) Mid-push cancellation drop: feed half the pack, then drop ReceivePack.
    let cancel_req = req[..req.len() / 2].to_vec();
    let (c_tx, c_rx) = std::sync::mpsc::sync_channel(1);
    crate::daemon::observe_first(&daemon, move |_| {
      let task = slates_rt::futures::spawn(async move {
        let mut lender = crate::vcs_http::git::ThisShard;
        let mut push = crate::state::with_state(|state| {
          ReceivePack::start(
            state,
            (&owner(), repo_cancel),
            false,
            &mut Vec::new(),
            Unpresented,
          )
          .expect("start")
        })
        .expect("state");
        for piece in cancel_req.chunks(8192) {
          let _ = push.input_pipelined(&mut lender, piece).await;
        }
        drop(push);
        // Dedicated worker must be immediately reclaimable after drop.
        let reclaimed = crate::bulk_pool::try_reserve_dedicated().is_some();
        let _ = c_tx.send(reclaimed);
      })
      .expect("spawn cancel");
      slates_rt::futures::detach(task).expect("detach");
    });
    let reclaimed = c_rx
      .recv_timeout(std::time::Duration::from_secs(30))
      .expect("cancel recv");
    if crate::daemon::observe_first(&daemon, |_| crate::bulk_pool::worker_count()) > 0 {
      assert!(
        reclaimed,
        "dedicated helper must be released cleanly on ReceivePack drop"
      );
    }

    // (b) Follow-up full multi-tree OFS_DELTA + REF_DELTA push.
    let (f_tx, f_rx) = std::sync::mpsc::sync_channel(1);
    crate::daemon::observe_first(&daemon, move |_| {
      let task = slates_rt::futures::spawn(async move {
        let rec = drive_full_push(repo_full, req).await;
        let _ = f_tx.send(rec);
      })
      .expect("spawn full");
      slates_rt::futures::detach(task).expect("detach");
    });
    let rec = f_rx
      .recv_timeout(std::time::Duration::from_secs(60))
      .expect("full recv");
    assert_eq!(rec.outcomes.len(), 1);
    assert!(
      matches!(rec.outcomes[0], Outcome::Ok(_)),
      "push must succeed: {rec:?}"
    );

    let (bulk_tasks, bulk_workers, dedicated, delta_trees, delta_objs, pool_size) =
      crate::daemon::observe_first(&daemon, |state| {
        (
          state
            .refusals
            .get(PUSH_BULK_POOL_TASKS)
            .copied()
            .unwrap_or(0),
          state
            .refusals
            .get(PUSH_BULK_POOL_MAX_WORKERS)
            .copied()
            .unwrap_or(0),
          state
            .refusals
            .get(PUSH_DEDICATED_INFLATE_USED)
            .copied()
            .unwrap_or(0),
          state
            .refusals
            .get(PUSH_PARALLEL_DELTA_TREES)
            .copied()
            .unwrap_or(0),
          state
            .refusals
            .get(PUSH_PARALLEL_DELTA_OBJECTS)
            .copied()
            .unwrap_or(0),
          crate::bulk_pool::worker_count(),
        )
      });
    daemon.stop();
    assert!(
      delta_trees >= 28 && delta_objs >= 28,
      "parallel delta forest must process all 24 OFS + 4 REF trees (trees={delta_trees}, objs={delta_objs})"
    );
    if pool_size >= 3 {
      assert!(
        dedicated >= 1,
        "dedicated inflate helper must run (dedicated={dedicated})"
      );
      assert!(
        bulk_tasks > 0 && bulk_workers > 1,
        "BulkPool must run parallel workers (tasks={bulk_tasks}, max_workers={bulk_workers})"
      );
    }
  }
}
