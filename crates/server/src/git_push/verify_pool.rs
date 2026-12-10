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

/// Derived: per-worker delta-tree credit depth on remote shards (`2`: one executing plus one
/// queued successor so remote shards stay fed during Pass 2A/2B without monopolizing R9 shards; R3).
const DELTA_REMOTE_CREDITS: usize = 2;

/// Derived: one dedicated reply-channel slot per remote worker for its terminal `Aborted` signal
/// emitted on `Drop` so a full `Done` ring can never discard a worker abort notification (R3).
const REMOTE_ABORT_SLACK: usize = 1;

/// Derived: steady-state in-flight slice credits per remote worker shard (`2`: one executing plus
/// one queued successor so remote workers never park between adjacent slices; R3).
pub(super) const VERIFY_WORKER_CREDITS: usize = 2;

/// Derived: burst in-flight slice credits per remote worker shard (`8`, SplinterDB's target fanout
/// `engine-structure.md §4`), pre-loaded into each worker's bounded channel before owner-shard
/// unpack and settle steps so remote shards stay continuously saturated (R3).
pub(super) const VERIFY_WORKER_BURST_CREDITS: usize = 8;

/// Derived: maximum number of `pktline::MAX_DATA` input chunks queued in [`RawInflatePump`]'s
/// bounded input channel (`VERIFY_WORKER_BURST_CREDITS * VERIFY_WORKER_BURST_CREDITS = 64`),
/// bounding ring allocation to `<= 2 KiB` while permitting up to `4 MiB` of compressed chunks in
/// flight within `in_byte_budget` (R3, Banned #8).
const INFLATE_PUMP_MAX_IN_SLOTS: usize =
  VERIFY_WORKER_BURST_CREDITS.saturating_mul(VERIFY_WORKER_BURST_CREDITS);

/// Shape: extra output-credit slots beyond `out_cap` (`1` active batch held by Shard 0 plus `1`
/// batch newly pushed by `send_batch`), so `credit_cap = out_cap + 2 = out_slots + 3` holds every
/// un-drained credit Shard 0 can return between consecutive `drain_credits()` calls (R3).
const INFLATE_CREDIT_EXTRA_SLOTS: usize = 2;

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
  let slots =
    u64::try_from(workers.max(1).saturating_mul(VERIFY_WORKER_CREDITS)).unwrap_or(u64::MAX);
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
struct VerifyRemoteSlot {
  worker_idx: usize,
  in_tx: slates_rt::sync::Sender<GitVerifyTask>,
  in_flight: usize,
  in_flight_weight: u64,
  dead: bool,
}

/// Test-builder input for [`GitVerifyPool::from_test_parts`].
#[cfg(test)]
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

/// Reply sent from a persistent remote shard worker back to [`GitVerifyPool`].
enum RemoteVerifyReply {
  Done(GitVerifyDone),
  Aborted { worker_idx: usize },
}

/// RAII guard for [`run_verify_worker`]: constructed before `async move` so `Drop` emits
/// [`RemoteVerifyReply::Aborted`] on any abnormal exit — unpolled `Control::Spawn` drop
/// (`SlabFull`/`shutting_down`), `.await` cancellation, or unwind — while staying silent on clean
/// channel closure (`clean_exit == true`).
struct RemoteVerifyWorkerGuard {
  worker_idx: usize,
  out_tx: slates_rt::sync::Sender<RemoteVerifyReply>,
  clean_exit: bool,
}

impl Drop for RemoteVerifyWorkerGuard {
  fn drop(&mut self) {
    if !self.clean_exit {
      let _ = self.out_tx.try_send(RemoteVerifyReply::Aborted {
        worker_idx: self.worker_idx,
      });
    }
  }
}

/// Receiver wrapper unifying live [`RemoteVerifyReply`] channels with manual `GitVerifyDone`
/// channels constructed by `git_push::tests`.
enum VerifyOutRx {
  Live(slates_rt::sync::ChannelReceiver<RemoteVerifyReply>),
  #[cfg(test)]
  Test(slates_rt::sync::ChannelReceiver<GitVerifyDone>),
}

impl VerifyOutRx {
  fn try_recv(&mut self) -> Result<Option<RemoteVerifyReply>, slates_rt::sync::SyncError<()>> {
    match self {
      Self::Live(rx) => rx.try_recv(),
      #[cfg(test)]
      Self::Test(rx) => rx.try_recv().map(|opt| opt.map(RemoteVerifyReply::Done)),
    }
  }

  async fn recv(&mut self) -> Result<RemoteVerifyReply, slates_rt::sync::SyncError<()>> {
    match self {
      Self::Live(rx) => rx.recv().await,
      #[cfg(test)]
      Self::Test(rx) => rx.recv().await.map(RemoteVerifyReply::Done),
    }
  }
}

/// Persistent cooperative worker task running on one remote shard for the lifetime of a
/// [`GitVerifyPool`], draining tasks strictly in FIFO order while capping continuous un-yielded
/// burst work to [`verify_worker_ceiling_ns`] and setting `guard.clean_exit = true` only on clean
/// channel closure so any abnormal cancellation or unwind emits `Aborted`.
async fn run_verify_worker(
  mut guard: RemoteVerifyWorkerGuard,
  mut in_rx: slates_rt::sync::ChannelReceiver<GitVerifyTask>,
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
          guard.clean_exit = true;
          return;
        };
        pace.reset();
        task
      }
      Err(_) => {
        guard.clean_exit = true;
        return;
      }
    };
    let weight = task.group.bytes.max(1);
    let verified = run_verify_group_worker(task.group);
    processed_any = true;
    let done = GitVerifyDone {
      worker_idx: guard.worker_idx,
      batch_seq: task.batch_seq,
      group_idx: task.group_idx,
      weight,
      verified,
    };
    if let Err(err) = guard.out_tx.try_send(RemoteVerifyReply::Done(done)) {
      if matches!(err, slates_rt::sync::SyncError::Closed(_)) {
        guard.clean_exit = true;
      }
      return;
    }
  }
}

/// Builds one boxed remote verify worker future owning its [`RemoteVerifyWorkerGuard`] outside the
/// `async move` block so dropping an unpolled future still emits [`RemoteVerifyReply::Aborted`].
fn build_verify_worker_future(
  worker_idx: usize,
  in_rx: slates_rt::sync::ChannelReceiver<GitVerifyTask>,
  out_tx: slates_rt::sync::Sender<RemoteVerifyReply>,
  quantum_ns: u64,
) -> Pin<Box<dyn Future<Output = ()> + Send>> {
  let guard = RemoteVerifyWorkerGuard {
    worker_idx,
    out_tx,
    clean_exit: false,
  };
  Box::pin(async move {
    run_verify_worker(guard, in_rx, quantum_ns).await;
  })
}

/// Whether `meta` names at least one remote worker shard distinct from `meta.origin`.
pub(super) fn has_remote_shard(meta: &DispatchMeta) -> bool {
  meta.shards.iter().any(|&shard| shard != meta.origin)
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
  out_tx: slates_rt::sync::Sender<RemoteVerifyReply>,
  quantum_ns: u64,
) -> Option<VerifyRemoteSlot> {
  let (in_tx, in_rx) =
    slates_rt::sync::channel::<GitVerifyTask>(VERIFY_WORKER_BURST_CREDITS).ok()?;
  let task = slates_rt::task::SpawnRequest::new(
    build_verify_worker_future(worker_idx, in_rx, out_tx, quantum_ns),
    None,
  );
  if slates_rt::registry::send_control(shard, slates_rt::control::Control::Spawn(Box::new(task)))
    .is_err()
  {
    return None;
  }
  Some(VerifyRemoteSlot {
    worker_idx,
    in_tx,
    in_flight: 0,
    in_flight_weight: 0,
    dead: false,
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
/// guarantees either `Done` or `Aborted` is sent back even if the helper stops or unwinds, and
/// marks the executing helper stopping before emitting `Aborted` on panic unwind.
struct BulkVerifyGuard {
  task: Option<GitVerifyTask>,
  reply_tx: Option<slates_rt::sync::Sender<BulkVerifyReply>>,
  worker_idx: Option<usize>,
  worker_token: Option<crate::bulk_pool::WorkerStopToken>,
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
      worker_token: None,
    };
    Box::new(move |worker_idx, stop_token| guard.run(worker_idx, stop_token))
  }

  fn run(mut self, worker_idx: usize, stop_token: crate::bulk_pool::WorkerStopToken) {
    self.worker_idx = Some(worker_idx);
    let Some(task) = self.task.take() else {
      return;
    };
    self.worker_token = Some(stop_token);
    let verified = run_verify_group_worker(task.group);
    self.worker_token = None;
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
    let task = self.task.take();
    if task.is_none()
      && let Some(token) = self.worker_token.take()
    {
      token.mark_stopping();
    }
    let _ = tx.try_send(BulkVerifyReply::Aborted {
      worker_idx: self.worker_idx,
      task,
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

/// Event-driven concurrent receive across [`VerifyOutRx`] and optional `BulkPool` reply channel.
async fn recv_either_verify(
  first: &mut Option<VerifyOutRx>,
  second: &mut Option<slates_rt::sync::ChannelReceiver<BulkVerifyReply>>,
) -> EitherRecv<RemoteVerifyReply, BulkVerifyReply> {
  match (first.as_mut(), second.as_mut()) {
    (Some(a), Some(b)) => {
      let mut fut_a = core::pin::pin!(a.recv());
      let mut fut_b = b.recv();
      core::future::poll_fn(|cx| {
        if let Poll::Ready(res) = fut_a.as_mut().poll(cx) {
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
  workers: Vec<VerifyRemoteSlot>,
  out_rx: Option<VerifyOutRx>,
  bulk_tx: Option<slates_rt::sync::Sender<BulkVerifyReply>>,
  bulk_rx: Option<slates_rt::sync::ChannelReceiver<BulkVerifyReply>>,
  bulk_busy: Vec<bool>,
  bulk_seen: Vec<bool>,
  bulk_in_flight: usize,
  bulk_offloaded: u64,
  bulk_preferred: Option<usize>,
  initialized: bool,
  /// Sticky non-vacuity marker set once [`Self::ensure_workers`] runs and preserved across
  /// [`Self::shutdown`] so tests can verify a push never spawned workers even after teardown.
  ever_initialized: bool,
  aborted: bool,
  batches: VecDeque<QueuedBatch>,
  pending_tasks: VecDeque<GitVerifyTask>,
  next_seq: u64,
  quantum_ns: u64,
  quantum_slice_bytes: u64,
}

impl GitVerifyPool {
  /// Whether [`Self::ensure_workers`] has already initialized this pool.
  pub(super) fn is_initialized(&self) -> bool {
    self.initialized
  }

  /// Whether [`Self::ensure_workers`] ever initialized this pool (preserved across [`Self::shutdown`]).
  #[cfg(test)]
  pub(super) fn ever_initialized(&self) -> bool {
    self.ever_initialized
  }

  /// Lazily spawns one persistent worker per remote shard and prepares parked [`crate::bulk_pool`]
  /// helper dispatch using `meta`.
  pub(super) fn ensure_workers(&mut self, meta: &DispatchMeta) {
    if self.initialized {
      return;
    }
    self.initialized = true;
    self.ever_initialized = true;
    self.quantum_ns = meta.quantum_ns;
    self.quantum_slice_bytes = meta.quantum_slice_bytes.max(1);
    self.init_bulk_channel();
    let remote = remote_verify_shards(meta.origin, &meta.shards);
    if remote.is_empty() {
      return;
    }
    // Derived: each remote worker can buffer at most `VERIFY_WORKER_BURST_CREDITS` `Done` replies
    // plus `REMOTE_ABORT_SLACK` (`1`) terminal `Aborted` reply on abnormal drop (R3).
    let out_cap = remote
      .len()
      .saturating_mul(VERIFY_WORKER_BURST_CREDITS.saturating_add(REMOTE_ABORT_SLACK))
      .max(1);
    let Ok((out_tx, out_rx)) = slates_rt::sync::channel::<RemoteVerifyReply>(out_cap) else {
      return;
    };
    for (worker_idx, shard) in remote.into_iter().enumerate() {
      if let Some(slot) =
        spawn_verify_worker_slot(shard, worker_idx, out_tx.clone(), meta.quantum_ns)
      {
        self.workers.push(slot);
      }
    }
    if !self.workers.is_empty() {
      self.out_rx = Some(VerifyOutRx::Live(out_rx));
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
    self.aborted = false;
  }

  /// Drains ready completions, releases every admission hold carried by queued batches (including
  /// detached holds for tasks already in remote worker channels or executing remotely) and pending
  /// tasks, then shuts down all persistent remote workers.
  pub(super) fn clear_and_release(&mut self, admission: &mut Admission) {
    if let Some(out_rx) = self.out_rx.as_mut() {
      while let Ok(Some(reply)) = out_rx.try_recv() {
        if let RemoteVerifyReply::Done(done) = reply {
          release_verified_group(done.verified, admission);
        }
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

  /// Whether at least one live persistent remote worker shard is active (`false` on 1-shard R8).
  pub(super) fn has_remote_workers(&self) -> bool {
    self.workers.iter().any(|worker| !worker.dead)
  }

  /// Whether at least one parallel compute worker (live remote shard or parked `BulkPool` helper)
  /// is active.
  pub(super) fn has_parallel_workers(&self) -> bool {
    self.has_remote_workers() || !self.bulk_busy.is_empty()
  }

  /// Total live parallel worker slots across non-dead remote shards and parked `BulkPool` helpers.
  pub(super) fn parallel_worker_count(&self) -> usize {
    let live_remotes = self.workers.iter().filter(|worker| !worker.dead).count();
    live_remotes.saturating_add(self.bulk_busy.len())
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

  /// Whether a local batch represents the 1-shard R8 degenerate (no live remote worker shards,
  /// checked without initializing workers when `LaunchMode::Local` skipped [`Self::ensure_workers`]).
  fn is_single_shard(&self, meta: &DispatchMeta) -> bool {
    if self.initialized {
      !self.has_remote_workers()
    } else {
      !has_remote_shard(meta)
    }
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
    if raw.is_empty() {
      return Ok(false);
    }
    if mode != LaunchMode::Local {
      self.ensure_workers(meta);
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
        self.is_single_shard(meta),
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

  /// Looks up a remote worker slot by its stable `worker_idx`.
  fn worker_slot_mut(&mut self, worker_idx: usize) -> Option<&mut VerifyRemoteSlot> {
    self
      .workers
      .iter_mut()
      .find(|worker| worker.worker_idx == worker_idx)
  }

  /// Records one reply from a persistent remote worker shard (`Done` or `Aborted`): marks the
  /// worker dead on `Aborted` and flags `self.aborted` only when that worker had in-flight tasks
  /// (cleanly degrading onto remaining live workers when `in_flight == 0`).
  fn apply_remote_reply(&mut self, reply: RemoteVerifyReply) {
    match reply {
      RemoteVerifyReply::Done(done) => self.apply_worker_done(done),
      RemoteVerifyReply::Aborted { worker_idx } => {
        if let Some(worker) = self.worker_slot_mut(worker_idx) {
          worker.dead = true;
          let had_in_flight = worker.in_flight > 0;
          worker.in_flight = 0;
          worker.in_flight_weight = 0;
          if had_in_flight {
            self.aborted = true;
          }
        }
      }
    }
  }

  /// Records one completed remote group and decrements its worker's in-flight credits.
  fn apply_worker_done(&mut self, done: GitVerifyDone) {
    if let Some(worker) = self.worker_slot_mut(done.worker_idx) {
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

  /// Returns the index of the byte-lightest live remote worker with free credit below `credit_cap`.
  fn lightest_free_worker(&self, credit_cap: usize) -> Option<usize> {
    self
      .workers
      .iter()
      .enumerate()
      .filter(|(_, worker)| !worker.dead && worker.in_flight < credit_cap)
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
        } else {
          self.aborted = true;
        }
      }
    }
  }

  /// Drains all currently queued completions from both `self.out_rx` (remote shards) and
  /// `self.bulk_rx` (`BulkPool` helpers) without parking; returns `false` on any fatal channel
  /// close or lost in-flight worker reply.
  fn drain_ready_completions(&mut self) -> bool {
    if self.aborted || !self.drain_remote_completions() {
      return false;
    }
    self.drain_bulk_completions()
  }

  /// Handles closure of `self.out_rx` (remote shard reply channel), zeroing remote in-flight slots
  /// and flagging `self.aborted` whenever any remote task was in flight.
  fn close_remote_channel(&mut self) {
    let had_in_flight = self.workers.iter().any(|worker| worker.in_flight > 0);
    self.out_rx = None;
    self.workers.clear();
    if had_in_flight {
      self.aborted = true;
    }
  }

  /// Handles closure of `self.bulk_rx` (`BulkPool` reply channel), zeroing `bulk_in_flight` and
  /// flagging `self.aborted` whenever any bulk callback was in flight so the pool never deadlocks
  /// awaiting `self.out_rx` with stale `bulk_in_flight > 0`.
  fn close_bulk_channel(&mut self) {
    let had_in_flight = self.bulk_in_flight > 0;
    self.bulk_rx = None;
    self.bulk_tx = None;
    self.bulk_busy.clear();
    self.bulk_in_flight = 0;
    if had_in_flight {
      self.aborted = true;
    }
  }

  /// Drains queued remote-shard completions from `self.out_rx`.
  fn drain_remote_completions(&mut self) -> bool {
    loop {
      let Some(out_rx) = self.out_rx.as_mut() else {
        return !self.aborted && self.workers.is_empty();
      };
      match out_rx.try_recv() {
        Ok(Some(reply)) => self.apply_remote_reply(reply),
        Ok(None) => return !self.aborted,
        Err(_) => {
          self.close_remote_channel();
          return !self.aborted;
        }
      }
    }
  }

  /// Drains queued `BulkPool` completions from `self.bulk_rx`; returns `false` if any in-flight
  /// task was lost or aborted without returning its payload.
  fn drain_bulk_completions(&mut self) -> bool {
    loop {
      let Some(bulk_rx) = self.bulk_rx.as_mut() else {
        return !self.aborted;
      };
      match bulk_rx.try_recv() {
        Ok(Some(reply)) => self.apply_bulk_reply(reply),
        Ok(None) => return !self.aborted,
        Err(_) => {
          self.close_bulk_channel();
          return !self.aborted;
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
    while !self.aborted
      && self.bulk_in_flight < cap
      && crate::bulk_pool::has_eligible_worker(&self.bulk_busy)
    {
      let Some(task) = self.pending_tasks.pop_front() else {
        break;
      };
      let callback = BulkVerifyGuard::into_callback(task, reply_tx.clone());
      self.bulk_in_flight = self.bulk_in_flight.saturating_add(1);
      if let Some(worker_idx) = crate::bulk_pool::try_dispatch_callback(
        self.bulk_preferred.take(),
        &self.bulk_busy,
        callback,
      ) {
        if let Some(busy) = self.bulk_busy.get_mut(worker_idx) {
          *busy = true;
        }
      } else {
        let _ = self.drain_bulk_completions();
        break;
      }
    }
  }

  /// Sends pending tasks to idle parked `BulkPool` helpers first, then to remote worker shards
  /// with available credit below `credit_cap`.
  fn dispatch_ready_tasks(&mut self, credit_cap: usize) -> bool {
    self.dispatch_bulk_tasks();
    if self.aborted {
      return false;
    }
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
            worker.dead = true;
            if worker.in_flight > 0 {
              worker.in_flight = 0;
              worker.in_flight_weight = 0;
              self.aborted = true;
              return false;
            }
            continue;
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
  /// `self.parallel_worker_count() * VERIFY_WORKER_CREDITS` tasks remain pending so parallel
  /// workers never starve.
  fn stealable_task_pos(&self) -> Option<usize> {
    let front_seq = self.batches.front()?.seq;
    if let Some(front_pos) = self
      .pending_tasks
      .iter()
      .rposition(|task| task.batch_seq == front_seq && self.task_stealable(task))
    {
      return Some(front_pos);
    }
    let reserve = self
      .parallel_worker_count()
      .saturating_mul(VERIFY_WORKER_CREDITS);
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
    let verified = run_verify_group_worker(task.group);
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
  /// helpers (`self.bulk_rx`), surfacing explicit failure on asymmetric reply-channel closure or
  /// lost in-flight tasks so neither channel can ever deadlock.
  async fn await_one_completion(&mut self) -> bool {
    if self.aborted {
      return false;
    }
    if self.total_in_flight() == 0 {
      let ran = self.run_one_pending_inline();
      if ran {
        slates_rt::futures::yield_now().await;
      }
      return ran;
    }
    match recv_either_verify(&mut self.out_rx, &mut self.bulk_rx).await {
      EitherRecv::First(Ok(reply)) => {
        self.apply_remote_reply(reply);
        !self.aborted
      }
      EitherRecv::First(Err(_)) => {
        self.close_remote_channel();
        if self.aborted {
          return false;
        }
        self.total_in_flight() > 0 || self.run_one_pending_inline()
      }
      EitherRecv::Second(Ok(reply)) => {
        self.apply_bulk_reply(reply);
        !self.aborted
      }
      EitherRecv::Second(Err(_)) => {
        self.close_bulk_channel();
        if self.aborted {
          return false;
        }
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
    if is_local {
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

/// One-shot handoff initializing a newly spawned [`DedicatedInflateRunner`] strictly after
/// `DedicatedWorker::spawn` succeeds: `Fresh` constructs [`RawPackReader`] directly on the helper
/// OS thread (O(1) local TLS `Inflater` reuse, zero cross-thread migration), while `Promoted`
/// transfers a detached inline reader + partial [`RawBatch`] losslessly.
enum InflateRunnerInit {
  Fresh {
    format: ObjectFormat,
    admission_limit: u64,
    compressed_budget: u64,
  },
  Promoted {
    reader: Box<RawPackReader>,
    batch: RawBatch,
  },
}

/// Observable raw-pack event produced by [`RawInflatePump`].
pub(super) enum InflateEvent {
  Batch(RawBatch),
  Done { checksum: ObjectId, at: u64 },
  Failed(u64, UnpackRefusal),
}

/// Outcome of non-blocking [`RawInflatePump::try_recv_event`].
pub(super) enum TryInflateRecv {
  Event(InflateEvent),
  Empty,
  Aborted,
}

/// Outcome of [`RawInflatePump::wait_next`] while backpressured on input or draining at pack end.
pub(super) enum PumpWait {
  Event(InflateEvent),
  InputSlotFree,
  Closed,
  Aborted,
}

/// Derived channel capacities and byte-credit bounds for [`RawInflatePump`] (R3, Banned #8).
#[derive(Clone, Copy, Debug)]
struct InflatePumpLayout {
  in_byte_budget: u64,
  out_byte_budget: u64,
  in_slots: usize,
  out_slots: usize,
}

/// Pure derivation of [`RawInflatePump`] input/output byte budgets and ring capacities from
/// `window = window_budget.max(batch_cap).max(1)`: allocates `1 / (PIPELINE_BUFFERS + 1)` of
/// `window` to compressed input (`>= 1`) and the remainder to inflated output (`>= 1`), sizing
/// `in_slots` from `in_byte_budget / pktline::MAX_DATA` capped at [`INFLATE_PUMP_MAX_IN_SLOTS`]
/// (R3, Banned #8).
fn derive_inflate_pump_layout(window_budget: u64, batch_cap: u64) -> InflatePumpLayout {
  let window = window_budget.max(batch_cap).max(1);
  let slots = super::PIPELINE_BUFFERS.saturating_add(1);
  let in_byte_budget = window.checked_div(slots).unwrap_or(0).max(1);
  let out_byte_budget = window.saturating_sub(in_byte_budget).max(1);
  let out_slots = usize::try_from(out_byte_budget.checked_div(batch_cap.max(1)).unwrap_or(1))
    .unwrap_or(super::PIPELINE_IN_FLIGHT_CREDITS)
    .clamp(1, super::PIPELINE_IN_FLIGHT_CREDITS);
  let chunk_unit = u64::try_from(slates_git::pktline::MAX_DATA)
    .unwrap_or(1)
    .max(1);
  let in_slots = usize::try_from(in_byte_budget.checked_div(chunk_unit).unwrap_or(0))
    .unwrap_or(INFLATE_PUMP_MAX_IN_SLOTS)
    .clamp(VERIFY_WORKER_CREDITS, INFLATE_PUMP_MAX_IN_SLOTS);
  InflatePumpLayout {
    in_byte_budget,
    out_byte_budget,
    in_slots,
    out_slots,
  }
}

/// Pull-driven inline raw packfile reader state used for small packs before promotion or when no
/// dedicated helper is reserved (R8).
struct InlineInflateState {
  reader: Box<RawPackReader>,
  batch: RawBatch,
  batch_cap: u64,
  promote_bytes: u64,
  layout: InflatePumpLayout,
  bytes_fed: u64,
  emitted_batch: bool,
  pending_in: VecDeque<Vec<u8>>,
  pending_offset: usize,
  pending_bytes: u64,
  eof_requested: bool,
  deferred_terminal: Option<InflateEvent>,
  saw_terminal: bool,
}

impl InlineInflateState {
  fn can_accept(&self, len: u64) -> bool {
    self.pending_in.is_empty()
      || self.pending_bytes.saturating_add(len) <= self.layout.in_byte_budget
  }

  fn push_chunk(&mut self, bytes: &[u8]) -> bool {
    let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    if !self.can_accept(len) {
      return false;
    }
    self.pending_in.push_back(bytes.to_vec());
    self.pending_bytes = self.pending_bytes.saturating_add(len);
    self.bytes_fed = self.bytes_fed.saturating_add(len);
    true
  }

  /// Advances at most ONE bounded [`RawBatch`] or terminal event per pull so Shard 0 never buffers
  /// an entire zip-bomb chunk synchronously into an unbounded queue.
  fn step_one(&mut self) -> Option<InflateEvent> {
    if let Some(terminal) = self.deferred_terminal.take() {
      self.saw_terminal = true;
      return Some(terminal);
    }
    if self.saw_terminal {
      return None;
    }
    while let Some(front) = self.pending_in.front() {
      let slice = front.get(self.pending_offset..).unwrap_or_default();
      let front_len = front.len();
      match self.reader.read_raw(slice, &mut self.batch, self.batch_cap) {
        Ok(step) => {
          self.consume_front(step.consumed, front_len);
          if let Some(ev) = self.handle_step_status(step.status) {
            return Some(ev);
          }
        }
        Err((at, refusal)) => {
          self.clear_pending_input();
          return Some(self.finish_with_terminal(InflateEvent::Failed(at, refusal)));
        }
      }
    }
    if self.eof_requested {
      let terminal = match self.reader.finish_eof() {
        Ok((checksum, at)) => InflateEvent::Done { checksum, at },
        Err((at, refusal)) => InflateEvent::Failed(at, refusal),
      };
      return Some(self.finish_with_terminal(terminal));
    }
    None
  }

  fn consume_front(&mut self, consumed: usize, front_len: usize) {
    self.pending_offset = self.pending_offset.saturating_add(consumed);
    self.pending_bytes = self
      .pending_bytes
      .saturating_sub(u64::try_from(consumed).unwrap_or(u64::MAX));
    if self.pending_offset >= front_len {
      let _ = self.pending_in.pop_front();
      self.pending_offset = 0;
    }
  }

  fn handle_step_status(&mut self, status: RawStatus) -> Option<InflateEvent> {
    match status {
      RawStatus::NeedMore => None,
      RawStatus::BatchFull => {
        self.emitted_batch = true;
        Some(InflateEvent::Batch(core::mem::take(&mut self.batch)))
      }
      RawStatus::Done { checksum, at } => {
        self.clear_pending_input();
        Some(self.finish_with_terminal(InflateEvent::Done { checksum, at }))
      }
    }
  }

  fn can_promote(&self, promote_bytes: u64, chunk_len: u64) -> bool {
    !self.saw_terminal
      && !self.eof_requested
      && self.pending_in.is_empty()
      && self.deferred_terminal.is_none()
      && (self.bytes_fed.saturating_add(chunk_len) >= promote_bytes || self.emitted_batch)
  }

  fn clear_pending_input(&mut self) {
    self.pending_in.clear();
    self.pending_offset = 0;
    self.pending_bytes = 0;
  }

  fn finish_with_terminal(&mut self, terminal: InflateEvent) -> InflateEvent {
    if !self.batch.is_empty() {
      self.deferred_terminal = Some(terminal);
      return InflateEvent::Batch(core::mem::take(&mut self.batch));
    }
    self.saw_terminal = true;
    terminal
  }
}

/// Dedicated-helper or R8-inline raw packfile inflate pipeline (Wave 12.2, R2, R3, R8).
///
/// Offloads pack header parsing, entry CRC32, pack SHA-1/SHA-256 checksum, and raw zlib inflate
/// onto one exclusively reserved parked `BulkPool` helper thread via `try_reserve_dedicated`,
/// bounding in-flight compressed input plus inflated output bytes strictly within `window_budget`
/// via decoupled `ack_rx` and output `credit_tx` channels, and degrading cleanly onto the exact
/// same [`RawPackReader`] pull-driven inline when `workers == 0`, TLS is absent, or dedicated
/// slots are saturated. Dropping cancels cleanly with zero leaked handles or bytes.
pub(super) struct RawInflatePump(Option<RawInflatePumpInner>);

enum RawInflatePumpInner {
  Dedicated {
    in_tx: Option<slates_rt::sync::Sender<InflateIn>>,
    out_rx: Option<slates_rt::sync::ChannelReceiver<InflateEvent>>,
    ack_rx: Option<slates_rt::sync::ChannelReceiver<u64>>,
    credit_tx: slates_rt::sync::Sender<u64>,
    pending_credit_bytes: u64,
    _handle: Option<crate::bulk_pool::DedicatedHandle<()>>,
    in_slots: usize,
    in_byte_budget: u64,
    in_flight_chunks: usize,
    in_flight_in_bytes: u64,
    saw_terminal: bool,
    aborted: bool,
  },
  Inline(InlineInflateState),
}

impl RawInflatePump {
  /// Starts a raw packfile inflate pump bounded by `window_budget`: claims one dedicated parked
  /// `BulkPool` helper when available, or constructs a pull-driven inline [`RawPackReader`] (R8)
  /// caching `promote_bytes` for lazy promotion if a dedicated slot opens later.
  /// Returns `(pump, is_dedicated)`.
  pub(super) async fn start(
    format: ObjectFormat,
    admission_limit: u64,
    compressed_budget: u64,
    window_budget: u64,
    batch_cap: u64,
    promote_bytes: u64,
  ) -> (Self, bool) {
    let batch_cap = batch_cap.max(1);
    let layout = derive_inflate_pump_layout(window_budget, batch_cap);
    if let Some(worker) = crate::bulk_pool::try_reserve_dedicated()
      && let Some(pump) = try_start_dedicated_pump(
        worker,
        (format, admission_limit, compressed_budget, batch_cap),
        layout,
      )
      .await
    {
      return (pump, true);
    }
    (
      Self::new_inline(
        format,
        admission_limit,
        compressed_budget,
        layout,
        batch_cap,
        promote_bytes,
      ),
      false,
    )
  }

  /// Starts an inline pull-driven [`RawInflatePump`] without waking a dedicated `BulkPool` helper
  /// (promoted lazily via [`Self::try_promote_dedicated`] once streaming input crosses cached
  /// `promote_bytes` so tiny incremental pushes pay zero thread-wakeup or channel overhead; R3, R8).
  pub(super) fn start_inline(
    format: ObjectFormat,
    admission_limit: u64,
    compressed_budget: u64,
    window_budget: u64,
    batch_cap: u64,
    promote_bytes: u64,
  ) -> Self {
    let batch_cap = batch_cap.max(1);
    let layout = derive_inflate_pump_layout(window_budget, batch_cap);
    Self::new_inline(
      format,
      admission_limit,
      compressed_budget,
      layout,
      batch_cap,
      promote_bytes,
    )
  }

  /// Lazily promotes an inline [`RawInflatePump`] onto a dedicated parked `BulkPool` helper once
  /// `bytes_fed + chunk_len >= promote_bytes` or a full batch has been emitted, preserving the
  /// exact [`RawPackReader`] and partial [`RawBatch`] losslessly even on cancellation or spawn
  /// refusal while detaching the reader's inflater cache before cross-thread handoff.
  pub(super) async fn try_promote_dedicated(&mut self, chunk_len: u64) -> bool {
    if crate::bulk_pool::worker_count() == 0 {
      return false;
    }
    let (layout, batch_cap) = match &self.0 {
      Some(RawInflatePumpInner::Inline(inline))
        if inline.can_promote(inline.promote_bytes, chunk_len) =>
      {
        (inline.layout, inline.batch_cap)
      }
      _ => return false,
    };
    let Some(worker) = crate::bulk_pool::try_reserve_dedicated() else {
      return false;
    };
    let Some((init_tx, dedicated)) = prepare_dedicated_pump(worker, batch_cap, layout).await else {
      return false;
    };
    self.finish_promotion_handoff(init_tx, dedicated)
  }

  /// Moves the inline reader + partial batch into `init_tx` after `prepare_dedicated_pump`
  /// succeeds (zero throwaway allocations) or restores `Inline` intact if `try_send` fails.
  fn finish_promotion_handoff(
    &mut self,
    init_tx: slates_rt::sync::Sender<InflateRunnerInit>,
    dedicated: RawInflatePumpInner,
  ) -> bool {
    let Some(old) = self.0.take() else {
      return false;
    };
    let RawInflatePumpInner::Inline(mut inline) = old else {
      self.0 = Some(old);
      return false;
    };
    inline.reader.detach_inflater_cache();
    let init = InflateRunnerInit::Promoted {
      reader: inline.reader,
      batch: inline.batch,
    };
    match init_tx.try_send(init) {
      Ok(()) => {
        self.0 = Some(dedicated);
        true
      }
      Err(err) => {
        if let InflateRunnerInit::Promoted { reader, batch } = unpack_send_error(err) {
          self.0 = Some(RawInflatePumpInner::Inline(InlineInflateState {
            reader,
            batch,
            ..inline
          }));
        }
        false
      }
    }
  }

  /// Constructs a pull-driven inline [`RawInflatePump`] directly (R8 fallback and unit tests).
  fn new_inline(
    format: ObjectFormat,
    admission_limit: u64,
    compressed_budget: u64,
    layout: InflatePumpLayout,
    batch_cap: u64,
    promote_bytes: u64,
  ) -> Self {
    Self(Some(RawInflatePumpInner::Inline(InlineInflateState {
      reader: Box::new(RawPackReader::new(
        format,
        admission_limit,
        compressed_budget,
      )),
      batch: RawBatch::default(),
      batch_cap: batch_cap.min(layout.out_byte_budget).max(1),
      promote_bytes,
      layout,
      bytes_fed: 0,
      emitted_batch: false,
      pending_in: VecDeque::new(),
      pending_offset: 0,
      pending_bytes: 0,
      eof_requested: false,
      deferred_terminal: None,
      saw_terminal: false,
    })))
  }

  /// Whether this pump is currently running inline (and eligible for lazy promotion).
  #[cfg(test)]
  pub(super) fn is_inline(&self) -> bool {
    matches!(self.0, Some(RawInflatePumpInner::Inline(_)))
  }

  /// Whether this pump has already received a terminal `Done` or `Failed` event.
  pub(super) fn is_finished(&self) -> bool {
    match &self.0 {
      Some(RawInflatePumpInner::Dedicated { saw_terminal, .. }) => *saw_terminal,
      Some(RawInflatePumpInner::Inline(inline)) => inline.saw_terminal,
      None => true,
    }
  }

  /// Whether the dedicated helper holds input it has not read through, so [`Self::wait_next`] comes
  /// to something without another byte of the push's. A chunk's events are sent before its
  /// acknowledgement, the pack's end in its stead, and [`Self::try_recv_event`] takes
  /// acknowledgements first: once that finds nothing with every chunk acknowledged, nothing is
  /// left. An inline pump reads all it is handed as its events are taken.
  pub(super) fn is_at_work(&self) -> bool {
    match &self.0 {
      Some(RawInflatePumpInner::Dedicated {
        in_flight_chunks,
        saw_terminal,
        ..
      }) => *in_flight_chunks > 0 && !*saw_terminal,
      Some(RawInflatePumpInner::Inline(_)) | None => false,
    }
  }

  /// Flushes any coalesced output byte credits waiting in `pending_credit_bytes` without ever
  /// dropping byte accounting on `SyncError::Full`.
  fn flush_pending_credits(&mut self) {
    let Some(RawInflatePumpInner::Dedicated {
      credit_tx,
      pending_credit_bytes,
      ..
    }) = &mut self.0
    else {
      return;
    };
    if *pending_credit_bytes == 0 {
      return;
    }
    match credit_tx.try_send(*pending_credit_bytes) {
      Ok(()) | Err(slates_rt::sync::SyncError::Closed(_)) => {
        *pending_credit_bytes = 0;
      }
      Err(
        slates_rt::sync::SyncError::Full(_) | slates_rt::sync::SyncError::NotOnShardThread(_),
      ) => {}
    }
  }

  /// Returns `payload_bytes` of output byte credit to the dedicated inflate helper once Shard 0
  /// has ingested a [`RawBatch`], coalescing overflow in `pending_credit_bytes` so zero credit
  /// bytes are ever lost even under burst channel saturation.
  pub(super) fn return_batch_credit(&mut self, payload_bytes: u64) {
    if let Some(RawInflatePumpInner::Dedicated {
      pending_credit_bytes,
      ..
    }) = &mut self.0
    {
      *pending_credit_bytes = pending_credit_bytes.saturating_add(payload_bytes);
      self.flush_pending_credits();
    }
  }

  /// Drains any non-blocking input-byte acks from `ack_rx` so input credit accounting stays fresh.
  fn drain_input_acks(&mut self) {
    self.flush_pending_credits();
    let Some(RawInflatePumpInner::Dedicated {
      ack_rx,
      in_flight_chunks,
      in_flight_in_bytes,
      ..
    }) = &mut self.0
    else {
      return;
    };
    loop {
      let Some(rx) = ack_rx.as_mut() else {
        return;
      };
      match rx.try_recv() {
        Ok(Some(freed)) => {
          *in_flight_chunks = in_flight_chunks.saturating_sub(1);
          *in_flight_in_bytes = in_flight_in_bytes.saturating_sub(freed);
        }
        Ok(None) => return,
        Err(_) => {
          *ack_rx = None;
          return;
        }
      }
    }
  }

  /// Non-blockingly accepts `bytes` when input slot and byte budgets allow; returns `false` when
  /// backpressured or when the dedicated helper closed early so the caller drains via
  /// [`Self::wait_next`] (never silently dropping pack bytes).
  pub(super) fn try_push_chunk(&mut self, bytes: &[u8]) -> bool {
    if bytes.is_empty() || self.is_finished() {
      return true;
    }
    self.drain_input_acks();
    let Some(inner) = &mut self.0 else {
      return false;
    };
    match inner {
      RawInflatePumpInner::Dedicated {
        in_tx,
        in_slots,
        in_byte_budget,
        in_flight_chunks,
        in_flight_in_bytes,
        aborted,
        ..
      } => {
        if *aborted {
          return false;
        }
        let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if *in_flight_chunks >= *in_slots
          || (*in_flight_chunks > 0 && in_flight_in_bytes.saturating_add(len) > *in_byte_budget)
        {
          return false;
        }
        let Some(tx) = in_tx.as_ref() else {
          return false;
        };
        if tx.try_send(InflateIn::Chunk(bytes.to_vec())).is_ok() {
          *in_flight_chunks = in_flight_chunks.saturating_add(1);
          *in_flight_in_bytes = in_flight_in_bytes.saturating_add(len);
          true
        } else {
          false
        }
      }
      RawInflatePumpInner::Inline(inline) => inline.push_chunk(bytes),
    }
  }

  /// Non-blockingly submits end-of-pack EOF; returns `false` when the input queue is full or the
  /// helper closed before emitting a terminal event.
  pub(super) fn try_push_eof(&mut self) -> bool {
    if self.is_finished() {
      return true;
    }
    self.drain_input_acks();
    let Some(inner) = &mut self.0 else {
      return true;
    };
    match inner {
      RawInflatePumpInner::Dedicated {
        in_tx,
        in_slots,
        in_flight_chunks,
        aborted,
        ..
      } => {
        if *aborted {
          return false;
        }
        if *in_flight_chunks >= *in_slots {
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
          Err(slates_rt::sync::SyncError::Closed(_)) => {
            // Leave `in_tx` dropped so `wait_next()` drains any final `Done`/`Failed` event from
            // `out_rx` or surfaces `PumpWait::Aborted` if the helper died before terminal.
            true
          }
          Err(
            slates_rt::sync::SyncError::Full(_) | slates_rt::sync::SyncError::NotOnShardThread(_),
          ) => {
            *in_tx = Some(tx);
            false
          }
        }
      }
      RawInflatePumpInner::Inline(inline) => {
        inline.eof_requested = true;
        true
      }
    }
  }

  /// Non-blockingly pops the next ready [`InflateEvent`], surfacing [`TryInflateRecv::Aborted`]
  /// if the dedicated helper closed without emitting a terminal `Done`/`Failed` event.
  pub(super) fn try_recv_event(&mut self) -> TryInflateRecv {
    self.drain_input_acks();
    let Some(inner) = &mut self.0 else {
      return TryInflateRecv::Aborted;
    };
    match inner {
      RawInflatePumpInner::Dedicated {
        out_rx,
        saw_terminal,
        aborted,
        ..
      } => {
        if *aborted {
          return TryInflateRecv::Aborted;
        }
        let Some(rx) = out_rx.as_mut() else {
          return if *saw_terminal {
            TryInflateRecv::Empty
          } else {
            *aborted = true;
            TryInflateRecv::Aborted
          };
        };
        match rx.try_recv() {
          Ok(Some(ev)) => {
            if matches!(ev, InflateEvent::Done { .. } | InflateEvent::Failed(..)) {
              *saw_terminal = true;
            }
            TryInflateRecv::Event(ev)
          }
          Ok(None) => TryInflateRecv::Empty,
          Err(_) => {
            *out_rx = None;
            if *saw_terminal {
              TryInflateRecv::Empty
            } else {
              *aborted = true;
              TryInflateRecv::Aborted
            }
          }
        }
      }
      RawInflatePumpInner::Inline(inline) => match inline.step_one() {
        Some(ev) => TryInflateRecv::Event(ev),
        None => TryInflateRecv::Empty,
      },
    }
  }

  /// Cooperatively awaits the next event or freed input slot without blocking the shard thread,
  /// polling `credit_tx.send(*pending_credit_bytes)` concurrently whenever coalesced output credits
  /// are pending, and returning [`PumpWait::Aborted`] if the dedicated helper exited before
  /// emitting `Done`/`Failed`.
  pub(super) async fn wait_next(&mut self) -> PumpWait {
    self.flush_pending_credits();
    let Some(inner) = &mut self.0 else {
      return PumpWait::Aborted;
    };
    match inner {
      RawInflatePumpInner::Dedicated {
        out_rx,
        ack_rx,
        credit_tx,
        pending_credit_bytes,
        in_flight_chunks,
        in_flight_in_bytes,
        saw_terminal,
        aborted,
        ..
      } => {
        wait_dedicated_next(
          (out_rx, ack_rx, credit_tx),
          (pending_credit_bytes, in_flight_chunks, in_flight_in_bytes),
          (saw_terminal, aborted),
        )
        .await
      }
      RawInflatePumpInner::Inline(inline) => match inline.step_one() {
        Some(ev) => PumpWait::Event(ev),
        None if inline.saw_terminal => PumpWait::Closed,
        None => PumpWait::InputSlotFree,
      },
    }
  }

  /// [`Self::wait_next`], unless `interrupted` resolves first, what the pump came to being taken
  /// when both are ready. The wait given up loses nothing: an event, an acknowledgement and a credit
  /// are each taken or sent only by the poll that resolves it.
  pub(super) async fn wait_next_unless<T>(
    &mut self,
    interrupted: impl Future<Output = T>,
  ) -> Result<PumpWait, T> {
    let mut next = core::pin::pin!(self.wait_next());
    let mut interrupted = core::pin::pin!(interrupted);
    core::future::poll_fn(|cx| {
      if let Poll::Ready(wait) = next.as_mut().poll(cx) {
        return Poll::Ready(Ok(wait));
      }
      interrupted.as_mut().poll(cx).map(Err)
    })
    .await
  }
}

/// Outcome of polling `out_rx.recv()`, `ack_rx.recv()`, and pending `credit_tx.send(...)`
/// concurrently inside [`wait_dedicated_next`].
enum PumpPoll {
  Event(Result<InflateEvent, slates_rt::sync::SyncError<()>>),
  Ack(Result<u64, slates_rt::sync::SyncError<()>>),
  CreditFlushed,
  NoneActive,
}

/// Polls `out_rx.recv()`, `ack_rx.recv()`, and (when `pending_credit > 0`) `credit_tx.send(...)`
/// concurrently on one wakeable `poll_fn` so pending output credits deliver the instant the helper
/// drains `credit_rx` without ever deadlocking or spinning.
async fn poll_dedicated_pump(
  out_rx: &mut Option<slates_rt::sync::ChannelReceiver<InflateEvent>>,
  ack_rx: &mut Option<slates_rt::sync::ChannelReceiver<u64>>,
  credit_tx: &slates_rt::sync::Sender<u64>,
  pending_credit: u64,
) -> PumpPoll {
  if pending_credit == 0 {
    return match recv_either_opt(out_rx, ack_rx).await {
      EitherRecv::First(res) => PumpPoll::Event(res),
      EitherRecv::Second(res) => PumpPoll::Ack(res),
      EitherRecv::NoneActive => PumpPoll::NoneActive,
    };
  }
  let mut send_fut = Some(credit_tx.send(pending_credit));
  let mut out_fut = out_rx.as_mut().map(slates_rt::sync::ChannelReceiver::recv);
  let mut ack_fut = ack_rx.as_mut().map(slates_rt::sync::ChannelReceiver::recv);
  core::future::poll_fn(|cx| {
    if let Some(fut) = send_fut.as_mut()
      && let Poll::Ready(res) = Pin::new(fut).poll(cx)
    {
      send_fut = None;
      if matches!(res, Ok(()) | Err(slates_rt::sync::SyncError::Closed(_))) {
        return Poll::Ready(PumpPoll::CreditFlushed);
      }
    }
    if let Some(fut) = out_fut.as_mut()
      && let Poll::Ready(res) = Pin::new(fut).poll(cx)
    {
      return Poll::Ready(PumpPoll::Event(res));
    }
    if let Some(fut) = ack_fut.as_mut()
      && let Poll::Ready(res) = Pin::new(fut).poll(cx)
    {
      return Poll::Ready(PumpPoll::Ack(res));
    }
    if send_fut.is_none() && out_fut.is_none() && ack_fut.is_none() {
      return Poll::Ready(PumpPoll::NoneActive);
    }
    Poll::Pending
  })
  .await
}

/// Event loop backing [`RawInflatePump::wait_next`] for the dedicated `BulkPool` helper arm.
async fn wait_dedicated_next(
  (out_rx, ack_rx, credit_tx): (
    &mut Option<slates_rt::sync::ChannelReceiver<InflateEvent>>,
    &mut Option<slates_rt::sync::ChannelReceiver<u64>>,
    &slates_rt::sync::Sender<u64>,
  ),
  (pending_credit_bytes, in_flight_chunks, in_flight_in_bytes): (&mut u64, &mut usize, &mut u64),
  (saw_terminal, aborted): (&mut bool, &mut bool),
) -> PumpWait {
  if *aborted {
    return PumpWait::Aborted;
  }
  loop {
    match poll_dedicated_pump(out_rx, ack_rx, credit_tx, *pending_credit_bytes).await {
      PumpPoll::CreditFlushed => {
        *pending_credit_bytes = 0;
      }
      PumpPoll::Event(Ok(ev)) => {
        if matches!(ev, InflateEvent::Done { .. } | InflateEvent::Failed(..)) {
          *saw_terminal = true;
        }
        return PumpWait::Event(ev);
      }
      PumpPoll::Event(Err(_)) => {
        *out_rx = None;
        return finish_closed_pump(*saw_terminal, aborted);
      }
      PumpPoll::Ack(Ok(freed)) => {
        *in_flight_chunks = in_flight_chunks.saturating_sub(1);
        *in_flight_in_bytes = in_flight_in_bytes.saturating_sub(freed);
        return PumpWait::InputSlotFree;
      }
      PumpPoll::Ack(Err(_)) => {
        // Helper closed `ack_tx`; keep polling `out_rx` so any buffered `Batch`/`Done`/`Failed`
        // is delivered before classifying closure.
        *ack_rx = None;
      }
      PumpPoll::NoneActive => return finish_closed_pump(*saw_terminal, aborted),
    }
  }
}

/// Classifies output channel closure as clean `Closed` (after `Done`/`Failed`) or `Aborted`.
fn finish_closed_pump(saw_terminal: bool, aborted: &mut bool) -> PumpWait {
  if saw_terminal {
    PumpWait::Closed
  } else {
    *aborted = true;
    PumpWait::Aborted
  }
}

/// Allocates bounded channels and spawns a dedicated helper awaiting one [`InflateRunnerInit`]
/// handoff so both immediate starts and lazy inline promotions share one cancellation-safe path.
async fn prepare_dedicated_pump(
  worker: crate::bulk_pool::DedicatedWorker,
  batch_cap: u64,
  layout: InflatePumpLayout,
) -> Option<(
  slates_rt::sync::Sender<InflateRunnerInit>,
  RawInflatePumpInner,
)> {
  let out_cap = layout.out_slots.saturating_add(1);
  let ack_cap = layout.in_slots.saturating_add(1);
  // Shape: `1` active batch held by Shard 0 + `out_cap` buffered in `out_rx` + `1` newly pushed
  // by `send_batch` = `out_cap + INFLATE_CREDIT_EXTRA_SLOTS` (`out_slots + 3`).
  let credit_cap = out_cap.saturating_add(INFLATE_CREDIT_EXTRA_SLOTS);
  let clamped_batch_cap = batch_cap.min(layout.out_byte_budget).max(1);
  let (init_tx, mut init_rx) = slates_rt::sync::channel_with::<InflateRunnerInit>(1, 1).ok()?;
  let (in_tx, in_rx) = slates_rt::sync::channel_with::<InflateIn>(layout.in_slots, 1).ok()?;
  let (out_tx, out_rx) = slates_rt::sync::channel_with::<InflateEvent>(out_cap, 1).ok()?;
  let (ack_tx, ack_rx) = slates_rt::sync::channel_with::<u64>(ack_cap, 1).ok()?;
  let (credit_tx, credit_rx) = slates_rt::sync::channel_with::<u64>(credit_cap, 1).ok()?;
  let handle = worker
    .spawn(move || {
      let Ok(init) = init_rx.blocking_recv() else {
        return;
      };
      let (reader, batch) = match init {
        InflateRunnerInit::Fresh {
          format,
          admission_limit,
          compressed_budget,
        } => (
          RawPackReader::new(format, admission_limit, compressed_budget),
          RawBatch::default(),
        ),
        InflateRunnerInit::Promoted { reader, batch } => (*reader, batch),
      };
      let mut runner = DedicatedInflateRunner {
        reader,
        batch,
        batch_cap: clamped_batch_cap,
        out_byte_budget: layout.out_byte_budget,
        inflight_out_bytes: 0,
        out_tx,
        credit_rx,
      };
      runner.run(in_rx, ack_tx);
    })
    .await
    .ok()?;
  Some((
    init_tx,
    RawInflatePumpInner::Dedicated {
      in_tx: Some(in_tx),
      out_rx: Some(out_rx),
      ack_rx: Some(ack_rx),
      credit_tx,
      pending_credit_bytes: 0,
      _handle: Some(handle),
      in_slots: layout.in_slots,
      in_byte_budget: layout.in_byte_budget,
      in_flight_chunks: 0,
      in_flight_in_bytes: 0,
      saw_terminal: false,
      aborted: false,
    },
  ))
}

/// Allocates bounded channels and spawns [`DedicatedInflateRunner`] on `worker`, constructing
/// [`RawPackReader`] directly on the helper thread via [`InflateRunnerInit::Fresh`] so its zlib
/// inflater stays in the helper thread's own O(1) TLS cache.
async fn try_start_dedicated_pump(
  worker: crate::bulk_pool::DedicatedWorker,
  (format, admission_limit, compressed_budget, batch_cap): (ObjectFormat, u64, u64, u64),
  layout: InflatePumpLayout,
) -> Option<RawInflatePump> {
  let (init_tx, dedicated) = prepare_dedicated_pump(worker, batch_cap, layout).await?;
  let init = InflateRunnerInit::Fresh {
    format,
    admission_limit,
    compressed_budget,
  };
  init_tx.try_send(init).ok()?;
  Some(RawInflatePump(Some(dedicated)))
}

/// Parked dedicated OS-thread raw packfile inflate runner with explicit output byte-credit
/// backpressure bounding live inflated bytes strictly within `out_byte_budget`.
struct DedicatedInflateRunner {
  reader: RawPackReader,
  batch: RawBatch,
  batch_cap: u64,
  out_byte_budget: u64,
  inflight_out_bytes: u64,
  out_tx: slates_rt::sync::Sender<InflateEvent>,
  credit_rx: slates_rt::sync::ChannelReceiver<u64>,
}

impl DedicatedInflateRunner {
  /// Loops receiving raw pack chunks until pack completion, refusal, or channel disconnect.
  fn run(
    &mut self,
    mut in_rx: slates_rt::sync::ChannelReceiver<InflateIn>,
    ack_tx: slates_rt::sync::Sender<u64>,
  ) {
    while let Ok(msg) = in_rx.blocking_recv() {
      match msg {
        InflateIn::Chunk(bytes) => {
          let len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
          if !self.process_chunk(&bytes) {
            return;
          }
          drop(bytes);
          if ack_tx.try_send(len).is_err() {
            return;
          }
        }
        InflateIn::Eof => {
          let _ = ack_tx.try_send(0);
          self.finish_eof();
          return;
        }
      }
    }
  }

  /// Drains all already-returned output byte credits without blocking.
  fn drain_credits(&mut self) {
    while let Ok(Some(returned)) = self.credit_rx.try_recv() {
      self.inflight_out_bytes = self.inflight_out_bytes.saturating_sub(returned);
    }
  }

  /// Blocks until one output byte credit returns from Shard 0; returns `false` if Shard 0 dropped.
  fn wait_for_credit(&mut self) -> bool {
    let Ok(returned) = self.credit_rx.blocking_recv() else {
      return false;
    };
    self.inflight_out_bytes = self.inflight_out_bytes.saturating_sub(returned);
    self.drain_credits();
    true
  }

  /// Sends `self.batch` to Shard 0 and accounts its `payload_bytes` against `inflight_out_bytes`.
  fn send_batch(&mut self) -> bool {
    if self.batch.is_empty() {
      return true;
    }
    let full = core::mem::take(&mut self.batch);
    let batch_bytes = full.payload_bytes;
    if self
      .out_tx
      .blocking_send(InflateEvent::Batch(full))
      .is_err()
    {
      return false;
    }
    self.inflight_out_bytes = self.inflight_out_bytes.saturating_add(batch_bytes);
    self.drain_credits();
    true
  }

  /// Inflates one received pack chunk while strictly obeying output byte credits.
  fn process_chunk(&mut self, bytes: &[u8]) -> bool {
    let mut pos = 0usize;
    while pos < bytes.len() {
      self.drain_credits();
      if self.inflight_out_bytes > 0
        && self
          .inflight_out_bytes
          .saturating_add(self.batch.payload_bytes)
          >= self.out_byte_budget
      {
        if !self.wait_for_credit() {
          return false;
        }
        continue;
      }
      let remaining_out = self.out_byte_budget.saturating_sub(self.inflight_out_bytes);
      let step_cap = if self.inflight_out_bytes == 0 {
        self.batch_cap
      } else {
        self.batch_cap.min(remaining_out.max(1))
      };
      let allow_over_cap = self.inflight_out_bytes == 0;
      let slice = bytes.get(pos..).unwrap_or_default();
      match self
        .reader
        .read_raw_bounded(slice, &mut self.batch, step_cap, allow_over_cap)
      {
        Ok(step) => {
          pos = pos.saturating_add(step.consumed);
          if !self.handle_raw_status(step.status) {
            return false;
          }
          if step.status == RawStatus::NeedMore {
            self.drain_credits();
            return true;
          }
        }
        Err((at, refusal)) => {
          if self.send_batch() {
            let _ = self.out_tx.blocking_send(InflateEvent::Failed(at, refusal));
          }
          return false;
        }
      }
    }
    self.drain_credits();
    true
  }

  /// Handles one [`RawStatus`] step inside [`Self::process_chunk`].
  fn handle_raw_status(&mut self, status: RawStatus) -> bool {
    match status {
      RawStatus::NeedMore => true,
      RawStatus::BatchFull => {
        if !self.batch.is_empty() {
          self.send_batch()
        } else {
          self.wait_for_credit()
        }
      }
      RawStatus::Done { checksum, at } => {
        if self.send_batch() {
          let _ = self
            .out_tx
            .blocking_send(InflateEvent::Done { checksum, at });
        }
        false
      }
    }
  }

  /// Flushes any trailing partial batch and emits the EOF terminal event.
  fn finish_eof(&mut self) {
    if !self.send_batch() {
      return;
    }
    let terminal = match self.reader.finish_eof() {
      Ok((checksum, at)) => InflateEvent::Done { checksum, at },
      Err((at, refusal)) => InflateEvent::Failed(at, refusal),
    };
    let _ = self.out_tx.blocking_send(terminal);
  }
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

/// Reply sent from a persistent remote shard delta worker back to [`DeltaForestPool`].
enum RemoteDeltaReply {
  Done(RemoteDeltaDone),
  Aborted { worker_idx: usize },
}

/// RAII guard for [`run_delta_worker`]: constructed before `async move` so `Drop` emits
/// [`RemoteDeltaReply::Aborted`] on any abnormal exit — unpolled `Control::Spawn` drop
/// (`SlabFull`/`shutting_down`), `.await` cancellation, or unwind — while staying silent on clean
/// channel closure (`clean_exit == true`).
struct RemoteDeltaWorkerGuard {
  worker_idx: usize,
  out_tx: slates_rt::sync::Sender<RemoteDeltaReply>,
  clean_exit: bool,
}

impl Drop for RemoteDeltaWorkerGuard {
  fn drop(&mut self) {
    if !self.clean_exit {
      let _ = self.out_tx.try_send(RemoteDeltaReply::Aborted {
        worker_idx: self.worker_idx,
      });
    }
  }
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

/// RAII self-reporting guard for one [`DeltaTreeTask`] dispatched onto [`crate::bulk_pool`]:
/// marks the executing helper stopping before emitting `Aborted` on panic unwind.
struct BulkDeltaGuard {
  tree_idx: usize,
  task: Option<DeltaTreeTask>,
  reply_tx: Option<slates_rt::sync::Sender<BulkDeltaReply>>,
  worker_idx: Option<usize>,
  worker_token: Option<crate::bulk_pool::WorkerStopToken>,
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
      worker_token: None,
    };
    Box::new(move |worker_idx, stop_token| guard.run(worker_idx, stop_token))
  }

  fn run(mut self, worker_idx: usize, stop_token: crate::bulk_pool::WorkerStopToken) {
    self.worker_idx = Some(worker_idx);
    let Some(task) = self.task.take() else {
      return;
    };
    self.worker_token = Some(stop_token);
    let verified = slates_git::receive::verify_delta_tree(task);
    self.worker_token = None;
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
    let task = self.task.take();
    if task.is_none()
      && let Some(token) = self.worker_token.take()
    {
      token.mark_stopping();
    }
    let _ = tx.try_send(BulkDeltaReply::Aborted {
      worker_idx: self.worker_idx,
      tree_idx: self.tree_idx,
      task,
    });
  }
}

/// Bounded channel slot for one persistent remote-shard delta worker.
struct DeltaRemoteSlot {
  worker_idx: usize,
  in_tx: slates_rt::sync::Sender<RemoteDeltaTask>,
  in_flight: usize,
  in_flight_weight: u64,
  dead: bool,
}

/// Persistent cooperative remote-shard delta worker paced by [`VerifyWorkerPace`] (R9), setting
/// `guard.clean_exit = true` only on clean channel closure so any abnormal cancellation or unwind
/// emits `Aborted`.
async fn run_delta_worker(
  mut guard: RemoteDeltaWorkerGuard,
  mut in_rx: slates_rt::sync::ChannelReceiver<RemoteDeltaTask>,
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
          guard.clean_exit = true;
          return;
        };
        pace.reset();
        task
      }
      Err(_) => {
        guard.clean_exit = true;
        return;
      }
    };
    let weight = task.task.weight.max(1);
    let verified = slates_git::receive::verify_delta_tree(task.task);
    processed_any = true;
    let done = RemoteDeltaDone {
      worker_idx: guard.worker_idx,
      tree_idx: task.tree_idx,
      weight,
      verified,
    };
    if let Err(err) = guard.out_tx.try_send(RemoteDeltaReply::Done(done)) {
      if matches!(err, slates_rt::sync::SyncError::Closed(_)) {
        guard.clean_exit = true;
      }
      return;
    }
  }
}

/// Builds one boxed remote delta worker future owning its [`RemoteDeltaWorkerGuard`] outside the
/// `async move` block so dropping an unpolled future still emits [`RemoteDeltaReply::Aborted`].
fn build_delta_worker_future(
  worker_idx: usize,
  in_rx: slates_rt::sync::ChannelReceiver<RemoteDeltaTask>,
  out_tx: slates_rt::sync::Sender<RemoteDeltaReply>,
  quantum_ns: u64,
) -> Pin<Box<dyn Future<Output = ()> + Send>> {
  let guard = RemoteDeltaWorkerGuard {
    worker_idx,
    out_tx,
    clean_exit: false,
  };
  Box::pin(async move {
    run_delta_worker(guard, in_rx, quantum_ns).await;
  })
}

/// Spawns one cooperative [`run_delta_worker`] task on remote `shard`.
fn spawn_delta_worker_slot(
  shard: u16,
  worker_idx: usize,
  out_tx: slates_rt::sync::Sender<RemoteDeltaReply>,
  quantum_ns: u64,
) -> Option<DeltaRemoteSlot> {
  let (in_tx, in_rx) = slates_rt::sync::channel::<RemoteDeltaTask>(DELTA_REMOTE_CREDITS).ok()?;
  let task = slates_rt::task::SpawnRequest::new(
    build_delta_worker_future(worker_idx, in_rx, out_tx, quantum_ns),
    None,
  );
  if slates_rt::registry::send_control(shard, slates_rt::control::Control::Spawn(Box::new(task)))
    .is_err()
  {
    return None;
  }
  Some(DeltaRemoteSlot {
    worker_idx,
    in_tx,
    in_flight: 0,
    in_flight_weight: 0,
    dead: false,
  })
}

/// Parallel (`BulkPool` parked helpers + remote spinning shards) delta-forest executor for Pass 2A
/// (`OFS_DELTA`) and Pass 2B (`REF_DELTA` + thin-pack external bases), streaming each completed
/// tree back immediately upon completion for zero head-of-line buffering while callers enforce
/// deterministic `min-offset` refusal and `fsck` precedence (R2, R8, R9).
#[derive(Default)]
pub(super) struct DeltaForestPool {
  remotes: Vec<DeltaRemoteSlot>,
  remote_rx: Option<slates_rt::sync::ChannelReceiver<RemoteDeltaReply>>,
  bulk_tx: Option<slates_rt::sync::Sender<BulkDeltaReply>>,
  bulk_rx: Option<slates_rt::sync::ChannelReceiver<BulkDeltaReply>>,
  bulk_busy: Vec<bool>,
  bulk_seen: Vec<bool>,
  bulk_in_flight: usize,
  bulk_offloaded: u64,
  bulk_preferred: Option<usize>,
  initialized: bool,
  /// Sticky non-vacuity marker set once [`Self::ensure_workers`] runs and preserved across
  /// [`Self::shutdown`] so tests can verify a push never spawned delta workers even after teardown.
  ever_initialized: bool,
  aborted: bool,
  quantum_ns: u64,
  pending: VecDeque<(usize, DeltaTreeTask)>,
  ready: VecDeque<(usize, VerifiedDeltaTree)>,
  next_tree_id: usize,
}

impl DeltaForestPool {
  /// Whether [`Self::ensure_workers`] has already initialized this pool.
  pub(super) fn is_initialized(&self) -> bool {
    self.initialized
  }

  /// Whether [`Self::ensure_workers`] ever initialized this pool (preserved across [`Self::shutdown`]).
  #[cfg(test)]
  pub(super) fn ever_initialized(&self) -> bool {
    self.ever_initialized
  }

  /// Lazily initializes `BulkPool` + remote-shard delta workers for this push and returns the
  /// active parallel worker slot count (`>= 1` including owner-shard fallback).
  pub(super) fn ensure_ready(&mut self, meta: &DispatchMeta) -> usize {
    self.ensure_workers(meta);
    self.parallel_worker_count().max(1)
  }

  /// Lazily initializes `BulkPool` + remote-shard delta workers for this push.
  fn ensure_workers(&mut self, meta: &DispatchMeta) {
    if self.initialized {
      return;
    }
    self.initialized = true;
    self.ever_initialized = true;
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
    // Derived: each remote delta worker can buffer at most `DELTA_REMOTE_CREDITS` `Done` replies
    // plus `REMOTE_ABORT_SLACK` (`1`) terminal `Aborted` reply on abnormal drop (R3).
    let cap = remote
      .len()
      .saturating_mul(DELTA_REMOTE_CREDITS.saturating_add(REMOTE_ABORT_SLACK))
      .max(1);
    let Ok((out_tx, out_rx)) = slates_rt::sync::channel::<RemoteDeltaReply>(cap) else {
      return;
    };
    for (worker_idx, shard) in remote.into_iter().enumerate() {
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
    self.aborted = false;
  }

  /// Number of live parallel worker slots (`BulkPool` + non-dead remote shards).
  pub(super) fn parallel_worker_count(&self) -> usize {
    let live_remotes = self.remotes.iter().filter(|slot| !slot.dead).count();
    self.bulk_busy.len().saturating_add(live_remotes)
  }

  /// Number of un-dispatched delta trees queued in `self.pending`.
  pub(super) fn pending_len(&self) -> usize {
    self.pending.len()
  }

  /// Whether any delta tree is pending, executing on a worker, or ready to settle.
  pub(super) fn has_work(&self) -> bool {
    !self.ready.is_empty() || self.total_in_flight() > 0 || !self.pending.is_empty()
  }

  /// Enqueues one [`DeltaTreeTask`] progressively onto the pool, returning its monotonic `tree_id`.
  pub(super) fn enqueue_one(&mut self, meta: &DispatchMeta, task: DeltaTreeTask) -> usize {
    self.ensure_workers(meta);
    let id = self.next_tree_id;
    self.next_tree_id = self.next_tree_id.saturating_add(1);
    self.pending.push_back((id, task));
    self.pump();
    id
  }

  /// Non-blockingly drains completed delta trees and pops one ready `(tree_id, VerifiedDeltaTree)`
  /// for immediate owner-shard settlement while keeping workers continuously fed. Returns `Err(())`
  /// if any in-flight worker channel closed or aborted without returning its task.
  pub(super) fn try_pop_ready_tree(&mut self) -> Result<Option<(usize, VerifiedDeltaTree)>, ()> {
    self.pump();
    if self.aborted {
      return Err(());
    }
    let Some(ready) = self.ready.pop_front() else {
      return Ok(None);
    };
    self.pump();
    if self.aborted {
      return Err(());
    }
    Ok(Some(ready))
  }

  /// Total active tasks currently running across `BulkPool` and remote shards.
  fn total_in_flight(&self) -> usize {
    let remote = self
      .remotes
      .iter()
      .fold(0usize, |acc, slot| acc.saturating_add(slot.in_flight));
    remote.saturating_add(self.bulk_in_flight)
  }

  /// Handles closure of `self.remote_rx`, clearing remote slots (zeroing remote in-flight) and
  /// flagging `self.aborted` if any remote tree was in flight.
  fn close_remote_channel(&mut self) {
    let had_in_flight = self.remotes.iter().any(|slot| slot.in_flight > 0);
    self.remote_rx = None;
    self.remotes.clear();
    if had_in_flight {
      self.aborted = true;
    }
  }

  /// Handles closure of `self.bulk_rx`, zeroing `bulk_in_flight` and flagging `self.aborted` if
  /// any bulk delta tree was in flight so the pool never deadlocks awaiting `remote_rx`.
  fn close_bulk_channel(&mut self) {
    let had_in_flight = self.bulk_in_flight > 0;
    self.bulk_rx = None;
    self.bulk_tx = None;
    self.bulk_busy.clear();
    self.bulk_in_flight = 0;
    if had_in_flight {
      self.aborted = true;
    }
  }

  /// Non-blockingly drains completed delta trees and refills idle `BulkPool` and remote workers
  /// while bounding `self.ready` to at most `parallel_worker_count().max(2)` completed trees so
  /// worker outputs never pile up ahead of Shard 0 settlement (Banned #8).
  fn pump(&mut self) {
    self.drain_ready();
    if self.aborted {
      return;
    }
    let ready_cap = self.parallel_worker_count().max(VERIFY_WORKER_CREDITS);
    if self.ready.len() >= ready_cap {
      return;
    }
    self.dispatch_bulk();
    if !self.aborted {
      self.dispatch_remotes();
    }
  }

  /// Drains ready remote and `BulkPool` completions without parking.
  fn drain_ready(&mut self) {
    while let Some(rx) = self.remote_rx.as_mut() {
      match rx.try_recv() {
        Ok(Some(reply)) => self.apply_remote_reply(reply),
        Ok(None) => break,
        Err(_) => {
          self.close_remote_channel();
          break;
        }
      }
    }
    while let Some(rx) = self.bulk_rx.as_mut() {
      match rx.try_recv() {
        Ok(Some(reply)) => self.apply_bulk_reply(reply),
        Ok(None) => break,
        Err(_) => {
          self.close_bulk_channel();
          break;
        }
      }
    }
  }

  fn remote_slot_mut(&mut self, worker_idx: usize) -> Option<&mut DeltaRemoteSlot> {
    self
      .remotes
      .iter_mut()
      .find(|slot| slot.worker_idx == worker_idx)
  }

  fn apply_remote_reply(&mut self, reply: RemoteDeltaReply) {
    match reply {
      RemoteDeltaReply::Done(done) => self.apply_remote_done(done),
      RemoteDeltaReply::Aborted { worker_idx } => {
        if let Some(worker) = self.remote_slot_mut(worker_idx) {
          worker.dead = true;
          let had_in_flight = worker.in_flight > 0;
          worker.in_flight = 0;
          worker.in_flight_weight = 0;
          if had_in_flight {
            self.aborted = true;
          }
        }
      }
    }
  }

  fn apply_remote_done(&mut self, done: RemoteDeltaDone) {
    if let Some(worker) = self.remote_slot_mut(done.worker_idx) {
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
        } else {
          self.aborted = true;
        }
      }
    }
  }

  fn dispatch_bulk(&mut self) {
    let Some(reply_tx) = self.bulk_tx.clone() else {
      return;
    };
    let cap = self.bulk_busy.len();
    while !self.aborted
      && self.bulk_in_flight < cap
      && crate::bulk_pool::has_eligible_worker(&self.bulk_busy)
    {
      let Some((tree_idx, task)) = self.pending.pop_front() else {
        break;
      };
      let callback = BulkDeltaGuard::into_callback(tree_idx, task, reply_tx.clone());
      self.bulk_in_flight = self.bulk_in_flight.saturating_add(1);
      if let Some(worker_idx) = crate::bulk_pool::try_dispatch_callback(
        self.bulk_preferred.take(),
        &self.bulk_busy,
        callback,
      ) {
        if let Some(busy) = self.bulk_busy.get_mut(worker_idx) {
          *busy = true;
        }
      } else {
        self.drain_ready();
        break;
      }
    }
  }

  fn lightest_remote(&self) -> Option<usize> {
    self
      .remotes
      .iter()
      .enumerate()
      .filter(|(_, worker)| !worker.dead && worker.in_flight < DELTA_REMOTE_CREDITS)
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
          let closed = matches!(err, slates_rt::sync::SyncError::Closed(_));
          let back = unpack_send_error(err);
          self.pending.push_front((back.tree_idx, back.task));
          if closed {
            worker.dead = true;
            if worker.in_flight > 0 {
              worker.in_flight = 0;
              worker.in_flight_weight = 0;
              self.aborted = true;
              break;
            }
            continue;
          }
          break;
        }
      }
    }
  }

  /// Awaits and returns the next completed `(tree_id, VerifiedDeltaTree)` immediately upon
  /// completion so the owner shard overlaps settlement continuously with all parallel workers
  /// while keeping live result memory bounded to `O(workers)` (falling back cooperatively inline
  /// when zero parallel workers exist, R8). Returns `Err(())` if any worker channel closed or
  /// aborted while tasks were in flight (zero silent drops or deadlocks).
  pub(super) async fn next_tree(&mut self) -> Result<Option<(usize, VerifiedDeltaTree)>, ()> {
    if self.aborted {
      return Err(());
    }
    if !self.has_work() {
      return Ok(None);
    }
    let mut pace = VerifyWorkerPace::new(self.quantum_ns);
    loop {
      self.pump();
      if self.aborted {
        return Err(());
      }
      if let Some(ready) = self.ready.pop_front() {
        self.pump();
        return if self.aborted {
          Err(())
        } else {
          Ok(Some(ready))
        };
      }
      if self.total_in_flight() == 0 {
        let Some((tree_id, task)) = self.pending.pop_front() else {
          return Ok(None);
        };
        let verified = slates_git::receive::verify_delta_tree(task);
        pace.maybe_yield().await;
        return Ok(Some((tree_id, verified)));
      }
      match recv_either_opt(&mut self.remote_rx, &mut self.bulk_rx).await {
        EitherRecv::First(Ok(reply)) => self.apply_remote_reply(reply),
        EitherRecv::First(Err(_)) => self.close_remote_channel(),
        EitherRecv::Second(Ok(reply)) => self.apply_bulk_reply(reply),
        EitherRecv::Second(Err(_)) => self.close_bulk_channel(),
        EitherRecv::NoneActive => return Err(()),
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
    let workers = workers
      .into_iter()
      .enumerate()
      .map(|(worker_idx, slot)| VerifyRemoteSlot {
        worker_idx,
        in_tx: slot.in_tx,
        in_flight: slot.in_flight,
        in_flight_weight: slot.in_flight_weight,
        dead: false,
      })
      .collect();
    Self {
      workers,
      out_rx: Some(VerifyOutRx::Test(out_rx)),
      bulk_tx: None,
      bulk_rx: None,
      bulk_busy: Vec::new(),
      bulk_seen: Vec::new(),
      bulk_in_flight: 0,
      bulk_offloaded: 0,
      bulk_preferred: None,
      initialized: true,
      ever_initialized: true,
      aborted: false,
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
    Answering, InflateTurn, PUSH_BULK_POOL_MAX_WORKERS, PUSH_BULK_POOL_TASKS,
    PUSH_COMPRESSED_ROOT_HITS, PUSH_DEDICATED_INFLATE_USED, PUSH_PARALLEL_DELTA_OBJECTS,
    PUSH_PARALLEL_DELTA_TREES, PUSH_RAW_ROOT_FALLBACKS, ReceivePack, Unpresented,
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
        // Every allowed dedicated slot (all `max_dedicated_workers(worker_count())`) must be
        // immediately reclaimable after drop, proving zero leaked reservations and enforcing cap.
        let cap = crate::bulk_pool::max_dedicated_workers(crate::bulk_pool::worker_count());
        let mut held = Vec::with_capacity(cap);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        for _ in 0..cap {
          let claimed = loop {
            if let Some(worker) = crate::bulk_pool::try_reserve_dedicated() {
              break Some(worker);
            }
            if std::time::Instant::now() >= deadline {
              break None;
            }
            slates_rt::futures::yield_now().await;
          };
          if let Some(worker) = claimed {
            held.push(worker);
          }
        }
        let extra_refused = crate::bulk_pool::try_reserve_dedicated().is_none();
        let reclaimed = held.len() == cap && extra_refused;
        drop(held);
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

  /// Shape: the object names in the first file of the push whose turns are taken, 128 KiB of them: they
  /// do not deflate, so the pack is past the bytes that take it to a helper (64 KiB at most) before its end.
  const TURN_NAMES: u32 = 6_554;

  /// Shape: the zeros in that push's last file, 4 MiB: a few kilobytes deflated, which the helper is
  /// milliseconds inflating once the shard has handed over the pack's last bytes.
  const TURN_ZEROS: usize = 4 << 20;

  /// Hands `req` whole to a push of `repo` with no end of input, then takes turns of its pack read
  /// beside the shard until none is left, every other one given up at once: whether the push was then
  /// read whole and checked, the turns given up, and what it was answered.
  async fn drive_interrupted_push(repo: RepositoryId, req: Vec<u8>) -> (bool, u64, Received) {
    let mut lender = crate::vcs_http::git::ThisShard;
    let mut push = crate::state::with_state(|state| {
      ReceivePack::start(state, (&owner(), repo), false, &mut Vec::new(), Unpresented)
        .expect("start")
    })
    .expect("state");
    let mut checked = false;
    for piece in req.chunks(16 * 1024) {
      checked = push
        .input_pipelined(&mut lender, piece)
        .await
        .expect("lend")
        .expect("input_pipelined");
    }
    let (mut turns, mut given_up) = (0u64, 0u64);
    while push.is_inflating() {
      let give_up = turns.is_multiple_of(2);
      turns += 1;
      let interrupted = core::future::poll_fn(|_| {
        if give_up {
          std::task::Poll::Ready(())
        } else {
          std::task::Poll::Pending
        }
      });
      match push
        .inflate_turn(&mut lender, interrupted)
        .await
        .expect("lend")
        .expect("inflate_turn")
      {
        InflateTurn::Taken(read) => checked = read,
        InflateTurn::Interrupted(()) => given_up += 1,
      }
    }
    while push.is_resolving() {
      push
        .resolve_step_pipelined(&mut lender)
        .await
        .expect("lend")
        .expect("resolve_step_pipelined");
    }
    (checked, given_up, answer_push(&mut push).await)
  }

  /// A-983's turns (`ReceivePack::inflate_turn`; §4.3, a wait dropped loses nothing). Do: on a
  /// daemon with bulk helpers, hand the driver a whole push whose last blob a helper is long at,
  /// never end its input, and take turns of the pack until none is left, every other turn's wait
  /// given up at its first look. Expect: the push read whole and checked with no end of input told,
  /// waits given up on the way where a helper read the pack, and its ref created.
  #[test]
  fn a_pack_read_beside_the_shard_ends_by_turns_whose_waits_were_given_up() {
    let store = crate::test_store::TestStore::start("a983-turns");
    let handle = store.handle();
    let daemon = crate::daemon::audit_daemon_of_configured(1, move |config| {
      config.vcs_disk = Some(handle);
    });
    crate::test_store::keep_landed(&daemon);
    let repo = make_repo(&daemon, "a983-turns");
    let zeros = vec![0u8; TURN_ZEROS];
    let names: Vec<u8> = (0..TURN_NAMES)
      .flat_map(|n| {
        slates_git::object_name::name_of(ObjectFormat::Sha1, Kind::Blob, &n.to_be_bytes())
          .expect("named")
          .as_bytes()
          .to_vec()
      })
      .collect();
    let name = |kind, bytes: &[u8]| {
      slates_git::object_name::name_of(ObjectFormat::Sha1, kind, bytes).expect("named")
    };
    let mut tree = b"100644 names\0".to_vec();
    tree.extend_from_slice(name(Kind::Blob, &names).as_bytes());
    tree.extend_from_slice(b"100644 zeros\0");
    tree.extend_from_slice(name(Kind::Blob, &zeros).as_bytes());
    let commit = format!(
      "tree {}\nauthor A <a@example.com> 1700000000 +0000\n\
       committer A <a@example.com> 1700000000 +0000\n\nturns\n",
      name(Kind::Tree, &tree)
    )
    .into_bytes();
    let objects = [
      (Kind::Commit, commit.as_slice()),
      (Kind::Tree, tree.as_slice()),
      (Kind::Blob, names.as_slice()),
      (Kind::Blob, zeros.as_slice()),
    ];
    let pack = slates_git::pack::of_whole(ObjectFormat::Sha1, objects.into_iter()).expect("pack");
    let tip = name(Kind::Commit, &commit).to_string();
    let req = build_request("", &tip, b"refs/heads/main", &pack);
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    crate::daemon::observe_first(&daemon, move |_| {
      let task = slates_rt::futures::spawn(async move {
        let _ = tx.send(drive_interrupted_push(repo, req).await);
      })
      .expect("spawn");
      slates_rt::futures::detach(task).expect("detach");
    });
    let driven = crate::test_patience::recv_from_daemon(&rx, &daemon);
    let helpers = crate::daemon::observe_first(&daemon, |_| {
      crate::bulk_pool::max_dedicated_workers(crate::bulk_pool::worker_count())
    });
    daemon.stop();
    let (checked, given_up, received) = driven.expect("the push driven while the daemon stepped");
    assert!(checked, "read whole and checked with no end of input");
    assert!(
      given_up > 0 || helpers == 0,
      "waits were given up while one of {helpers} helpers read the pack"
    );
    assert!(
      matches!(received.outcomes.as_slice(), [Outcome::Ok(_)]),
      "the ref created: {received:?}"
    );
  }

  /// Builds a valid packfile containing `count` zero-filled blobs of `blob_size` bytes each
  /// compressed with real `flate2` DEFLATE (`slates_git::pack::of_whole_placed`), producing a
  /// genuine high-ratio zip-bomb pattern (tiny compressed stream, large uncompressed expansion).
  fn build_zero_blob_zip_pack(count: u32, blob_size: usize) -> Vec<u8> {
    let payload = vec![0u8; blob_size];
    let (pack, _) = slates_git::pack::of_whole_placed(
      ObjectFormat::Sha1,
      (0..count).map(|_| (Kind::Blob, payload.as_slice())),
    )
    .expect("deflate zip-bomb pack");
    pack
  }

  /// Records one drained [`RawBatch`] from `pump` and returns its output byte credit.
  fn record_pump_batch(
    pump: &mut super::RawInflatePump,
    batch: slates_git::unpack::RawBatch,
    (batches, entries, total_bytes): (&mut usize, &mut usize, &mut usize),
  ) {
    let bytes = batch.payload_bytes;
    *batches += 1;
    *entries += batch.entries.len();
    *total_bytes += batch.entries.iter().map(|e| e.payload.len()).sum::<usize>();
    pump.return_batch_credit(bytes);
  }

  /// Consumes one [`PumpWait`] event, returning `true` if the stream reached a terminal state.
  fn apply_pump_wait(
    pump: &mut super::RawInflatePump,
    wait: super::PumpWait,
    counters: (&mut usize, &mut usize, &mut usize, &mut bool),
  ) -> bool {
    use super::{InflateEvent, PumpWait};

    let (batches, entries, total_bytes, done_ok) = counters;
    match wait {
      PumpWait::InputSlotFree => false,
      PumpWait::Event(InflateEvent::Batch(batch)) => {
        record_pump_batch(pump, batch, (batches, entries, total_bytes));
        false
      }
      PumpWait::Event(InflateEvent::Done { .. }) => {
        *done_ok = true;
        true
      }
      PumpWait::Closed | PumpWait::Aborted => true,
      PumpWait::Event(InflateEvent::Failed(at, r)) => panic!("unexpected failure at {at}: {r:?}"),
    }
  }

  /// Observable summary returned by [`run_single_chunk_pump_session`].
  struct SingleChunkPumpResult {
    batches: usize,
    entries: usize,
    total_bytes: usize,
    done_ok: bool,
    dedicated: bool,
  }

  /// Drives one full [`RawInflatePump`] session on a single compressed pack chunk and returns
  /// its batch/entry/byte totals, completion status, and whether a dedicated helper ran it.
  async fn run_single_chunk_pump_session(
    pack: &[u8],
    admission_limit: u64,
    window_budget: u64,
    batch_cap: u64,
  ) -> SingleChunkPumpResult {
    use super::RawInflatePump;

    let (mut pump, dedicated) = RawInflatePump::start(
      ObjectFormat::Sha1,
      admission_limit,
      0,
      window_budget,
      batch_cap,
      0,
    )
    .await;
    let mut batches = 0usize;
    let mut entries = 0usize;
    let mut total_bytes = 0usize;
    let mut done_ok = false;
    let mut pushed_chunk = false;
    let mut pushed_eof = false;
    while !done_ok {
      if !pushed_chunk && pump.try_push_chunk(pack) {
        pushed_chunk = true;
      }
      if pushed_chunk && !pushed_eof && pump.try_push_eof() {
        pushed_eof = true;
      }
      let wait = pump.wait_next().await;
      if apply_pump_wait(
        &mut pump,
        wait,
        (&mut batches, &mut entries, &mut total_bytes, &mut done_ok),
      ) {
        break;
      }
    }
    SingleChunkPumpResult {
      batches,
      entries,
      total_bytes,
      done_ok,
      dedicated,
    }
  }

  /// Exercises pull-driven `RawInflatePump::Inline` on `pack` and asserts bounded batching.
  fn assert_inline_zip_bomb_bounded(pack: &[u8], window_budget: u64, batch_cap: u64) {
    use super::{InflateEvent, RawInflatePump, TryInflateRecv, derive_inflate_pump_layout};

    let layout = derive_inflate_pump_layout(window_budget, batch_cap);
    let mut inline =
      RawInflatePump::new_inline(ObjectFormat::Sha1, 1 << 20, 0, layout, batch_cap, 0);
    assert!(inline.try_push_chunk(pack));
    assert!(inline.try_push_eof());
    let mut inline_batches = 0usize;
    let mut inline_entries = 0usize;
    let mut saw_done = false;
    loop {
      match inline.try_recv_event() {
        TryInflateRecv::Event(InflateEvent::Batch(batch)) => {
          inline_batches += 1;
          inline_entries += batch.entries.len();
          assert!(
            batch.entries.len() <= 2,
            "inline batch must stay bounded to batch_cap (got {} entries)",
            batch.entries.len()
          );
        }
        TryInflateRecv::Event(InflateEvent::Done { .. }) => {
          saw_done = true;
          break;
        }
        TryInflateRecv::Event(InflateEvent::Failed(at, r)) => {
          panic!("unexpected inline failure at {at}: {r:?}");
        }
        TryInflateRecv::Empty => break,
        TryInflateRecv::Aborted => panic!("inline must not abort"),
      }
    }
    assert!(saw_done && inline_entries == 16 && inline_batches >= 8);
  }

  /// Verifies early dedicated channel close without `Done`/`Failed` surfaces `Aborted`.
  async fn check_aborted_pump_surfaces() -> bool {
    use super::{
      InflateEvent, InflateIn, PumpWait, RawInflatePump, RawInflatePumpInner, TryInflateRecv,
    };

    let (in_tx, _in_rx) = slates_rt::sync::channel_with::<InflateIn>(2, 1).unwrap();
    let (out_tx, out_rx) = slates_rt::sync::channel_with::<InflateEvent>(2, 1).unwrap();
    let (ack_tx, ack_rx) = slates_rt::sync::channel_with::<u64>(2, 1).unwrap();
    let (credit_tx, _credit_rx) = slates_rt::sync::channel_with::<u64>(2, 1).unwrap();
    drop(out_tx);
    drop(ack_tx);
    let mut aborted_pump = RawInflatePump(Some(RawInflatePumpInner::Dedicated {
      in_tx: Some(in_tx),
      out_rx: Some(out_rx),
      ack_rx: Some(ack_rx),
      credit_tx,
      pending_credit_bytes: 0,
      _handle: None,
      in_slots: 2,
      in_byte_budget: 4096,
      in_flight_chunks: 0,
      in_flight_in_bytes: 0,
      saw_terminal: false,
      aborted: false,
    }));
    matches!(aborted_pump.wait_next().await, PumpWait::Aborted)
      && matches!(aborted_pump.try_recv_event(), TryInflateRecv::Aborted)
  }

  /// R1 + R2 regression (Blockers 1 & 6):
  /// - Real DEFLATE-compressed zip-bomb pack (`pack.len() < 4 KiB` vs `>= 256 KiB` uncompressed):
  ///   (i) single compressed chunk expands to `>= 8` batches hitting `wait_for_credit()`
  ///   backpressure in both Inline and Dedicated pumps;
  ///   (ii) `out_byte_budget >= 6 * batch_cap` burst (`>= out_cap + 2` batches) completes without
  ///   deadlocking or losing output byte credits;
  ///   (iii) valid blob strictly larger than `out_byte_budget` (`<= admission_limit`) inflates
  ///   cleanly after draining prior in-flight credits;
  /// - Unexpected dedicated channel close without `Done`/`Failed` surfaces `PumpWait::Aborted`
  ///   and `TryInflateRecv::Aborted` (never silent `Closed` / false `Truncated`).
  #[test]
  fn w12_b1_r1_raw_inflate_pump_zip_bomb_bounded_and_abort_surfaces() {
    type PumpSummary = (
      SingleChunkPumpResult,
      SingleChunkPumpResult,
      SingleChunkPumpResult,
      usize,
      bool,
    );

    let pack = build_zero_blob_zip_pack(16, 16 * 1024);
    assert!(
      pack.len() < 4096,
      "zip-bomb fixture must be genuinely DEFLATE-compressed (< 4 KiB vs 256 KiB), got {} B",
      pack.len()
    );
    let burst_pack = build_zero_blob_zip_pack(32, 16 * 1024);
    assert!(
      burst_pack.len() < 4096,
      "32 x 16 KiB burst zip-bomb pack must compress < 4 KiB, got {} B",
      burst_pack.len()
    );
    let small_blob = vec![0u8; 16 * 1024];
    let huge_blob = vec![0u8; 96 * 1024];
    let (huge_pack, _) = slates_git::pack::of_whole_placed(
      ObjectFormat::Sha1,
      [
        (Kind::Blob, small_blob.as_slice()),
        (Kind::Blob, huge_blob.as_slice()),
      ]
      .into_iter(),
    )
    .expect("huge blob deflate pack");
    assert!(
      huge_pack.len() < 4096,
      "huge blob pack must compress < 4 KiB, got {} B",
      huge_pack.len()
    );
    let window_budget = 64 * 1024u64;
    let batch_cap = 20 * 1024u64;
    assert_inline_zip_bomb_bounded(&pack, window_budget, batch_cap);

    let daemon = crate::daemon::audit_daemon_of_configured(2, |_| {});
    let (tx, rx) = std::sync::mpsc::sync_channel::<PumpSummary>(1);
    crate::daemon::observe_first(&daemon, move |_| {
      let task = slates_rt::futures::spawn(async move {
        let pool_size = crate::bulk_pool::worker_count();
        let r1 = run_single_chunk_pump_session(&pack, 1 << 20, window_budget, batch_cap).await;
        let r2 = run_single_chunk_pump_session(&burst_pack, 2 << 20, 384 * 1024, 16 * 1024).await;
        let r3 = run_single_chunk_pump_session(&huge_pack, 1 << 20, window_budget, batch_cap).await;
        let saw_aborted = check_aborted_pump_surfaces().await;
        let _ = tx.send((r1, r2, r3, pool_size, saw_aborted));
      })
      .expect("spawn pump test");
      slates_rt::futures::detach(task).expect("detach");
    });
    let (r1, r2, r3, pool_size, saw_aborted) = rx
      .recv_timeout(std::time::Duration::from_secs(30))
      .expect("pump test recv");
    daemon.stop();
    if pool_size > 0 {
      assert!(
        r1.dedicated && r2.dedicated && r3.dedicated,
        "all 3 cases must run on Dedicated BulkPool helper when pool_size={pool_size} > 0: ({}, {}, {})",
        r1.dedicated,
        r2.dedicated,
        r3.dedicated
      );
    }
    assert!(
      r1.done_ok && r1.entries == 16 && r1.batches >= 8,
      "case (i) single-chunk zip-bomb: batches={} entries={} ok={}",
      r1.batches,
      r1.entries,
      r1.done_ok
    );
    assert!(
      r2.done_ok && r2.entries == 32 && r2.batches >= 16,
      "case (ii) credit-ring burst saturation: batches={} entries={} ok={}",
      r2.batches,
      r2.entries,
      r2.done_ok
    );
    assert!(
      r3.done_ok && r3.entries == 2 && r3.total_bytes == 112 * 1024,
      "case (iii) blob > out_byte_budget: entries={} bytes={} ok={}",
      r3.entries,
      r3.total_bytes,
      r3.done_ok
    );
    assert!(
      saw_aborted,
      "early channel close without terminal must surface PumpWait::Aborted"
    );
  }

  /// R1 regression (Item 12): asymmetric reply-channel closure (`bulk_rx` closed while `remote_rx`
  /// stays alive, `remote_rx` closed while `bulk_rx` stays alive, or `Aborted { task: None }`)
  /// terminates immediately with explicit failure in BOTH `DeltaForestPool` and `GitVerifyPool`
  /// without ever deadlocking.
  #[test]
  fn w12_b1_r1_delta_and_verify_pool_asymmetric_close_never_deadlocks() {
    use super::{
      BulkDeltaReply, BulkVerifyReply, DeltaForestPool, DeltaRemoteSlot, GitVerifyDone,
      GitVerifyPool, RemoteDeltaReply, RemoteDeltaTask, VerifyGroup, VerifyWorkerSlot,
    };

    let daemon = crate::daemon::audit_daemon_of_configured(2, |_| {});
    let (tx, rx) = std::sync::mpsc::sync_channel::<[bool; 5]>(1);
    crate::daemon::observe_first(&daemon, move |_| {
      let task = slates_rt::futures::spawn(async move {
        // Case 1: DeltaForestPool bulk_rx closes while remote_rx stays open with 1 in-flight each.
        let (r_in_tx, _r_in_rx) = slates_rt::sync::channel::<RemoteDeltaTask>(2).unwrap();
        let (_r_out_tx, r_out_rx) = slates_rt::sync::channel::<RemoteDeltaReply>(2).unwrap();
        let (b_tx, b_rx) = slates_rt::sync::channel_with::<BulkDeltaReply>(2, 1).unwrap();
        drop(b_tx);
        let mut dp1 = DeltaForestPool {
          remotes: vec![DeltaRemoteSlot {
            worker_idx: 0,
            in_tx: r_in_tx,
            in_flight: 1,
            in_flight_weight: 1,
            dead: false,
          }],
          remote_rx: Some(r_out_rx),
          bulk_tx: None,
          bulk_rx: Some(b_rx),
          bulk_busy: vec![true],
          bulk_seen: vec![false],
          bulk_in_flight: 1,
          initialized: true,
          ..DeltaForestPool::default()
        };
        let case1 = dp1.next_tree().await.is_err();

        // Case 2: DeltaForestPool remote_rx closes while bulk_rx stays open with 1 in-flight each.
        let (r_in_tx2, _r_in_rx2) = slates_rt::sync::channel::<RemoteDeltaTask>(2).unwrap();
        let (r_out_tx2, r_out_rx2) = slates_rt::sync::channel::<RemoteDeltaReply>(2).unwrap();
        let (_b_tx2, b_rx2) = slates_rt::sync::channel_with::<BulkDeltaReply>(2, 1).unwrap();
        drop(r_out_tx2);
        let mut dp2 = DeltaForestPool {
          remotes: vec![DeltaRemoteSlot {
            worker_idx: 0,
            in_tx: r_in_tx2,
            in_flight: 1,
            in_flight_weight: 1,
            dead: false,
          }],
          remote_rx: Some(r_out_rx2),
          bulk_tx: None,
          bulk_rx: Some(b_rx2),
          bulk_busy: vec![true],
          bulk_seen: vec![false],
          bulk_in_flight: 1,
          initialized: true,
          ..DeltaForestPool::default()
        };
        let case2 = dp2.next_tree().await.is_err();

        // Case 3: DeltaForestPool receives BulkDeltaReply::Aborted { task: None }.
        let (b_tx3, b_rx3) = slates_rt::sync::channel_with::<BulkDeltaReply>(2, 1).unwrap();
        let _ = b_tx3.try_send(BulkDeltaReply::Aborted {
          worker_idx: Some(0),
          tree_idx: 0,
          task: None,
        });
        let mut dp3 = DeltaForestPool {
          bulk_tx: Some(b_tx3),
          bulk_rx: Some(b_rx3),
          bulk_busy: vec![true],
          bulk_seen: vec![false],
          bulk_in_flight: 1,
          initialized: true,
          ..DeltaForestPool::default()
        };
        let case3 = dp3.next_tree().await.is_err();

        // Case 4: GitVerifyPool bulk_rx closes while out_rx stays open with 1 in-flight each.
        let (v_in_tx, _v_in_rx) = slates_rt::sync::channel(2).unwrap();
        let (_v_out_tx, v_out_rx) = slates_rt::sync::channel::<GitVerifyDone>(2).unwrap();
        let (vb_tx, vb_rx) = slates_rt::sync::channel_with::<BulkVerifyReply>(2, 1).unwrap();
        drop(vb_tx);
        let mut vp4 = GitVerifyPool::from_test_parts(
          vec![VerifyWorkerSlot {
            in_tx: v_in_tx,
            in_flight: 1,
            in_flight_weight: 1,
          }],
          v_out_rx,
          1_000_000,
          65_536,
        );
        vp4.bulk_rx = Some(vb_rx);
        vp4.bulk_busy = vec![true];
        vp4.bulk_in_flight = 1;
        let _ = vp4.push_test_batch(vec![VerifyGroup {
          format: ObjectFormat::Sha1,
          room: 4096,
          bytes: 16,
          objects: Vec::new(),
        }]);
        let case4 = vp4.await_front_batch(false).await.is_none();

        // Case 5: GitVerifyPool receives BulkVerifyReply::Aborted { task: None }.
        let (v_in_tx5, _v_in_rx5) = slates_rt::sync::channel(2).unwrap();
        let (_v_out_tx5, v_out_rx5) = slates_rt::sync::channel::<GitVerifyDone>(2).unwrap();
        let (vb_tx5, vb_rx5) = slates_rt::sync::channel_with::<BulkVerifyReply>(2, 1).unwrap();
        let _ = vb_tx5.try_send(BulkVerifyReply::Aborted {
          worker_idx: Some(0),
          task: None,
        });
        let mut vp5 = GitVerifyPool::from_test_parts(
          vec![VerifyWorkerSlot {
            in_tx: v_in_tx5,
            in_flight: 0,
            in_flight_weight: 0,
          }],
          v_out_rx5,
          1_000_000,
          65_536,
        );
        vp5.bulk_tx = Some(vb_tx5);
        vp5.bulk_rx = Some(vb_rx5);
        vp5.bulk_busy = vec![true];
        vp5.bulk_in_flight = 1;
        let _ = vp5.push_test_batch(vec![VerifyGroup {
          format: ObjectFormat::Sha1,
          room: 4096,
          bytes: 16,
          objects: Vec::new(),
        }]);
        let case5 = vp5.await_front_batch(false).await.is_none();

        let _ = tx.send([case1, case2, case3, case4, case5]);
      })
      .expect("spawn asymmetric close test");
      slates_rt::futures::detach(task).expect("detach");
    });
    let results = rx
      .recv_timeout(std::time::Duration::from_secs(10))
      .expect("asymmetric close test must terminate immediately without deadlocking");
    daemon.stop();
    assert_eq!(
      results,
      [true, true, true, true, true],
      "all 5 asymmetric close / Aborted(None) cases must fail cleanly without deadlocking"
    );
  }

  /// R2 regression (Blocker 1): `RawInflatePump::return_batch_credit` must never silently drop
  /// credits on `SyncError::Full` — coalescing overflow in `pending_credit_bytes` and flushing on
  /// subsequent pump operations so zero bytes of `inflight_out_bytes` ever leak.
  #[test]
  fn w12_b1_r2_raw_inflate_pump_credit_coalescing_never_drops_bytes() {
    use super::{InflateEvent, InflateIn, RawInflatePump, RawInflatePumpInner};

    let (in_tx, _in_rx) = slates_rt::sync::channel_with::<InflateIn>(2, 1).unwrap();
    let (_out_tx, out_rx) = slates_rt::sync::channel_with::<InflateEvent>(3, 1).unwrap();
    let (_ack_tx, ack_rx) = slates_rt::sync::channel_with::<u64>(2, 1).unwrap();
    let (credit_tx, mut credit_rx) = slates_rt::sync::channel_with::<u64>(2, 1).unwrap();
    let mut pump = RawInflatePump(Some(RawInflatePumpInner::Dedicated {
      in_tx: Some(in_tx),
      out_rx: Some(out_rx),
      ack_rx: Some(ack_rx),
      credit_tx,
      pending_credit_bytes: 0,
      _handle: None,
      in_slots: 2,
      in_byte_budget: 4096,
      in_flight_chunks: 0,
      in_flight_in_bytes: 0,
      saw_terminal: false,
      aborted: false,
    }));
    for _ in 0..5 {
      pump.return_batch_credit(1024);
    }
    let mut received = 0u64;
    while let Ok(Some(bytes)) = credit_rx.try_recv() {
      received += bytes;
    }
    let _ = pump.try_recv_event();
    while let Ok(Some(bytes)) = credit_rx.try_recv() {
      received += bytes;
    }
    assert_eq!(
      received, 5120,
      "return_batch_credit must never silently drop credits on SyncError::Full"
    );
  }

  /// R2 regression (Blocker 5): on a 1-shard + `BulkPool` daemon where `bulk_rx` closes cleanly
  /// (`bulk_in_flight == 0`) with `>= 2` parallel batches queued in `pending_tasks`,
  /// `await_front_batch` must execute them inline via `run_one_pending_inline` without popping
  /// into `finish_front_local` and leaking `batch.holds`.
  #[test]
  fn w12_b1_r2_verify_pool_clean_bulk_close_finishes_queued_batches_without_leaking_holds() {
    use super::{BulkVerifyReply, GitVerifyPool, VerifyGroup};

    let daemon = crate::daemon::audit_daemon_of_configured(1, |_| {});
    let (tx, rx) = std::sync::mpsc::sync_channel::<(usize, u64)>(1);
    crate::daemon::observe_first(&daemon, move |_| {
      let task = slates_rt::futures::spawn(async move {
        let initial = 1 << 20;
        let mut adm = slates_git::Admission::new(initial);
        let (bulk_tx, bulk_rx) = slates_rt::sync::channel_with::<BulkVerifyReply>(4, 1).unwrap();
        drop(bulk_tx);
        let mut pool = GitVerifyPool {
          workers: Vec::new(),
          out_rx: None,
          bulk_tx: None,
          bulk_rx: Some(bulk_rx),
          bulk_busy: vec![false],
          bulk_seen: vec![false],
          bulk_in_flight: 0,
          initialized: true,
          quantum_ns: 1_000_000,
          quantum_slice_bytes: 65_536,
          ..GitVerifyPool::default()
        };
        for batch_i in 0..2usize {
          let payload = format!("clean-bulk-close-blob-{batch_i}").into_bytes();
          let hold = adm.hold(u64::try_from(payload.len()).unwrap()).unwrap();
          let _ = pool.push_test_batch(vec![VerifyGroup {
            format: ObjectFormat::Sha1,
            room: 4096,
            bytes: u64::try_from(payload.len()).unwrap(),
            objects: vec![slates_git::unpack::Unverified {
              at: batch_i,
              offset: entry::PACK_HEADER_LEN,
              stored: u64::try_from(payload.len()).unwrap(),
              crc: 0,
              kind: Kind::Blob,
              depth: 0,
              content: payload,
              hold,
            }],
          }]);
        }
        // Trigger clean bulk_rx close (bulk_in_flight == 0 -> aborted stays false, has_parallel_workers becomes false).
        let _ = pool.try_pop_ready_front();
        let mut completed = 0usize;
        for _ in 0..2 {
          if let Some(finished) = pool.await_front_batch(false).await {
            completed += 1;
            for group in finished.verified {
              super::release_verified_group(group, &mut adm);
            }
          }
        }
        pool.clear_and_release(&mut adm);
        let _ = tx.send((completed, adm.left()));
      })
      .expect("spawn clean bulk close test");
      slates_rt::futures::detach(task).expect("detach");
    });
    let (completed, left) = rx
      .recv_timeout(std::time::Duration::from_secs(10))
      .expect("clean bulk close recv");
    daemon.stop();
    assert_eq!(completed, 2, "both queued batches must complete inline");
    assert_eq!(left, 1 << 20, "zero admission holds may be leaked");
  }

  /// Helper: builds a single-commit pack containing one blob `blob` named `name`.
  fn build_single_blob_commit_pack(
    name: &str,
    blob: &[u8],
    msg: &str,
  ) -> (Vec<u8>, ObjectId, ObjectId) {
    let format = ObjectFormat::Sha1;
    let blob_id = name_of(format, Kind::Blob, blob).unwrap();
    let mut tree = Vec::new();
    tree.extend_from_slice(b"100644 ");
    tree.extend_from_slice(name.as_bytes());
    tree.push(0);
    tree.extend_from_slice(blob_id.as_bytes());
    let tree_id = name_of(format, Kind::Tree, &tree).unwrap();
    let commit =
      format!("tree {tree_id}\nauthor a <a@b> 1 +0000\ncommitter a <a@b> 1 +0000\n\n{msg}\n")
        .into_bytes();
    let commit_id = name_of(format, Kind::Commit, &commit).unwrap();
    let (pack, _) = slates_git::pack::of_whole_placed(
      format,
      [
        (Kind::Blob, blob),
        (Kind::Tree, tree.as_slice()),
        (Kind::Commit, commit.as_slice()),
      ]
      .into_iter(),
    )
    .expect("pack");
    (pack, blob_id, commit_id)
  }

  /// Lets go of every window of `pack` on shard 0 and drops `Recent` cache for `repo`.
  fn let_go_pack_windows(
    state: &mut crate::state::ShardState,
    repo: RepositoryId,
    pack: &[u8],
  ) -> Vec<slates_vcs::ContentId> {
    let window = state
      .vcs_stores
      .content()
      .map_or(1 << 18, slates_vcs::ContentStore::window);
    let ids: Vec<slates_vcs::ContentId> =
      pack.chunks(window).map(slates_vcs::ContentId::of).collect();
    crate::vcs_store::homes::landed_pack_here(state, slates_vcs::ContentId::of(pack));
    crate::vcs_store::within_budget(state, 0, |stores| {
      let content = stores.content_mut().expect("content");
      for id in &ids {
        content.mark_landed(id);
      }
    });
    for id in &ids {
      let _ = crate::vcs_store::let_go_read(state, id);
    }
    if let Some((content, git)) = state.vcs_stores.git(repo) {
      let _ = git.repository.let_go_recent(content);
    }
    ids
  }

  /// R2 regression (Blocker 4): partial-`Away` thin pack must clear write-once `self.waits` on
  /// `OutsideExtract::Trees` so a second let-go window in a later turn is not shadowed by the
  /// stale first window.
  #[test]
  fn w12_b1_r2_thin_pack_partial_away_clears_waits_across_two_windows() {
    let store = crate::test_store::TestStore::start("w12-b1-r2-waits");
    let handle = store.handle();
    let daemon = crate::daemon::audit_daemon_of_configured(2, move |config| {
      config.vcs_disk = Some(handle);
    });
    crate::test_store::keep_landed(&daemon);
    let repo = make_repo(&daemon, "w12-b1-r2-waits-repo");

    let format = ObjectFormat::Sha1;
    let b1 = vec![b'1'; 4096];
    let b2 = vec![b'2'; 4096];
    let b3 = vec![b'3'; 4096];
    let (p1, b1_id, c1_id) = build_single_blob_commit_pack("b1.bin", &b1, "base 1");
    let (p2, b2_id, c2_id) = build_single_blob_commit_pack("b2.bin", &b2, "base 2");
    let (p3, b3_id, c3_id) = build_single_blob_commit_pack("b3.bin", &b3, "base 3");

    // Thin pack referencing B1, B2, B3 via REF_DELTA.
    let d1 = build_patch_delta(b1.len(), b"child-1-patch---");
    let d2 = build_patch_delta(b2.len(), b"child-2-patch---");
    let d3 = build_patch_delta(b3.len(), b"child-3-patch---");
    let mut t1 = b1.clone();
    t1[..16].copy_from_slice(b"child-1-patch---");
    let mut t2 = b2.clone();
    t2[..16].copy_from_slice(b"child-2-patch---");
    let mut t3 = b3.clone();
    t3[..16].copy_from_slice(b"child-3-patch---");
    let t1_id = name_of(format, Kind::Blob, &t1).unwrap();
    let t2_id = name_of(format, Kind::Blob, &t2).unwrap();
    let t3_id = name_of(format, Kind::Blob, &t3).unwrap();
    let mut tree = Vec::new();
    for (n, id) in [("c1.bin", t1_id), ("c2.bin", t2_id), ("c3.bin", t3_id)] {
      tree.extend_from_slice(b"100644 ");
      tree.extend_from_slice(n.as_bytes());
      tree.push(0);
      tree.extend_from_slice(id.as_bytes());
    }
    let tree_id = name_of(format, Kind::Tree, &tree).unwrap();
    let commit =
      format!("tree {tree_id}\nauthor a <a@b> 2 +0000\ncommitter a <a@b> 2 +0000\n\nthin\n")
        .into_bytes();
    let thin_tip = name_of(format, Kind::Commit, &commit).unwrap();
    let mut thin_pack = Vec::new();
    {
      let mut w = slates_git::pack::Writer::new(format, 5, &mut thin_pack);
      let (_, next) = write_entry(
        &mut w,
        entry::PACK_HEADER_LEN,
        Header {
          representation: Representation::RefDelta { base: b1_id },
          size: u64::try_from(d1.len()).unwrap(),
        },
        &d1,
      );
      let (_, next) = write_entry(
        &mut w,
        next,
        Header {
          representation: Representation::RefDelta { base: b2_id },
          size: u64::try_from(d2.len()).unwrap(),
        },
        &d2,
      );
      let (_, next) = write_entry(
        &mut w,
        next,
        Header {
          representation: Representation::RefDelta { base: b3_id },
          size: u64::try_from(d3.len()).unwrap(),
        },
        &d3,
      );
      let (_, next) = write_entry(
        &mut w,
        next,
        Header {
          representation: Representation::Whole(Kind::Tree),
          size: u64::try_from(tree.len()).unwrap(),
        },
        &tree,
      );
      let _ = write_entry(
        &mut w,
        next,
        Header {
          representation: Representation::Whole(Kind::Commit),
          size: u64::try_from(commit.len()).unwrap(),
        },
        &commit,
      );
      w.finish().unwrap();
    }
    let thin_req = build_request("", &thin_tip.to_string(), b"refs/heads/thin", &thin_pack);

    let (tx, rx) = std::sync::mpsc::sync_channel::<(bool, Received)>(1);
    crate::daemon::observe_first(&daemon, move |_| {
      let task = slates_rt::futures::spawn(async move {
        for (refname, tip, pack) in [
          (b"refs/heads/b1".as_slice(), c1_id, p1),
          (b"refs/heads/b2".as_slice(), c2_id, p2.clone()),
          (b"refs/heads/b3".as_slice(), c3_id, p3.clone()),
        ] {
          let req = build_request("", &tip.to_string(), refname, &pack);
          let rec = drive_full_push(repo, req).await;
          assert!(matches!(rec.outcomes[0], Outcome::Ok(_)));
        }
        // Let go P2 (W2) and P3 (W3) while leaving P1 resident.
        let _ = crate::state::with_state(|state| {
          let _ = let_go_pack_windows(state, repo, &p2);
          let _ = let_go_pack_windows(state, repo, &p3);
        });
        let mut lender = crate::vcs_http::git::ThisShard;
        let mut push = crate::state::with_state(|state| {
          ReceivePack::start(state, (&owner(), repo), false, &mut Vec::new(), Unpresented)
            .expect("start thin")
        })
        .expect("state");
        push
          .input_pipelined(&mut lender, &thin_req)
          .await
          .expect("lend")
          .expect("input");
        push
          .end_pipelined(&mut lender)
          .await
          .expect("lend")
          .expect("end");
        assert!(push.is_resolving(), "thin pack must enter State::Resolving");
        // Wave 1: extracts B1, probes away B2 (notes W2) -> StopWave -> Trees([T_B1]).
        push
          .resolve_step_pipelined(&mut lender)
          .await
          .expect("lend")
          .expect("wave 1");
        let waits_clear_after_wave1 = push.waits.peek().is_none();
        // Simulate another reader bringing W2 back while W3 remains away.
        let w2_waited = crate::state::with_state(|state| {
          let temp_waits = slates_git::away::Waits::default();
          if let Some((content, git)) = state.vcs_stores.git_ref(repo) {
            let indexed = crate::git_push::IndexedObjects::new(&git.repository, content, 1 << 20)
              .noting(&temp_waits);
            let _ = slates_git::receive::Repository::object(&indexed, &b2_id);
          }
          temp_waits.take()
        })
        .expect("state");
        let _held_w2 = crate::vcs_store::upload::brought_back_own(w2_waited).await;
        while push.is_resolving() {
          push
            .resolve_step_pipelined(&mut lender)
            .await
            .expect("lend")
            .expect("resolve step");
        }
        let rec = answer_push(&mut push).await;
        let _ = tx.send((waits_clear_after_wave1, rec));
      })
      .expect("spawn waits test");
      slates_rt::futures::detach(task).expect("detach");
    });
    let (waits_clear, rec) = rx
      .recv_timeout(std::time::Duration::from_secs(30))
      .expect("waits test recv");
    daemon.stop();
    assert!(
      waits_clear,
      "self.waits must be cleared on OutsideExtract::Trees partial-away wave"
    );
    assert!(
      matches!(rec.outcomes[0], Outcome::Ok(_)),
      "thin pack spanning two distinct let-go windows must succeed, got: {rec:?}"
    );
  }

  /// R2 regression (Blocker 2b): an expanding `OFS_DELTA` tree (`100 KiB` base -> `900 KiB`
  /// target) under tight `1.5 MiB` admission on a multi-worker daemon must compute true peak
  /// target bytes in `min_need` instead of starving to `admission.left() / W` (`PastAdmission`).
  #[test]
  fn w12_b1_r2_tight_admission_expanding_delta_tree_succeeds() {
    let store = crate::test_store::TestStore::start("w12-b1-r2-expand");
    let handle = store.handle();
    let daemon = crate::daemon::audit_daemon_of_configured(4, move |config| {
      config.vcs_disk = Some(handle);
    });
    crate::test_store::keep_landed(&daemon);
    let repo = make_repo(&daemon, "w12-b1-r2-expand-repo");

    let format = ObjectFormat::Sha1;
    let base = vec![b'x'; 100 * 1024];
    let target_len = 900 * 1024usize;
    let mut delta = Vec::new();
    slates_git::delta::write_sizes(
      slates_git::delta::Sizes {
        source: u64::try_from(base.len()).unwrap(),
        target: u64::try_from(target_len).unwrap(),
      },
      &mut delta,
    );
    for _ in 0..9 {
      slates_git::delta::write_copy(0, u64::try_from(base.len()).unwrap(), &mut delta).unwrap();
    }
    let target = vec![b'x'; target_len];
    let target_id = name_of(format, Kind::Blob, &target).unwrap();
    let mut tree = Vec::new();
    tree.extend_from_slice(b"100644 big.bin\0");
    tree.extend_from_slice(target_id.as_bytes());
    let tree_id = name_of(format, Kind::Tree, &tree).unwrap();
    let commit =
      format!("tree {tree_id}\nauthor a <a@b> 1 +0000\ncommitter a <a@b> 1 +0000\n\nexpand\n")
        .into_bytes();
    let commit_id = name_of(format, Kind::Commit, &commit).unwrap();

    let mut pack = Vec::new();
    {
      let mut w = slates_git::pack::Writer::new(format, 4, &mut pack);
      let (base_off, next) = write_entry(
        &mut w,
        entry::PACK_HEADER_LEN,
        Header {
          representation: Representation::Whole(Kind::Blob),
          size: u64::try_from(base.len()).unwrap(),
        },
        &base,
      );
      let (_, next) = write_entry(
        &mut w,
        next,
        Header {
          representation: Representation::OfsDelta { base: base_off },
          size: u64::try_from(delta.len()).unwrap(),
        },
        &delta,
      );
      let (_, next) = write_entry(
        &mut w,
        next,
        Header {
          representation: Representation::Whole(Kind::Tree),
          size: u64::try_from(tree.len()).unwrap(),
        },
        &tree,
      );
      let _ = write_entry(
        &mut w,
        next,
        Header {
          representation: Representation::Whole(Kind::Commit),
          size: u64::try_from(commit.len()).unwrap(),
        },
        &commit,
      );
      w.finish().unwrap();
    }
    let req = build_request("", &commit_id.to_string(), b"refs/heads/main", &pack);

    let (tx, rx) = std::sync::mpsc::sync_channel::<Received>(1);
    crate::daemon::observe_first(&daemon, move |_| {
      let task = slates_rt::futures::spawn(async move {
        let mut lender = crate::vcs_http::git::ThisShard;
        let mut push = crate::state::with_state(|state| {
          let mut push =
            ReceivePack::start(state, (&owner(), repo), false, &mut Vec::new(), Unpresented)
              .expect("start expand");
          push.admission = slates_git::Admission::new(1_500_000);
          push
        })
        .expect("state");
        for piece in req.chunks(16 * 1024) {
          push
            .input_pipelined(&mut lender, piece)
            .await
            .expect("lend")
            .expect("input");
        }
        push
          .end_pipelined(&mut lender)
          .await
          .expect("lend")
          .expect("end");
        while push.is_resolving() {
          push
            .resolve_step_pipelined(&mut lender)
            .await
            .expect("lend")
            .expect("resolve");
        }
        let rec = answer_push(&mut push).await;
        let _ = tx.send(rec);
      })
      .expect("spawn expand test");
      slates_rt::futures::detach(task).expect("detach");
    });
    let rec = rx
      .recv_timeout(std::time::Duration::from_secs(30))
      .expect("expand recv");
    daemon.stop();
    assert!(
      matches!(rec.outcomes[0], Outcome::Ok(_)),
      "expanding 100 KiB -> 900 KiB delta tree under 1.5 MiB admission must succeed, got: {rec:?}"
    );
  }

  /// Generates `len` deterministic pseudo-random incompressible bytes (xorshift64*).
  fn build_incompressible_bytes(len: usize, mut state: u64) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
      state ^= state >> 12;
      state ^= state << 25;
      state ^= state >> 27;
      let word = state.wrapping_mul(0x2545_f491_4f6c_dd1d).to_le_bytes();
      let take = (len - out.len()).min(word.len());
      out.extend_from_slice(&word[..take]);
    }
    out
  }

  /// Builds a pack containing an incompressible `300 KiB` `Whole` root blob + a `1 MiB`
  /// `OFS_DELTA` child blob (copying the root) + tree + commit.
  fn build_incompressible_root_expanding_pack() -> (Vec<u8>, ObjectId) {
    let format = ObjectFormat::Sha1;
    let root = build_incompressible_bytes(300 * 1024, 0x9e37_79b9_7f4a_7c15);
    let target_len = 1024 * 1024usize;
    let mut delta = Vec::new();
    slates_git::delta::write_sizes(
      slates_git::delta::Sizes {
        source: u64::try_from(root.len()).unwrap(),
        target: u64::try_from(target_len).unwrap(),
      },
      &mut delta,
    );
    let mut target = Vec::with_capacity(target_len);
    while target.len() < target_len {
      let chunk = (target_len - target.len()).min(root.len());
      slates_git::delta::write_copy(0, u64::try_from(chunk).unwrap(), &mut delta).unwrap();
      target.extend_from_slice(&root[..chunk]);
    }
    let target_id = name_of(format, Kind::Blob, &target).unwrap();
    let mut tree = Vec::new();
    tree.extend_from_slice(b"100644 big.bin\0");
    tree.extend_from_slice(target_id.as_bytes());
    let tree_id = name_of(format, Kind::Tree, &tree).unwrap();
    let commit =
      format!("tree {tree_id}\nauthor a <a@b> 1 +0000\ncommitter a <a@b> 1 +0000\n\nincomp\n")
        .into_bytes();
    let commit_id = name_of(format, Kind::Commit, &commit).unwrap();
    let mut pack = Vec::new();
    {
      let mut w = slates_git::pack::Writer::new(format, 4, &mut pack);
      let (root_off, next) = write_entry(
        &mut w,
        entry::PACK_HEADER_LEN,
        Header {
          representation: Representation::Whole(Kind::Blob),
          size: u64::try_from(root.len()).unwrap(),
        },
        &root,
      );
      let (_, next) = write_entry(
        &mut w,
        next,
        Header {
          representation: Representation::OfsDelta { base: root_off },
          size: u64::try_from(delta.len()).unwrap(),
        },
        &delta,
      );
      let (_, next) = write_entry(
        &mut w,
        next,
        Header {
          representation: Representation::Whole(Kind::Tree),
          size: u64::try_from(tree.len()).unwrap(),
        },
        &tree,
      );
      let _ = write_entry(
        &mut w,
        next,
        Header {
          representation: Representation::Whole(Kind::Commit),
          size: u64::try_from(commit.len()).unwrap(),
        },
        &commit,
      );
      w.finish().unwrap();
    }
    (pack, commit_id)
  }

  /// R3 Blocker 4 red-first regression: `ReceivePack::load_tree_root_charged` must fall back from
  /// `DeltaTreeRootBytes::Compressed` to `Raw` when `Compressed` (`zlib.len() + size + target`)
  /// exceeds remaining admission (`left + whole_compressed.held_bytes()`) while `Raw`
  /// (`size + target`) fits cleanly.
  #[test]
  fn w12_b1_r3_load_tree_root_falls_back_to_raw_for_incompressible_root_under_tight_admission() {
    let store = crate::test_store::TestStore::start("w12-b1-r3-raw-fallback");
    let handle = store.handle();
    let daemon = crate::daemon::audit_daemon_of_configured(4, move |config| {
      config.vcs_disk = Some(handle);
    });
    crate::test_store::keep_landed(&daemon);
    let repo = make_repo(&daemon, "w12-b1-r3-raw-fallback-repo");

    let (pack, commit_id) = build_incompressible_root_expanding_pack();
    let req = build_request("", &commit_id.to_string(), b"refs/heads/main", &pack);

    let (tx, rx) = std::sync::mpsc::sync_channel::<Received>(1);
    crate::daemon::observe_first(&daemon, move |_| {
      let task = slates_rt::futures::spawn(async move {
        let mut lender = crate::vcs_http::git::ThisShard;
        let mut push = crate::state::with_state(|state| {
          let mut push =
            ReceivePack::start(state, (&owner(), repo), false, &mut Vec::new(), Unpresented)
              .expect("start incompressible push");
          // Pack (307 KiB) + Raw root (300 KiB) + 1 MiB target (~1.67 MB) fits 1.8 MB;
          // Compressed root adds another 307 KiB (~1.97 MB > 1.8 MB) and must fall back to Raw.
          push.admission = slates_git::Admission::new(1_800_000);
          push
        })
        .expect("state");
        for piece in req.chunks(16 * 1024) {
          push
            .input_pipelined(&mut lender, piece)
            .await
            .expect("lend")
            .expect("input");
        }
        push
          .end_pipelined(&mut lender)
          .await
          .expect("lend")
          .expect("end");
        while push.is_resolving() {
          push
            .resolve_step_pipelined(&mut lender)
            .await
            .expect("lend")
            .expect("resolve");
        }
        let rec = answer_push(&mut push).await;
        let _ = tx.send(rec);
      })
      .expect("spawn raw fallback test");
      slates_rt::futures::detach(task).expect("detach");
    });
    let rec = rx
      .recv_timeout(std::time::Duration::from_secs(30))
      .expect("raw fallback recv");
    let raw_fallbacks = crate::daemon::observe_first(&daemon, |state| {
      state
        .refusals
        .get(PUSH_RAW_ROOT_FALLBACKS)
        .copied()
        .unwrap_or(0)
    });
    daemon.stop();
    assert!(
      matches!(rec.outcomes[0], Outcome::Ok(_)),
      "incompressible 300 KiB root + 1 MiB delta under 1.8 MB admission must fall back to Raw and succeed, got: {rec:?}"
    );
    assert!(
      raw_fallbacks >= 1,
      "tight incompressible root must exercise Raw fallback non-vacuously (raw_fallbacks={raw_fallbacks})"
    );
  }

  /// Minimal `VerifyTask` for deterministic remote-worker guard tests.
  fn make_empty_verify_task(group_idx: usize) -> super::GitVerifyTask {
    super::GitVerifyTask {
      batch_seq: 0,
      group_idx,
      group: super::VerifyGroup {
        format: ObjectFormat::Sha1,
        room: 4096,
        bytes: 1,
        objects: Vec::new(),
      },
    }
  }

  /// Minimal `RemoteDeltaTask` for deterministic remote-worker guard tests.
  fn make_empty_delta_task(tree_idx: usize) -> super::RemoteDeltaTask {
    super::RemoteDeltaTask {
      tree_idx,
      task: slates_git::unpack::DeltaTreeTask {
        format: ObjectFormat::Sha1,
        worker_admission: 4096,
        room: 4096,
        root_at: Some(0),
        root_offset: Some(12),
        root_kind: Kind::Blob,
        root_id: ObjectId::null(ObjectFormat::Sha1),
        root_depth: 0,
        root_bytes: slates_git::unpack::DeltaTreeRootBytes::Raw(Vec::new()),
        nodes: Vec::new(),
        weight: 1,
      },
    }
  }

  /// Checks (a) unpolled drop for `RemoteVerifyWorkerGuard`.
  fn assert_verify_worker_guard_unpolled_drop() {
    use super::{GitVerifyTask, RemoteVerifyReply, build_verify_worker_future};
    let (_in_tx, in_rx) = slates_rt::sync::channel::<GitVerifyTask>(4).unwrap();
    let (out_tx, mut out_rx) = slates_rt::sync::channel::<RemoteVerifyReply>(4).unwrap();
    let _sibling_out_tx = out_tx.clone();
    drop(build_verify_worker_future(0, in_rx, out_tx, 0));
    assert!(matches!(
      out_rx.try_recv(),
      Ok(Some(RemoteVerifyReply::Aborted { worker_idx: 0 }))
    ));
  }

  /// Checks (b) cancel at `pace.maybe_yield().await` for `RemoteVerifyWorkerGuard`.
  fn assert_verify_worker_guard_cancel() {
    use super::{GitVerifyTask, RemoteVerifyReply, build_verify_worker_future};
    use std::task::{Context, Poll, Waker};

    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    let (in_tx, in_rx) = slates_rt::sync::channel::<GitVerifyTask>(4).unwrap();
    let (out_tx, mut out_rx) = slates_rt::sync::channel::<RemoteVerifyReply>(4).unwrap();
    let _sibling_out_tx = out_tx.clone();
    assert!(in_tx.try_send(make_empty_verify_task(0)).is_ok());
    assert!(in_tx.try_send(make_empty_verify_task(1)).is_ok());
    let mut fut = build_verify_worker_future(0, in_rx, out_tx, 0);
    assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));
    drop(fut);
    assert!(matches!(
      out_rx.try_recv(),
      Ok(Some(RemoteVerifyReply::Done(_)))
    ));
    assert!(matches!(
      out_rx.try_recv(),
      Ok(Some(RemoteVerifyReply::Aborted { worker_idx: 0 }))
    ));
  }

  /// Checks (c) unwind under saturated `VERIFY_WORKER_BURST_CREDITS + REMOTE_ABORT_SLACK`.
  fn assert_verify_worker_guard_unwind() {
    use super::{
      GitVerifyDone, REMOTE_ABORT_SLACK, RemoteVerifyReply, RemoteVerifyWorkerGuard,
      VERIFY_WORKER_BURST_CREDITS,
    };

    let cap = VERIFY_WORKER_BURST_CREDITS + REMOTE_ABORT_SLACK;
    let (out_tx, mut out_rx) = slates_rt::sync::channel::<RemoteVerifyReply>(cap).unwrap();
    let _sibling_out_tx = out_tx.clone();
    for idx in 0..VERIFY_WORKER_BURST_CREDITS {
      assert!(
        out_tx
          .try_send(RemoteVerifyReply::Done(GitVerifyDone {
            worker_idx: 0,
            batch_seq: 0,
            group_idx: idx,
            weight: 1,
            verified: slates_git::receive::VerifiedGroup {
              items: Vec::new(),
              trees: slates_git::receive::ChunkTreeTargets::default(),
            },
          }))
          .is_ok()
      );
    }
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
      let _guard = RemoteVerifyWorkerGuard {
        worker_idx: 0,
        out_tx,
        clean_exit: false,
      };
      panic!("simulated verify worker unwind");
    }));
    assert!(unwound.is_err());
    for _ in 0..VERIFY_WORKER_BURST_CREDITS {
      assert!(matches!(
        out_rx.try_recv(),
        Ok(Some(RemoteVerifyReply::Done(_)))
      ));
    }
    assert!(matches!(
      out_rx.try_recv(),
      Ok(Some(RemoteVerifyReply::Aborted { worker_idx: 0 }))
    ));
  }

  /// Checks (a) unpolled future drop, (b) cancel at `pace.maybe_yield().await`, and (c) unwind
  /// under saturated `VERIFY_WORKER_BURST_CREDITS + REMOTE_ABORT_SLACK` for `RemoteVerifyWorkerGuard`.
  fn assert_verify_worker_guard_aborts() {
    assert_verify_worker_guard_unpolled_drop();
    assert_verify_worker_guard_cancel();
    assert_verify_worker_guard_unwind();
  }

  /// Checks (a) unpolled drop for `RemoteDeltaWorkerGuard`.
  fn assert_delta_worker_guard_unpolled_drop() {
    use super::{RemoteDeltaReply, RemoteDeltaTask, build_delta_worker_future};
    let (_in_tx, in_rx) = slates_rt::sync::channel::<RemoteDeltaTask>(4).unwrap();
    let (out_tx, mut out_rx) = slates_rt::sync::channel::<RemoteDeltaReply>(4).unwrap();
    let _sibling_out_tx = out_tx.clone();
    drop(build_delta_worker_future(0, in_rx, out_tx, 0));
    assert!(matches!(
      out_rx.try_recv(),
      Ok(Some(RemoteDeltaReply::Aborted { worker_idx: 0 }))
    ));
  }

  /// Checks (b) cancel at `pace.maybe_yield().await` for `RemoteDeltaWorkerGuard`.
  fn assert_delta_worker_guard_cancel() {
    use super::{RemoteDeltaReply, RemoteDeltaTask, build_delta_worker_future};
    use std::task::{Context, Poll, Waker};

    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    let (in_tx, in_rx) = slates_rt::sync::channel::<RemoteDeltaTask>(4).unwrap();
    let (out_tx, mut out_rx) = slates_rt::sync::channel::<RemoteDeltaReply>(4).unwrap();
    let _sibling_out_tx = out_tx.clone();
    assert!(in_tx.try_send(make_empty_delta_task(0)).is_ok());
    assert!(in_tx.try_send(make_empty_delta_task(1)).is_ok());
    let mut fut = build_delta_worker_future(0, in_rx, out_tx, 0);
    assert!(matches!(fut.as_mut().poll(&mut cx), Poll::Pending));
    drop(fut);
    assert!(matches!(
      out_rx.try_recv(),
      Ok(Some(RemoteDeltaReply::Done(_)))
    ));
    assert!(matches!(
      out_rx.try_recv(),
      Ok(Some(RemoteDeltaReply::Aborted { worker_idx: 0 }))
    ));
  }

  /// Checks (c) unwind under saturated `DELTA_REMOTE_CREDITS + REMOTE_ABORT_SLACK`.
  fn assert_delta_worker_guard_unwind() {
    use super::{
      DELTA_REMOTE_CREDITS, REMOTE_ABORT_SLACK, RemoteDeltaDone, RemoteDeltaReply,
      RemoteDeltaWorkerGuard,
    };

    let cap = DELTA_REMOTE_CREDITS + REMOTE_ABORT_SLACK;
    let (out_tx, mut out_rx) = slates_rt::sync::channel::<RemoteDeltaReply>(cap).unwrap();
    let _sibling_out_tx = out_tx.clone();
    for idx in 0..DELTA_REMOTE_CREDITS {
      assert!(
        out_tx
          .try_send(RemoteDeltaReply::Done(RemoteDeltaDone {
            worker_idx: 0,
            tree_idx: idx,
            weight: 1,
            verified: slates_git::receive::VerifiedDeltaTree {
              items: Vec::new(),
              trees: slates_git::receive::ChunkTreeTargets::default(),
              first_error: None,
            },
          }))
          .is_ok()
      );
    }
    let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
      let _guard = RemoteDeltaWorkerGuard {
        worker_idx: 0,
        out_tx,
        clean_exit: false,
      };
      panic!("simulated delta worker unwind");
    }));
    assert!(unwound.is_err());
    for _ in 0..DELTA_REMOTE_CREDITS {
      assert!(matches!(
        out_rx.try_recv(),
        Ok(Some(RemoteDeltaReply::Done(_)))
      ));
    }
    assert!(matches!(
      out_rx.try_recv(),
      Ok(Some(RemoteDeltaReply::Aborted { worker_idx: 0 }))
    ));
  }

  /// Checks (a) unpolled future drop, (b) cancel at `pace.maybe_yield().await`, and (c) unwind
  /// under saturated `DELTA_REMOTE_CREDITS + REMOTE_ABORT_SLACK` for `RemoteDeltaWorkerGuard`.
  fn assert_delta_worker_guard_aborts() {
    assert_delta_worker_guard_unpolled_drop();
    assert_delta_worker_guard_cancel();
    assert_delta_worker_guard_unwind();
  }

  /// Checks pool-level handling on BOTH `GitVerifyPool` and `DeltaForestPool`:
  /// - `Aborted { worker_idx: 0 }` with `in_flight == 1` fails immediately without deadlocking
  ///   while sibling worker 1 keeps `out_tx` open;
  /// - `Aborted { worker_idx: 0 }` with `in_flight == 0` marks worker 0 dead (`!aborted`) and
  ///   dispatches remaining work cleanly onto live worker 1.
  async fn check_pools_handle_aborted_in_flight_vs_idle() -> [bool; 4] {
    use super::{
      DeltaForestPool, DeltaRemoteSlot, GitVerifyPool, GitVerifyTask, RemoteDeltaReply,
      RemoteDeltaTask, RemoteVerifyReply, VerifyGroup, VerifyOutRx, VerifyRemoteSlot,
    };

    // 1. GitVerifyPool: worker 0 aborts with in_flight == 1 while worker 1 keeps out_tx alive.
    let (v_in0, _v_rx0) = slates_rt::sync::channel::<GitVerifyTask>(4).unwrap();
    let (v_in1, _v_rx1) = slates_rt::sync::channel::<GitVerifyTask>(4).unwrap();
    let (v_out_tx, v_out_rx) = slates_rt::sync::channel::<RemoteVerifyReply>(4).unwrap();
    let _v_sibling = v_out_tx.clone();
    assert!(
      v_out_tx
        .try_send(RemoteVerifyReply::Aborted { worker_idx: 0 })
        .is_ok()
    );
    let mut vp_abort = GitVerifyPool {
      workers: vec![
        VerifyRemoteSlot {
          worker_idx: 0,
          in_tx: v_in0,
          in_flight: 1,
          in_flight_weight: 1,
          dead: false,
        },
        VerifyRemoteSlot {
          worker_idx: 1,
          in_tx: v_in1,
          in_flight: 0,
          in_flight_weight: 0,
          dead: false,
        },
      ],
      out_rx: Some(VerifyOutRx::Live(v_out_rx)),
      initialized: true,
      quantum_ns: 1_000_000,
      quantum_slice_bytes: 65_536,
      ..GitVerifyPool::default()
    };
    let _ = vp_abort.push_test_batch(vec![VerifyGroup {
      format: ObjectFormat::Sha1,
      room: 4096,
      bytes: 16,
      objects: Vec::new(),
    }]);
    let c1 = vp_abort.await_front_batch(false).await.is_none();

    // 2. GitVerifyPool: worker 0 aborts with in_flight == 0 -> marks dead, degrades to worker 1.
    let (v_in0, _v_rx0) = slates_rt::sync::channel::<GitVerifyTask>(4).unwrap();
    let (v_in1, mut v_rx1) = slates_rt::sync::channel::<GitVerifyTask>(4).unwrap();
    let (v_out_tx, v_out_rx) = slates_rt::sync::channel::<RemoteVerifyReply>(4).unwrap();
    assert!(
      v_out_tx
        .try_send(RemoteVerifyReply::Aborted { worker_idx: 0 })
        .is_ok()
    );
    let mut vp_degrade = GitVerifyPool {
      workers: vec![
        VerifyRemoteSlot {
          worker_idx: 0,
          in_tx: v_in0,
          in_flight: 0,
          in_flight_weight: 0,
          dead: false,
        },
        VerifyRemoteSlot {
          worker_idx: 1,
          in_tx: v_in1,
          in_flight: 0,
          in_flight_weight: 0,
          dead: false,
        },
      ],
      out_rx: Some(VerifyOutRx::Live(v_out_rx)),
      initialized: true,
      quantum_ns: 1_000_000,
      quantum_slice_bytes: 65_536,
      ..GitVerifyPool::default()
    };
    let _ = vp_degrade.push_test_batch(vec![VerifyGroup {
      format: ObjectFormat::Sha1,
      room: 4096,
      bytes: 16,
      objects: Vec::new(),
    }]);
    let c2 = vp_degrade.test_pump()
      && vp_degrade.workers[0].dead
      && !vp_degrade.aborted
      && v_rx1.try_recv().ok().flatten().is_some();

    // 3. DeltaForestPool: worker 0 aborts with in_flight == 1 while sibling keeps out_tx alive.
    let (d_in0, _d_rx0) = slates_rt::sync::channel::<RemoteDeltaTask>(4).unwrap();
    let (d_in1, _d_rx1) = slates_rt::sync::channel::<RemoteDeltaTask>(4).unwrap();
    let (d_out_tx, d_out_rx) = slates_rt::sync::channel::<RemoteDeltaReply>(4).unwrap();
    let _d_sibling = d_out_tx.clone();
    assert!(
      d_out_tx
        .try_send(RemoteDeltaReply::Aborted { worker_idx: 0 })
        .is_ok()
    );
    let mut dp_abort = DeltaForestPool {
      remotes: vec![
        DeltaRemoteSlot {
          worker_idx: 0,
          in_tx: d_in0,
          in_flight: 1,
          in_flight_weight: 1,
          dead: false,
        },
        DeltaRemoteSlot {
          worker_idx: 1,
          in_tx: d_in1,
          in_flight: 0,
          in_flight_weight: 0,
          dead: false,
        },
      ],
      remote_rx: Some(d_out_rx),
      initialized: true,
      ..DeltaForestPool::default()
    };
    let c3 = dp_abort.next_tree().await.is_err();

    // 4. DeltaForestPool: worker 0 aborts with in_flight == 0 -> marks dead, dispatches to worker 1.
    let (d_in0, _d_rx0) = slates_rt::sync::channel::<RemoteDeltaTask>(4).unwrap();
    let (d_in1, mut d_rx1) = slates_rt::sync::channel::<RemoteDeltaTask>(4).unwrap();
    let (d_out_tx, d_out_rx) = slates_rt::sync::channel::<RemoteDeltaReply>(4).unwrap();
    assert!(
      d_out_tx
        .try_send(RemoteDeltaReply::Aborted { worker_idx: 0 })
        .is_ok()
    );
    let mut dp_degrade = DeltaForestPool {
      remotes: vec![
        DeltaRemoteSlot {
          worker_idx: 0,
          in_tx: d_in0,
          in_flight: 0,
          in_flight_weight: 0,
          dead: false,
        },
        DeltaRemoteSlot {
          worker_idx: 1,
          in_tx: d_in1,
          in_flight: 0,
          in_flight_weight: 0,
          dead: false,
        },
      ],
      remote_rx: Some(d_out_rx),
      initialized: true,
      ..DeltaForestPool::default()
    };
    dp_degrade
      .pending
      .push_back((0, make_empty_delta_task(0).task));
    dp_degrade.pump();
    let c4 = dp_degrade.remotes[0].dead
      && !dp_degrade.aborted
      && d_rx1.try_recv().ok().flatten().is_some();

    [c1, c2, c3, c4]
  }

  /// R3 Blocker 5 red-first regression: remote verify and delta worker guards must emit
  /// `Aborted { worker_idx }` even while a sibling worker still holds a live `out_tx` clone on:
  /// (a) unpolled future drop, (b) cancellation at `pace.maybe_yield().await`, and (c) unwind with
  /// a full `Done` ring (`+REMOTE_ABORT_SLACK`), while both pools fail cleanly on in-flight abort
  /// and degrade cleanly on idle (`in_flight == 0`) worker abort.
  #[test]
  fn w12_b1_r3_remote_worker_guards_emit_aborted_on_unpolled_drop_yield_cancel_and_unwind() {
    assert_verify_worker_guard_aborts();
    assert_delta_worker_guard_aborts();
    let daemon = crate::daemon::audit_daemon_of_configured(2, |_| {});
    let (tx, rx) = std::sync::mpsc::sync_channel::<[bool; 4]>(1);
    crate::daemon::observe_first(&daemon, move |_| {
      let task = slates_rt::futures::spawn(async move {
        let _ = tx.send(check_pools_handle_aborted_in_flight_vs_idle().await);
      })
      .expect("spawn pool abort test");
      slates_rt::futures::detach(task).expect("detach");
    });
    let res = rx
      .recv_timeout(std::time::Duration::from_secs(10))
      .expect("pool abort test must not deadlock");
    daemon.stop();
    assert_eq!(
      res,
      [true, true, true, true],
      "both pools must abort on in_flight>0 and cleanly degrade on in_flight==0: {res:?}"
    );
  }

  /// R3 P3 polish regression: `RawInflatePump::wait_next` polls `credit_tx.send(pending)`
  /// concurrently with `out_rx`/`ack_rx`, waking and delivering coalesced output credits the
  /// instant the helper drains `credit_rx` even when no `out_rx` or `ack_rx` event arrives first.
  #[test]
  fn w12_b1_r3_raw_inflate_pump_wait_next_flushes_pending_credits_concurrently() {
    use super::{InflateEvent, InflateIn, PumpWait, RawInflatePump, RawInflatePumpInner};

    let daemon = crate::daemon::audit_daemon_of_configured(2, |_| {});
    let (tx, rx) = std::sync::mpsc::sync_channel::<(u64, bool)>(1);
    crate::daemon::observe_first(&daemon, move |_| {
      let task = slates_rt::futures::spawn(async move {
        let (in_tx, _in_rx) = slates_rt::sync::channel_with::<InflateIn>(2, 1).unwrap();
        let (out_tx, out_rx) = slates_rt::sync::channel_with::<InflateEvent>(2, 1).unwrap();
        let (_ack_tx, ack_rx) = slates_rt::sync::channel_with::<u64>(2, 1).unwrap();
        let (credit_tx, mut credit_rx) = slates_rt::sync::channel_with::<u64>(1, 1).unwrap();
        assert!(credit_tx.try_send(1024).is_ok());
        let mut pump = RawInflatePump(Some(RawInflatePumpInner::Dedicated {
          in_tx: Some(in_tx),
          out_rx: Some(out_rx),
          ack_rx: Some(ack_rx),
          credit_tx,
          pending_credit_bytes: 4096,
          _handle: None,
          in_slots: 2,
          in_byte_budget: 4096,
          in_flight_chunks: 0,
          in_flight_in_bytes: 0,
          saw_terminal: false,
          aborted: false,
        }));
        let (sum_tx, mut sum_rx) = slates_rt::sync::channel::<u64>(1).unwrap();
        let drainer = slates_rt::futures::spawn(async move {
          slates_rt::futures::yield_now().await;
          let first = credit_rx.recv().await.unwrap();
          let second = credit_rx.recv().await.unwrap();
          let _ = sum_tx.try_send(first + second);
          let _ = out_tx.try_send(InflateEvent::Done {
            checksum: ObjectId::null(ObjectFormat::Sha1),
            at: 0,
          });
        })
        .expect("spawn drainer");
        slates_rt::futures::detach(drainer).expect("detach drainer");
        let wait = pump.wait_next().await;
        let total = sum_rx.recv().await.unwrap();
        let saw_done = matches!(wait, PumpWait::Event(InflateEvent::Done { .. }));
        let _ = tx.send((total, saw_done));
      })
      .expect("spawn credit wait test");
      slates_rt::futures::detach(task).expect("detach");
    });
    let (total, saw_done) = rx
      .recv_timeout(std::time::Duration::from_secs(10))
      .expect("wait_next must flush pending credits concurrently without deadlocking");
    daemon.stop();
    assert_eq!(total, 5120);
    assert!(saw_done);
  }

  /// Writes one pack entry using real DEFLATE compression (via `slates_git::pack::of_whole_placed`)
  /// so compressible test blobs stay compact inside `WholeCompressedArena` just like real `git push`.
  fn write_deflated_entry(
    writer: &mut slates_git::pack::Writer<'_, Vec<u8>>,
    offset: u64,
    header: Header,
    payload: &[u8],
  ) -> (u64, u64) {
    let (single_pack, _) =
      slates_git::pack::of_whole_placed(ObjectFormat::Sha1, [(Kind::Blob, payload)].into_iter())
        .unwrap();
    let (_, entry_hdr_len) = entry::read(
      &single_pack[12..],
      12,
      ObjectFormat::Sha1,
      &mut slates_git::Admission::new(u64::MAX),
    )
    .unwrap()
    .unwrap();
    let deflated = &single_pack[12 + entry_hdr_len..single_pack.len() - 20];
    let mut hdr = Vec::new();
    entry::write(header, offset, &mut hdr).unwrap();
    slates_git::out::Out::put(writer, &hdr);
    slates_git::out::Out::put(writer, deflated);
    let next = offset + u64::try_from(hdr.len()).unwrap() + u64::try_from(deflated.len()).unwrap();
    (offset, next)
  }

  /// Builds a pack with `trees_count` independent compressible `Whole` blobs (each 64 KiB,
  /// compressing to ~200 B in `WholeCompressedArena`) and `trees_count` `OFS_DELTA` children
  /// (each reconstructing a 64 KiB blob so `min_worker_admission ~ 130 KiB >> arena.held_bytes()`).
  fn build_many_compressible_ofs_trees_pack(trees_count: u32) -> (Vec<u8>, ObjectId) {
    let format = ObjectFormat::Sha1;
    let total = trees_count * 2 + 2;
    let mut pack = Vec::new();
    let commit_id;
    {
      let mut writer = slates_git::pack::Writer::new(format, total, &mut pack);
      let mut next = entry::PACK_HEADER_LEN;
      let mut tree_entries: Vec<(String, ObjectId)> = Vec::new();
      let mut base_offsets = Vec::new();
      let mut base_contents = Vec::new();
      for idx in 0..trees_count {
        let mut content = vec![b'A'.wrapping_add(u8::try_from(idx % 26).unwrap()); 64 * 1024];
        let tag = format!("root-tree-{idx:04}!");
        content[..tag.len()].copy_from_slice(tag.as_bytes());
        let id = name_of(format, Kind::Blob, &content).unwrap();
        let (off, after) = write_deflated_entry(
          &mut writer,
          next,
          Header {
            representation: Representation::Whole(Kind::Blob),
            size: u64::try_from(content.len()).unwrap(),
          },
          &content,
        );
        next = after;
        tree_entries.push((format!("base-{idx:03}.txt"), id));
        base_offsets.push(off);
        base_contents.push(content);
      }
      for idx in 0..usize::try_from(trees_count).unwrap() {
        let patch = format!("ofs-child-{idx:04}!");
        let mut child = base_contents[idx].clone();
        child[..patch.len()].copy_from_slice(patch.as_bytes());
        let id = name_of(format, Kind::Blob, &child).unwrap();
        let delta = build_patch_delta(base_contents[idx].len(), patch.as_bytes());
        let (_, after) = write_deflated_entry(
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
        tree_entries.push((format!("ofs-{idx:03}.txt"), id));
      }
      tree_entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
      let mut tree_bytes = Vec::new();
      for (name, id) in &tree_entries {
        tree_bytes.extend_from_slice(b"100644 ");
        tree_bytes.extend_from_slice(name.as_bytes());
        tree_bytes.push(0);
        tree_bytes.extend_from_slice(id.as_bytes());
      }
      let tree_id = name_of(format, Kind::Tree, &tree_bytes).unwrap();
      let (_, after) = write_deflated_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::Whole(Kind::Tree),
          size: u64::try_from(tree_bytes.len()).unwrap(),
        },
        &tree_bytes,
      );
      next = after;
      let commit_bytes = format!(
        "tree {tree_id}\nauthor A <a@b.c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\nmany ofs trees\n"
      )
      .into_bytes();
      commit_id = name_of(format, Kind::Commit, &commit_bytes).unwrap();
      let _ = write_deflated_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::Whole(Kind::Commit),
          size: u64::try_from(commit_bytes.len()).unwrap(),
        },
        &commit_bytes,
      );
      writer.finish().unwrap();
    }
    (pack, commit_id)
  }

  /// R3 perf regression (red-first): when `wave_holds` hold most of `admission` across
  /// `> active_limit` OFS_DELTA trees (`48 > 17`), `load_tree_root_charged` must account for
  /// `wave_held_bytes`, drain active `wave_holds` if needed, and keep hitting
  /// `WholeCompressedArena` for ALL 48 trees without discarding the arena or falling back to
  /// Shard-0 `Raw`.
  #[test]
  fn w12_b1_r3_load_tree_root_drains_wave_holds_preserving_compressed_arena() {
    let store = crate::test_store::TestStore::start("w12-b1-r3-wave-compressed");
    let handle = store.handle();
    let daemon = crate::daemon::audit_daemon_of_configured(4, move |config| {
      config.vcs_disk = Some(handle);
    });
    crate::test_store::keep_landed(&daemon);
    let repo = make_repo(&daemon, "w12-b1-r3-wave-compressed-repo");

    let trees_count = 48u32;
    let (pack, commit_id) = build_many_compressible_ofs_trees_pack(trees_count);
    let req = build_request("", &commit_id.to_string(), b"refs/heads/main", &pack);

    let (tx, rx) = std::sync::mpsc::sync_channel::<Received>(1);
    crate::daemon::observe_first(&daemon, move |_| {
      let task = slates_rt::futures::spawn(async move {
        let mut lender = crate::vcs_http::git::ThisShard;
        let mut push = crate::state::with_state(|state| {
          let mut push =
            ReceivePack::start(state, (&owner(), repo), false, &mut Vec::new(), Unpresented)
              .expect("start wave compressed push");
          // Tight enough that 48 * ~130 KiB (~6.2 MB) exceeds admission (2.4 MB) so wave_holds
          // must drain across waves, while WholeCompressedArena holds only ~10 KiB << min_need
          // (~130 KiB): if load_tree_root_charged omits wave_held_bytes or fails before draining
          // wave_holds, trees past active_limit falsely fall back to Raw.
          push.admission = slates_git::Admission::new(2_400_000);
          push
        })
        .expect("state");
        for piece in req.chunks(16 * 1024) {
          push
            .input_pipelined(&mut lender, piece)
            .await
            .expect("lend")
            .expect("input");
        }
        push
          .end_pipelined(&mut lender)
          .await
          .expect("lend")
          .expect("end");
        while push.is_resolving() {
          push
            .resolve_step_pipelined(&mut lender)
            .await
            .expect("lend")
            .expect("resolve");
        }
        let rec = answer_push(&mut push).await;
        let _ = tx.send(rec);
      })
      .expect("spawn wave compressed test");
      slates_rt::futures::detach(task).expect("detach");
    });
    let rec = rx
      .recv_timeout(std::time::Duration::from_secs(30))
      .expect("wave compressed recv");
    let (delta_trees, compressed_hits, raw_fallbacks) =
      crate::daemon::observe_first(&daemon, |state| {
        (
          state
            .refusals
            .get(PUSH_PARALLEL_DELTA_TREES)
            .copied()
            .unwrap_or(0),
          state
            .refusals
            .get(PUSH_COMPRESSED_ROOT_HITS)
            .copied()
            .unwrap_or(0),
          state
            .refusals
            .get(PUSH_RAW_ROOT_FALLBACKS)
            .copied()
            .unwrap_or(0),
        )
      });
    daemon.stop();
    assert!(
      matches!(rec.outcomes[0], Outcome::Ok(_)),
      "48-tree compressible OFS_DELTA push must succeed, got: {rec:?}"
    );
    assert_eq!(delta_trees, u64::from(trees_count));
    assert_eq!(
      compressed_hits,
      u64::from(trees_count),
      "all {trees_count} OFS_DELTA trees must hit WholeCompressedArena (compressed_hits={compressed_hits}, raw_fallbacks={raw_fallbacks})"
    );
    assert_eq!(
      raw_fallbacks, 0,
      "load_tree_root_charged must drain wave_holds instead of falling back to Raw"
    );
  }

  /// R3 `git_push_inc` regression (red-first): a tiny 1-commit incremental thin-pack push
  /// (`< 2 KiB`: 1 small blob + 1 small `REF_DELTA` tree + 1 commit) must stay completely inline
  /// on Shard 0 without waking a dedicated `RawInflatePump` helper or initializing remote
  /// `GitVerifyPool` / `DeltaForestPool` worker shards.
  #[test]
  fn w12_b1_r3_tiny_incremental_push_stays_inline_without_pool_spawn() {
    let store = crate::test_store::TestStore::start("w12-b1-r3-tiny-inc");
    let handle = store.handle();
    let daemon = crate::daemon::audit_daemon_of_configured(4, move |config| {
      config.vcs_disk = Some(handle);
    });
    crate::test_store::keep_landed(&daemon);
    let repo = make_repo(&daemon, "w12-b1-r3-tiny-inc-repo");

    // Seed initial commit with 1 blob + 1 tree + 1 commit.
    let format = ObjectFormat::Sha1;
    let base_blob = b"hello initial file\n".to_vec();
    let base_blob_id = name_of(format, Kind::Blob, &base_blob).unwrap();
    let mut base_tree = Vec::new();
    base_tree.extend_from_slice(b"100644 a.txt\0");
    base_tree.extend_from_slice(base_blob_id.as_bytes());
    let base_tree_id = name_of(format, Kind::Tree, &base_tree).unwrap();
    let base_commit = format!(
      "tree {base_tree_id}\nauthor A <a@b.c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\ninit\n"
    )
    .into_bytes();
    let base_commit_id = name_of(format, Kind::Commit, &base_commit).unwrap();
    let mut seed_pack = Vec::new();
    {
      let mut writer = slates_git::pack::Writer::new(format, 3, &mut seed_pack);
      let mut next = entry::PACK_HEADER_LEN;
      for (kind, bytes) in [
        (Kind::Blob, &base_blob),
        (Kind::Tree, &base_tree),
        (Kind::Commit, &base_commit),
      ] {
        let (_, after) = write_entry(
          &mut writer,
          next,
          Header {
            representation: Representation::Whole(kind),
            size: u64::try_from(bytes.len()).unwrap(),
          },
          bytes,
        );
        next = after;
      }
      writer.finish().unwrap();
    }
    let seed_req = build_request(
      "",
      &base_commit_id.to_string(),
      b"refs/heads/main",
      &seed_pack,
    );

    // Build 1-commit incremental thin pack: 1 new blob + 1 REF_DELTA tree (against base_tree_id) + 1 commit.
    let inc_blob = b"incremental change\n".to_vec();
    let inc_blob_id = name_of(format, Kind::Blob, &inc_blob).unwrap();
    let mut inc_tree = Vec::new();
    inc_tree.extend_from_slice(b"100644 a.txt\0");
    inc_tree.extend_from_slice(base_blob_id.as_bytes());
    inc_tree.extend_from_slice(b"100644 b.txt\0");
    inc_tree.extend_from_slice(inc_blob_id.as_bytes());
    let inc_tree_id = name_of(format, Kind::Tree, &inc_tree).unwrap();
    // Delta copying base_tree then inserting the extra entry.
    let mut tree_delta = Vec::new();
    let mut encode_varint = |mut v: usize| {
      loop {
        let mut b = u8::try_from(v & 0x7f).unwrap();
        v >>= 7;
        if v != 0 {
          b |= 0x80;
        }
        tree_delta.push(b);
        if v == 0 {
          break;
        }
      }
    };
    encode_varint(base_tree.len());
    encode_varint(inc_tree.len());
    // Copy entire base_tree from offset 0.
    tree_delta.push(0x80 | 0x10);
    tree_delta.push(u8::try_from(base_tree.len()).unwrap());
    // Insert tail bytes.
    let extra = &inc_tree[base_tree.len()..];
    tree_delta.push(u8::try_from(extra.len()).unwrap());
    tree_delta.extend_from_slice(extra);

    let inc_commit = format!(
      "tree {inc_tree_id}\nparent {base_commit_id}\nauthor A <a@b.c> 1700000001 +0000\ncommitter A <a@b.c> 1700000001 +0000\n\ninc\n"
    )
    .into_bytes();
    let inc_commit_id = name_of(format, Kind::Commit, &inc_commit).unwrap();
    let mut inc_pack = Vec::new();
    {
      let mut writer = slates_git::pack::Writer::new(format, 3, &mut inc_pack);
      let mut next = entry::PACK_HEADER_LEN;
      let (_, after) = write_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::Whole(Kind::Blob),
          size: u64::try_from(inc_blob.len()).unwrap(),
        },
        &inc_blob,
      );
      next = after;
      let (_, after) = write_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::RefDelta { base: base_tree_id },
          size: u64::try_from(tree_delta.len()).unwrap(),
        },
        &tree_delta,
      );
      next = after;
      let _ = write_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::Whole(Kind::Commit),
          size: u64::try_from(inc_commit.len()).unwrap(),
        },
        &inc_commit,
      );
      writer.finish().unwrap();
    }
    let inc_req = build_request(
      &base_commit_id.to_string(),
      &inc_commit_id.to_string(),
      b"refs/heads/main",
      &inc_pack,
    );

    let (tx, rx) = std::sync::mpsc::sync_channel::<(Received, bool, bool, bool)>(1);
    crate::daemon::observe_first(&daemon, move |_| {
      let task = slates_rt::futures::spawn(async move {
        let seed_rec = drive_full_push(repo, seed_req).await;
        assert!(matches!(seed_rec.outcomes[0], Outcome::Ok(_)));
        let mut lender = crate::vcs_http::git::ThisShard;
        let mut push = crate::state::with_state(|state| {
          ReceivePack::start(state, (&owner(), repo), false, &mut Vec::new(), Unpresented)
            .expect("start inc push")
        })
        .expect("state");
        push
          .input_pipelined(&mut lender, &inc_req)
          .await
          .expect("lend")
          .expect("input");
        push
          .end_pipelined(&mut lender)
          .await
          .expect("lend")
          .expect("end");
        let verify_init_before_shutdown = push.verify_pool.is_initialized();
        while push.is_resolving() {
          push
            .resolve_step_pipelined(&mut lender)
            .await
            .expect("lend")
            .expect("resolve");
        }
        let verify_ever_init = push.verify_pool.ever_initialized();
        let delta_ever_init = push.delta_pool.ever_initialized();
        let rec = answer_push(&mut push).await;
        let _ = tx.send((
          rec,
          verify_init_before_shutdown,
          verify_ever_init,
          delta_ever_init,
        ));
      })
      .expect("spawn tiny inc test");
      slates_rt::futures::detach(task).expect("detach");
    });
    let (rec, verify_init_before_shutdown, verify_ever_init, delta_ever_init) = rx
      .recv_timeout(std::time::Duration::from_secs(30))
      .expect("tiny inc recv");
    let (dedicated, bulk_tasks) = crate::daemon::observe_first(&daemon, |state| {
      (
        state
          .refusals
          .get(PUSH_DEDICATED_INFLATE_USED)
          .copied()
          .unwrap_or(0),
        state
          .refusals
          .get(PUSH_BULK_POOL_TASKS)
          .copied()
          .unwrap_or(0),
      )
    });
    daemon.stop();
    assert!(
      matches!(rec.outcomes[0], Outcome::Ok(_)),
      "tiny incremental push must succeed, got: {rec:?}"
    );
    assert_eq!(
      dedicated, 0,
      "tiny 1-commit push must not wake a dedicated RawInflatePump helper (dedicated={dedicated})"
    );
    assert_eq!(
      bulk_tasks, 0,
      "tiny 1-commit push must not wake BulkPool workers (bulk_tasks={bulk_tasks})"
    );
    assert!(
      !verify_init_before_shutdown && !verify_ever_init,
      "tiny 1-commit push must not spawn remote GitVerifyPool workers (before_shutdown={verify_init_before_shutdown}, ever={verify_ever_init})"
    );
    assert!(
      !delta_ever_init,
      "tiny 1-commit push must not spawn remote DeltaForestPool workers (ever={delta_ever_init})"
    );
  }

  /// Joins a dedicated [`RawInflatePump`]'s helper handle so the helper OS thread has finished
  /// dropping `DedicatedInflateRunner` and releasing `DEDICATED_BIT` before the next iteration.
  async fn finish_and_join_pump(pump: &mut super::RawInflatePump) {
    let handle = match &mut pump.0 {
      Some(super::RawInflatePumpInner::Dedicated { _handle, .. }) => _handle.take(),
      _ => None,
    };
    if let Some(handle) = handle {
      let _ = handle.join().await;
    }
  }

  /// Drains `pump` to `Done` and joins its dedicated helper thread.
  async fn drain_and_join_pump(pump: &mut super::RawInflatePump) -> bool {
    let mut saw_done = false;
    loop {
      match pump.wait_next().await {
        super::PumpWait::Event(super::InflateEvent::Batch(batch)) => {
          pump.return_batch_credit(batch.payload_bytes);
        }
        super::PumpWait::Event(super::InflateEvent::Done { .. }) => {
          saw_done = true;
          break;
        }
        super::PumpWait::Event(super::InflateEvent::Failed(at, r)) => {
          panic!("unexpected pump failure at {at}: {r:?}");
        }
        super::PumpWait::InputSlotFree => {}
        super::PumpWait::Closed | super::PumpWait::Aborted => break,
      }
    }
    finish_and_join_pump(pump).await;
    saw_done
  }

  /// Drives one dedicated `RawInflatePump::start` push and joins its helper thread.
  async fn run_one_fresh_dedicated_push(pack: &[u8]) -> bool {
    let (mut pump, dedicated) =
      super::RawInflatePump::start(ObjectFormat::Sha1, 1 << 20, 0, 256 * 1024, 64 * 1024, 1).await;
    assert!(dedicated, "expected dedicated BulkPool helper");
    assert!(pump.try_push_chunk(pack));
    assert!(pump.try_push_eof());
    drain_and_join_pump(&mut pump).await
  }

  /// Drives one lazily promoted `RawInflatePump` push and joins its helper thread.
  async fn run_one_promoted_dedicated_push(pack: &[u8]) -> bool {
    let split = 16usize.min(pack.len());
    let mut pump =
      super::RawInflatePump::start_inline(ObjectFormat::Sha1, 1 << 20, 0, 256 * 1024, 64 * 1024, 1);
    assert!(pump.try_push_chunk(&pack[..split]));
    while matches!(pump.try_recv_event(), super::TryInflateRecv::Event(_)) {}
    let promoted = pump
      .try_promote_dedicated(u64::try_from(pack.len().saturating_sub(split)).unwrap())
      .await;
    assert!(
      promoted,
      "expected inline pump promotion to dedicated helper"
    );
    assert!(pump.try_push_chunk(&pack[split..]));
    assert!(pump.try_push_eof());
    drain_and_join_pump(&mut pump).await
  }

  /// Probes `slates_git::store::deflaters::kept_inflaters()` across every dedicated-eligible
  /// `BulkPool` helper thread (waiting cooperatively until all `expected_helpers` have cleared
  /// `DEDICATED_BIT` after their final `DedicatedHandle::join`) and returns
  /// `(max_kept, total_kept, probed_helpers)`.
  async fn probe_dedicated_helper_kept_inflaters(expected_helpers: usize) -> (usize, usize, usize) {
    let reserved = loop {
      let mut got = Vec::new();
      while let Some(worker) = crate::bulk_pool::try_reserve_dedicated() {
        got.push(worker);
      }
      if got.len() >= expected_helpers {
        break got;
      }
      drop(got);
      slates_rt::futures::yield_now().await;
    };
    let mut max_kept = 0usize;
    let mut total_kept = 0usize;
    let count = reserved.len();
    for worker in reserved {
      let handle = worker
        .spawn(slates_git::store::deflaters::kept_inflaters)
        .await
        .ok()
        .expect("spawn kept_inflaters probe");
      let kept = handle.join().await.expect("join kept_inflaters probe");
      max_kept = max_kept.max(kept);
      total_kept = total_kept.saturating_add(kept);
    }
    (max_kept, total_kept, count)
  }

  /// Counts total dedicated-eligible `BulkPool` helper slots on a fresh idle daemon.
  fn count_dedicated_helpers() -> usize {
    let mut held = Vec::new();
    while let Some(worker) = crate::bulk_pool::try_reserve_dedicated() {
      held.push(worker);
    }
    held.len()
  }

  /// R4 Blocker 1 (red-first): repeated dedicated (`Fresh`) and lazily promoted (`Promoted`)
  /// `RawInflatePump` pushes must NEVER accumulate ~64 KiB `Decompress` states in parked
  /// `BulkPool` helper threads' `KEPT_INFLATERS` TLS vec (`<= 1` per helper, `0` for promoted-only).
  #[test]
  fn w12_b1_r4_b1_dedicated_and_promoted_inflate_never_leaks_helper_tls_inflaters() {
    let blob_a = b"r4-b1-blob-alpha-0123456789abcdef\n";
    let blob_b = b"r4-b1-blob-beta-fedcba9876543210\n";
    let (pack, _) = slates_git::pack::of_whole_placed(
      ObjectFormat::Sha1,
      [(Kind::Blob, &blob_a[..]), (Kind::Blob, &blob_b[..])].into_iter(),
    )
    .unwrap();

    // (a) Mixed Fresh + Promoted repeated pushes: helper TLS cache stays bounded <= 1.
    let daemon_mixed = crate::daemon::audit_daemon_of_configured(2, |_| {});
    let pack_mixed = pack.clone();
    let (tx, rx) = std::sync::mpsc::sync_channel::<(usize, usize, usize)>(1);
    crate::daemon::observe_first(&daemon_mixed, move |_| {
      let task = slates_rt::futures::spawn(async move {
        let expected_helpers = count_dedicated_helpers();
        for _ in 0..8 {
          assert!(run_one_fresh_dedicated_push(&pack_mixed).await);
        }
        for _ in 0..8 {
          assert!(run_one_promoted_dedicated_push(&pack_mixed).await);
        }
        let _ = tx.send(probe_dedicated_helper_kept_inflaters(expected_helpers).await);
      })
      .expect("spawn b1 mixed test");
      slates_rt::futures::detach(task).expect("detach");
    });
    let (max_kept, total_kept, helpers) = rx
      .recv_timeout(std::time::Duration::from_secs(20))
      .expect("b1 mixed recv");
    daemon_mixed.stop();
    assert!(
      helpers > 0,
      "expected >= 1 dedicated-eligible BulkPool helper"
    );
    assert!(
      max_kept <= 1,
      "BulkPool helper KEPT_INFLATERS leaked across 16 pushes: max_kept={max_kept} total_kept={total_kept} helpers={helpers}"
    );

    // (b) Promoted-only repeated pushes: detached inflaters must drop cleanly (0 kept on helper).
    let daemon_promoted = crate::daemon::audit_daemon_of_configured(2, |_| {});
    let (tx2, rx2) = std::sync::mpsc::sync_channel::<(usize, usize, usize)>(1);
    crate::daemon::observe_first(&daemon_promoted, move |_| {
      let task = slates_rt::futures::spawn(async move {
        let expected_helpers = count_dedicated_helpers();
        for _ in 0..8 {
          assert!(run_one_promoted_dedicated_push(&pack).await);
        }
        let _ = tx2.send(probe_dedicated_helper_kept_inflaters(expected_helpers).await);
      })
      .expect("spawn b1 promoted-only test");
      slates_rt::futures::detach(task).expect("detach");
    });
    let (p_max, p_total, p_helpers) = rx2
      .recv_timeout(std::time::Duration::from_secs(20))
      .expect("b1 promoted-only recv");
    daemon_promoted.stop();
    assert!(
      p_helpers > 0,
      "expected >= 1 dedicated-eligible BulkPool helper"
    );
    assert_eq!(
      p_max, 0,
      "Promoted cross-thread RawPackReader must detach inflater cache (max_kept={p_max}, total_kept={p_total})"
    );
  }

  /// Builds a pack with ONE `Whole` base blob (`base_len` B) and ONE linear `OFS_DELTA` chain of
  /// `chain_len` children (each patching 16 B) so `delta_bytes` and `min_need` stay small while
  /// total reconstructed work `base_len + chain_len * base_len` exceeds `meta.group_bytes`.
  fn build_single_ofs_chain_pack(base_len: usize, chain_len: u32) -> (Vec<u8>, ObjectId, u64) {
    let format = ObjectFormat::Sha1;
    let total = chain_len + 3;
    let mut pack = Vec::new();
    let commit_id;
    let mut delta_bytes = 0u64;
    {
      let mut writer = slates_git::pack::Writer::new(format, total, &mut pack);
      let mut next = entry::PACK_HEADER_LEN;
      let mut content = vec![b'M'; base_len];
      let base_tag = b"chain-base-0000!";
      content[..base_tag.len()].copy_from_slice(base_tag);
      let base_id = name_of(format, Kind::Blob, &content).unwrap();
      let (mut parent_off, after) = write_deflated_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::Whole(Kind::Blob),
          size: u64::try_from(content.len()).unwrap(),
        },
        &content,
      );
      next = after;
      let mut tree_entries = vec![("base.txt".to_string(), base_id)];
      for step in 0..chain_len {
        let patch = format!("chain-step-{step:04}!");
        content[..patch.len()].copy_from_slice(patch.as_bytes());
        let child_id = name_of(format, Kind::Blob, &content).unwrap();
        let delta = build_patch_delta(base_len, patch.as_bytes());
        delta_bytes = delta_bytes.saturating_add(u64::try_from(delta.len()).unwrap());
        let (off, after) = write_deflated_entry(
          &mut writer,
          next,
          Header {
            representation: Representation::OfsDelta { base: parent_off },
            size: u64::try_from(delta.len()).unwrap(),
          },
          &delta,
        );
        parent_off = off;
        next = after;
        tree_entries.push((format!("node-{step:04}.txt"), child_id));
      }
      tree_entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
      let mut tree_bytes = Vec::new();
      for (name, id) in &tree_entries {
        tree_bytes.extend_from_slice(b"100644 ");
        tree_bytes.extend_from_slice(name.as_bytes());
        tree_bytes.push(0);
        tree_bytes.extend_from_slice(id.as_bytes());
      }
      let tree_id = name_of(format, Kind::Tree, &tree_bytes).unwrap();
      let (_, after) = write_deflated_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::Whole(Kind::Tree),
          size: u64::try_from(tree_bytes.len()).unwrap(),
        },
        &tree_bytes,
      );
      next = after;
      let commit_bytes = format!(
        "tree {tree_id}\nauthor A <a@b.c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\nofs chain\n"
      )
      .into_bytes();
      commit_id = name_of(format, Kind::Commit, &commit_bytes).unwrap();
      let _ = write_deflated_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::Whole(Kind::Commit),
          size: u64::try_from(commit_bytes.len()).unwrap(),
        },
        &commit_bytes,
      );
      writer.finish().unwrap();
    }
    (pack, commit_id, delta_bytes)
  }

  /// Builds a thin-pack push containing ONE external-base `REF_DELTA` star of `star_len` children
  /// over `base_blob_id` (`base_len` B each).
  fn build_single_outside_ref_star_pack(
    base_blob: &[u8],
    base_blob_id: ObjectId,
    base_commit_id: ObjectId,
    star_len: u32,
  ) -> (Vec<u8>, ObjectId, u64) {
    let format = ObjectFormat::Sha1;
    let total = star_len + 2;
    let mut pack = Vec::new();
    let commit_id;
    let mut delta_bytes = 0u64;
    {
      let mut writer = slates_git::pack::Writer::new(format, total, &mut pack);
      let mut next = entry::PACK_HEADER_LEN;
      let mut tree_entries = vec![("base.txt".to_string(), base_blob_id)];
      for step in 0..star_len {
        let patch = format!("star-leaf-{step:04}!");
        let mut child = base_blob.to_vec();
        child[..patch.len()].copy_from_slice(patch.as_bytes());
        let child_id = name_of(format, Kind::Blob, &child).unwrap();
        let delta = build_patch_delta(base_blob.len(), patch.as_bytes());
        delta_bytes = delta_bytes.saturating_add(u64::try_from(delta.len()).unwrap());
        let (_, after) = write_deflated_entry(
          &mut writer,
          next,
          Header {
            representation: Representation::RefDelta { base: base_blob_id },
            size: u64::try_from(delta.len()).unwrap(),
          },
          &delta,
        );
        next = after;
        tree_entries.push((format!("star-{step:04}.txt"), child_id));
      }
      tree_entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
      let mut tree_bytes = Vec::new();
      for (name, id) in &tree_entries {
        tree_bytes.extend_from_slice(b"100644 ");
        tree_bytes.extend_from_slice(name.as_bytes());
        tree_bytes.push(0);
        tree_bytes.extend_from_slice(id.as_bytes());
      }
      let tree_id = name_of(format, Kind::Tree, &tree_bytes).unwrap();
      let (_, after) = write_deflated_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::Whole(Kind::Tree),
          size: u64::try_from(tree_bytes.len()).unwrap(),
        },
        &tree_bytes,
      );
      next = after;
      let commit_bytes = format!(
        "tree {tree_id}\nparent {base_commit_id}\nauthor A <a@b.c> 1700000001 +0000\ncommitter A <a@b.c> 1700000001 +0000\n\nstar\n"
      )
      .into_bytes();
      commit_id = name_of(format, Kind::Commit, &commit_bytes).unwrap();
      let _ = write_deflated_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::Whole(Kind::Commit),
          size: u64::try_from(commit_bytes.len()).unwrap(),
        },
        &commit_bytes,
      );
      writer.finish().unwrap();
    }
    (pack, commit_id, delta_bytes)
  }

  /// R4 Blocker 2 (red-first): a single `OFS_DELTA` linear chain or thin-pack `REF_DELTA` star
  /// whose `delta_bytes < group_bytes` and `min_need < group_bytes` but `total_work >= group_bytes`
  /// must NOT run synchronously inline on Shard 0 (`delta_pool.ever_initialized() == true`).
  #[test]
  fn w12_b1_r4_b2_large_total_work_single_delta_tree_offloads_off_shard_zero() {
    let store = crate::test_store::TestStore::start("w12-b1-r4-b2-offload");
    let handle = store.handle();
    let daemon = crate::daemon::audit_daemon_of_configured(4, move |config| {
      config.vcs_disk = Some(handle);
    });
    crate::test_store::keep_landed(&daemon);
    let repo_ofs = make_repo(&daemon, "w12-b1-r4-b2-ofs");
    let repo_thin = make_repo(&daemon, "w12-b1-r4-b2-thin");

    let (tx, rx) = std::sync::mpsc::sync_channel::<(Received, bool, Received, bool, u64)>(1);
    crate::daemon::observe_first(&daemon, move |_| {
      let task = slates_rt::futures::spawn(async move {
        let group_bytes = crate::state::with_state(|state| {
          let probe =
            ReceivePack::start(state, (&owner(), repo_ofs), false, &mut Vec::new(), Unpresented)
              .expect("probe push");
          probe.dispatch_meta(state).group_bytes
        })
        .expect("state");
        // Choose base_len = group_bytes / 4 (clamped >= 4096) and 16 children so:
        // - delta_bytes ~ 16 * 26 = ~416 B << group_bytes
        // - min_need ~ 2 * base_len + 16 * struct ~ 0.5 * group_bytes < group_bytes
        // - total_work = 17 * base_len ~ 4.25 * group_bytes >= group_bytes
        let base_len = usize::try_from((group_bytes / 4).max(4096)).unwrap();
        let chain_len = 16u32;

        // (a) Single OFS_DELTA linear chain.
        let (ofs_pack, ofs_commit, ofs_delta_bytes) =
          build_single_ofs_chain_pack(base_len, chain_len);
        assert!(ofs_delta_bytes < group_bytes);
        let ofs_req = build_request("", &ofs_commit.to_string(), b"refs/heads/main", &ofs_pack);
        let mut lender = crate::vcs_http::git::ThisShard;
        let mut push_ofs = crate::state::with_state(|state| {
          ReceivePack::start(state, (&owner(), repo_ofs), false, &mut Vec::new(), Unpresented)
            .expect("start ofs")
        })
        .expect("state");
        push_ofs
          .input_pipelined(&mut lender, &ofs_req)
          .await
          .expect("lend")
          .expect("input");
        push_ofs
          .end_pipelined(&mut lender)
          .await
          .expect("lend")
          .expect("end");
        while push_ofs.is_resolving() {
          push_ofs
            .resolve_step_pipelined(&mut lender)
            .await
            .expect("lend")
            .expect("resolve");
        }
        let ofs_offloaded = push_ofs.delta_pool.ever_initialized();
        let ofs_rec = answer_push(&mut push_ofs).await;

        // (b) Single thin-pack external-base REF_DELTA star.
        let format = ObjectFormat::Sha1;
        let mut base_blob = vec![b'S'; base_len];
        base_blob[..16].copy_from_slice(b"star-base-00000!");
        let base_blob_id = name_of(format, Kind::Blob, &base_blob).unwrap();
        let mut seed_tree = Vec::new();
        seed_tree.extend_from_slice(b"100644 base.txt\0");
        seed_tree.extend_from_slice(base_blob_id.as_bytes());
        let seed_tree_id = name_of(format, Kind::Tree, &seed_tree).unwrap();
        let seed_commit = format!(
          "tree {seed_tree_id}\nauthor A <a@b.c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\nseed\n"
        )
        .into_bytes();
        let seed_commit_id = name_of(format, Kind::Commit, &seed_commit).unwrap();
        let mut seed_pack = Vec::new();
        {
          let mut writer = slates_git::pack::Writer::new(format, 3, &mut seed_pack);
          let mut next = entry::PACK_HEADER_LEN;
          for (kind, bytes) in [
            (Kind::Blob, &base_blob),
            (Kind::Tree, &seed_tree),
            (Kind::Commit, &seed_commit),
          ] {
            let (_, after) = write_deflated_entry(
              &mut writer,
              next,
              Header {
                representation: Representation::Whole(kind),
                size: u64::try_from(bytes.len()).unwrap(),
              },
              bytes,
            );
            next = after;
          }
          writer.finish().unwrap();
        }
        let seed_req = build_request(
          "",
          &seed_commit_id.to_string(),
          b"refs/heads/main",
          &seed_pack,
        );
        let seed_rec = drive_full_push(repo_thin, seed_req).await;
        assert!(matches!(seed_rec.outcomes[0], Outcome::Ok(_)));

        let (star_pack, star_commit, star_delta_bytes) =
          build_single_outside_ref_star_pack(&base_blob, base_blob_id, seed_commit_id, chain_len);
        assert!(star_delta_bytes < group_bytes);
        let star_req = build_request(
          &seed_commit_id.to_string(),
          &star_commit.to_string(),
          b"refs/heads/main",
          &star_pack,
        );
        let mut push_thin = crate::state::with_state(|state| {
          ReceivePack::start(
            state,
            (&owner(), repo_thin),
            false,
            &mut Vec::new(),
            Unpresented,
          )
          .expect("start thin")
        })
        .expect("state");
        push_thin
          .input_pipelined(&mut lender, &star_req)
          .await
          .expect("lend")
          .expect("input");
        push_thin
          .end_pipelined(&mut lender)
          .await
          .expect("lend")
          .expect("end");
        while push_thin.is_resolving() {
          push_thin
            .resolve_step_pipelined(&mut lender)
            .await
            .expect("lend")
            .expect("resolve");
        }
        let thin_offloaded = push_thin.delta_pool.ever_initialized();
        let thin_rec = answer_push(&mut push_thin).await;

        let _ = tx.send((ofs_rec, ofs_offloaded, thin_rec, thin_offloaded, group_bytes));
      })
      .expect("spawn b2 test");
      slates_rt::futures::detach(task).expect("detach");
    });
    let (ofs_rec, ofs_offloaded, thin_rec, thin_offloaded, group_bytes) = rx
      .recv_timeout(std::time::Duration::from_secs(30))
      .expect("b2 recv");
    daemon.stop();
    assert!(matches!(ofs_rec.outcomes[0], Outcome::Ok(_)));
    assert!(matches!(thin_rec.outcomes[0], Outcome::Ok(_)));
    assert!(
      ofs_offloaded,
      "single OFS_DELTA chain with total_work >= group_bytes ({group_bytes}) must offload to DeltaForestPool"
    );
    assert!(
      thin_offloaded,
      "single thin-pack REF_DELTA star with total_work >= group_bytes ({group_bytes}) must offload to DeltaForestPool"
    );
  }

  /// Builds a pack where Wave 1 (`Kind::Tree` delta referencing `blob_count` unique blobs) settles
  /// permanent `TreeEdgeSet` charges, followed by Wave 2 (`Kind::Blob` compressible 256 KiB root
  /// with 256 KiB `OFS_DELTA` child).
  fn build_tree_edge_plus_blob_delta_pack(blob_count: u32, blob_len: usize) -> (Vec<u8>, ObjectId) {
    let format = ObjectFormat::Sha1;
    let total = blob_count + 5;
    let mut pack = Vec::new();
    let commit_id;
    {
      let mut writer = slates_git::pack::Writer::new(format, total, &mut pack);
      let mut next = entry::PACK_HEADER_LEN;
      let mut tree_entries = Vec::new();
      for idx in 0..blob_count {
        let body = format!("small-leaf-{idx:05}\n").into_bytes();
        let id = name_of(format, Kind::Blob, &body).unwrap();
        let (_, after) = write_deflated_entry(
          &mut writer,
          next,
          Header {
            representation: Representation::Whole(Kind::Blob),
            size: u64::try_from(body.len()).unwrap(),
          },
          &body,
        );
        next = after;
        tree_entries.push((format!("f-{idx:05}.txt"), id));
      }
      let mut big_base = vec![b'Z'; blob_len];
      big_base[..16].copy_from_slice(b"big-base-000000!");
      let big_base_id = name_of(format, Kind::Blob, &big_base).unwrap();
      let (big_base_off, after) = write_deflated_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::Whole(Kind::Blob),
          size: u64::try_from(big_base.len()).unwrap(),
        },
        &big_base,
      );
      next = after;
      let big_patch = b"big-child-00001!";
      let mut big_child = big_base.clone();
      big_child[..big_patch.len()].copy_from_slice(big_patch);
      let big_child_id = name_of(format, Kind::Blob, &big_child).unwrap();
      let big_delta = build_patch_delta(blob_len, big_patch);
      let (_, after) = write_deflated_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::OfsDelta { base: big_base_off },
          size: u64::try_from(big_delta.len()).unwrap(),
        },
        &big_delta,
      );
      next = after;
      tree_entries.push(("z-base.bin".to_string(), big_base_id));
      tree_entries.push(("z-child.bin".to_string(), big_child_id));
      tree_entries.sort_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));

      // Root Whole tree with 1 entry + OFS_DELTA tree adding all remaining entries (larger
      // delta_bytes so LPT schedules the Tree delta BEFORE the Blob delta).
      let mut base_tree = Vec::new();
      base_tree.extend_from_slice(b"100644 ");
      base_tree.extend_from_slice(tree_entries[0].0.as_bytes());
      base_tree.push(0);
      base_tree.extend_from_slice(tree_entries[0].1.as_bytes());
      let (base_tree_off, after) = write_deflated_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::Whole(Kind::Tree),
          size: u64::try_from(base_tree.len()).unwrap(),
        },
        &base_tree,
      );
      next = after;

      let mut full_tree = Vec::new();
      for (name, id) in &tree_entries {
        full_tree.extend_from_slice(b"100644 ");
        full_tree.extend_from_slice(name.as_bytes());
        full_tree.push(0);
        full_tree.extend_from_slice(id.as_bytes());
      }
      let full_tree_id = name_of(format, Kind::Tree, &full_tree).unwrap();
      let mut tree_delta = Vec::new();
      slates_git::delta::write_sizes(
        slates_git::delta::Sizes {
          source: u64::try_from(base_tree.len()).unwrap(),
          target: u64::try_from(full_tree.len()).unwrap(),
        },
        &mut tree_delta,
      );
      slates_git::delta::write_insert(&full_tree, &mut tree_delta);
      let (_, after) = write_deflated_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::OfsDelta {
            base: base_tree_off,
          },
          size: u64::try_from(tree_delta.len()).unwrap(),
        },
        &tree_delta,
      );
      next = after;

      let commit_bytes = format!(
        "tree {full_tree_id}\nauthor A <a@b.c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\ntree edge set\n"
      )
      .into_bytes();
      commit_id = name_of(format, Kind::Commit, &commit_bytes).unwrap();
      let _ = write_deflated_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::Whole(Kind::Commit),
          size: u64::try_from(commit_bytes.len()).unwrap(),
        },
        &commit_bytes,
      );
      writer.finish().unwrap();
    }
    (pack, commit_id)
  }

  /// R4 Blocker 3 (red-first): (a) settling a `Kind::Tree` delta wave permanently charges
  /// `TreeEdgeSet::merge_chunk`; mandatory delta root/worker admission must invalidate `tree_edges`
  /// instead of failing with spurious `PastAdmission`; (b) if `Compressed` still cannot fit after
  /// full reclamation, `enqueue_with_worker_slice` must release `Compressed`'s `root_hold` and
  /// fall back cleanly to `Raw` instead of dispatching `worker_admission < min_need`.
  #[test]
  fn w12_b1_r4_b3_tree_edge_set_charge_after_compressed_pick_never_causes_past_admission() {
    let store = crate::test_store::TestStore::start("w12-b1-r4-b3-tree-edges");
    let handle = store.handle();
    let daemon = crate::daemon::audit_daemon_of_configured(4, move |config| {
      config.vcs_disk = Some(handle);
    });
    crate::test_store::keep_landed(&daemon);
    let repo_a = make_repo(&daemon, "w12-b1-r4-b3-a");
    let repo_b = make_repo(&daemon, "w12-b1-r4-b3-b");

    // (a) Tight admission where TreeEdgeSet holds ~46 KiB after settling Wave 1 (1,200 blob refs),
    // leaving 535 KiB - 46 KiB = ~489 KiB < 513 KiB needed by Wave 2's 256 KiB Compressed blob.
    let (pack_a, commit_a) = build_tree_edge_plus_blob_delta_pack(1200, 256 * 1024);
    let req_a = build_request("", &commit_a.to_string(), b"refs/heads/main", &pack_a);

    // (b) Pack with 1 incompressible (stored) 128 KiB Whole blob + 1 OFS_DELTA child where
    // Compressed needs 128 + 256 = 384 KiB while Raw needs only 128 + 128 = 256 KiB.
    let format = ObjectFormat::Sha1;
    let mut incomp_base = vec![0u8; 128 * 1024];
    for (idx, byte) in incomp_base.iter_mut().enumerate() {
      *byte = u8::try_from((idx.wrapping_mul(31).wrapping_add(idx >> 7)) & 0xff).unwrap();
    }
    let incomp_base_id = name_of(format, Kind::Blob, &incomp_base).unwrap();
    let patch_b = b"incomp-child-01!";
    let mut incomp_child = incomp_base.clone();
    incomp_child[..patch_b.len()].copy_from_slice(patch_b);
    let incomp_child_id = name_of(format, Kind::Blob, &incomp_child).unwrap();
    let incomp_delta = build_patch_delta(incomp_base.len(), patch_b);
    let mut tree_b = Vec::new();
    tree_b.extend_from_slice(b"100644 a.bin\0");
    tree_b.extend_from_slice(incomp_base_id.as_bytes());
    tree_b.extend_from_slice(b"100644 b.bin\0");
    tree_b.extend_from_slice(incomp_child_id.as_bytes());
    let tree_b_id = name_of(format, Kind::Tree, &tree_b).unwrap();
    let commit_b_bytes = format!(
      "tree {tree_b_id}\nauthor A <a@b.c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\nincomp\n"
    )
    .into_bytes();
    let commit_b = name_of(format, Kind::Commit, &commit_b_bytes).unwrap();
    let mut pack_b = Vec::new();
    {
      let mut writer = slates_git::pack::Writer::new(format, 4, &mut pack_b);
      let mut next = entry::PACK_HEADER_LEN;
      let (base_off, after) = write_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::Whole(Kind::Blob),
          size: u64::try_from(incomp_base.len()).unwrap(),
        },
        &incomp_base,
      );
      next = after;
      let (_, after) = write_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::OfsDelta { base: base_off },
          size: u64::try_from(incomp_delta.len()).unwrap(),
        },
        &incomp_delta,
      );
      next = after;
      let (_, after) = write_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::Whole(Kind::Tree),
          size: u64::try_from(tree_b.len()).unwrap(),
        },
        &tree_b,
      );
      next = after;
      let _ = write_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::Whole(Kind::Commit),
          size: u64::try_from(commit_b_bytes.len()).unwrap(),
        },
        &commit_b_bytes,
      );
      writer.finish().unwrap();
    }
    let req_b = build_request("", &commit_b.to_string(), b"refs/heads/main", &pack_b);

    let (tx, rx) = std::sync::mpsc::sync_channel::<(Received, bool)>(1);
    crate::daemon::observe_first(&daemon, move |_| {
      let task = slates_rt::futures::spawn(async move {
        let mut lender = crate::vcs_http::git::ThisShard;

        // Drive (a) with tight admission (775 KiB: ~231 KiB permanent 1,205-entry Reader/index
        // holds + ~543 KiB remaining; TreeEdgeSet permanently charges ~46.6 KiB leaving ~497 KiB
        // < ~525 KiB needed by Wave 2's 256 KiB Compressed blob unless TreeEdgeSet is invalidated).
        let mut push_a = crate::state::with_state(|state| {
          let mut push = ReceivePack::start(
            state,
            (&owner(), repo_a),
            false,
            &mut Vec::new(),
            Unpresented,
          )
          .expect("start a");
          push.admission = slates_git::Admission::new(775_000);
          push
        })
        .expect("state");
        for piece in req_a.chunks(16 * 1024) {
          push_a
            .input_pipelined(&mut lender, piece)
            .await
            .expect("lend")
            .expect("input a");
        }
        push_a
          .end_pipelined(&mut lender)
          .await
          .expect("lend")
          .expect("end a");
        while push_a.is_resolving() {
          push_a
            .resolve_step_pipelined(&mut lender)
            .await
            .expect("lend")
            .expect("resolve a");
        }
        let rec_a = answer_push(&mut push_a).await;

        // Drive (b): settle Whole entries, extract OFS_DELTA tree, attach Compressed root directly
        // with tight remaining admission (180 KiB left after 128 KiB compressed root_hold -> total
        // 308 KiB, enough for Raw's 256 KiB but < Compressed's 384 KiB), then enqueue.
        let mut push_b = crate::state::with_state(|state| {
          ReceivePack::start(
            state,
            (&owner(), repo_b),
            false,
            &mut Vec::new(),
            Unpresented,
          )
          .expect("start b")
        })
        .expect("state");
        let meta_b = crate::state::with_state(|state| push_b.dispatch_meta(state)).expect("state");
        // Parse request header + raw entries up to trailer, settle Whole entries, keep OFS waiting.
        let _ = crate::state::with_state(|state| push_b.input_request_step_on_shard(state, &req_b))
          .expect("state")
          .expect("req step");
        let pack_start = req_b.windows(4).position(|w| w == b"PACK").unwrap();
        let mut raw_reader = slates_git::unpack::RawPackReader::new(format, u64::MAX, 1 << 20);
        let mut batch = slates_git::unpack::RawBatch::default();
        let _ = raw_reader
          .read_raw(&req_b[pack_start..], &mut batch, u64::MAX)
          .expect("read raw");
        let compressed_base = stored_zlib(&incomp_base);
        push_b
          .session
          .begin_raw_pack(batch.objects_declared.unwrap(), &mut push_b.admission)
          .expect("begin raw");
        for entry in batch.entries {
          if let Some(unverified) = push_b
            .session
            .ingest_raw_entry(entry, &mut push_b.admission)
            .expect("ingest raw")
          {
            push_b.pending_batch.push(unverified);
          }
        }
        push_b
          .flush_pending_blocking(&mut lender, &meta_b)
          .await
          .expect("flush whole b");
        let mut trees = push_b
          .session
          .extract_ofs_delta_forest()
          .expect("extract ofs b");
        assert_eq!(trees.len(), 1);
        let mut tree = trees.pop().unwrap();
        let tree_holds = core::mem::take(&mut tree.holds);
        push_b.release_holds(tree_holds);
        // Reset admission to 308 KiB total (enough for Raw = 128 + 128 = 256 KiB, < Compressed = 384 KiB).
        push_b.admission = slates_git::Admission::new(308 * 1024);
        let comp_len = u64::try_from(compressed_base.len()).unwrap();
        let root_hold = push_b.admission.hold(comp_len).expect("hold compressed");
        let root_bytes = slates_git::unpack::DeltaTreeRootBytes::Compressed {
          zlib: compressed_base,
          size: incomp_base.len(),
        };
        let queue_cap = push_b.delta_queue_cap(&meta_b);
        push_b
          .enqueue_with_worker_slice(
            &mut lender,
            &meta_b,
            (queue_cap, 0),
            (tree, root_bytes, root_hold, Vec::new()),
          )
          .await
          .expect("enqueue b");
        push_b
          .drain_delta_pool_blocking(&mut lender, false)
          .await
          .expect("drain b");
        let b_ok = push_b.deferred_error.is_none();
        let _ = tx.send((rec_a, b_ok));
      })
      .expect("spawn b3 test");
      slates_rt::futures::detach(task).expect("detach");
    });
    let (rec_a, b_ok) = rx
      .recv_timeout(std::time::Duration::from_secs(30))
      .expect("b3 recv");
    daemon.stop();
    assert!(
      matches!(rec_a.outcomes[0], Outcome::Ok(_)),
      "Blocker 3a: TreeEdgeSet charge must be invalidated instead of spurious PastAdmission: {rec_a:?}"
    );
    assert!(
      b_ok,
      "Blocker 3b: enqueue_with_worker_slice must fall back Compressed->Raw instead of dispatching worker_admission < min_need"
    );
  }

  /// R4 Blocker 4 (red-first): during streaming Pass 2A, `charge_raw_root_bytes` and
  /// `enqueue_with_worker_slice` must flush live `verify_pool` and `pending_batch` `Whole` holds
  /// BEFORE failing or clamping `worker_admission < min_need`.
  #[test]
  fn w12_b1_r4_b4_streaming_pass2a_flushes_whole_batches_before_past_admission() {
    let store = crate::test_store::TestStore::start("w12-b1-r4-b4-pass2a-flush");
    let handle = store.handle();
    let daemon = crate::daemon::audit_daemon_of_configured(4, move |config| {
      config.vcs_disk = Some(handle);
    });
    crate::test_store::keep_landed(&daemon);
    let repo_a = make_repo(&daemon, "w12-b1-r4-b4-a");
    let repo_b = make_repo(&daemon, "w12-b1-r4-b4-b");

    // Pack: B0 (128 KiB base) + D0 (OFS_DELTA on B0, 128 KiB target) + W1 (128 KiB Whole) + W2 (128 KiB Whole).
    let format = ObjectFormat::Sha1;
    let blob_len = 128 * 1024usize;
    let mut b0 = vec![b'B'; blob_len];
    b0[..16].copy_from_slice(b"b4-base-0000000!");
    let d0_delta = build_patch_delta(blob_len, b"b4-child-000001!");
    let w1 = vec![b'W'; blob_len];
    let w2 = vec![b'Q'; blob_len];
    let mut pack = Vec::new();
    {
      let mut writer = slates_git::pack::Writer::new(format, 4, &mut pack);
      let mut next = entry::PACK_HEADER_LEN;
      let (b0_off, after) = write_deflated_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::Whole(Kind::Blob),
          size: u64::try_from(b0.len()).unwrap(),
        },
        &b0,
      );
      next = after;
      let (_, after) = write_deflated_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::OfsDelta { base: b0_off },
          size: u64::try_from(d0_delta.len()).unwrap(),
        },
        &d0_delta,
      );
      next = after;
      let (_, after) = write_deflated_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::Whole(Kind::Blob),
          size: u64::try_from(w1.len()).unwrap(),
        },
        &w1,
      );
      next = after;
      let _ = write_deflated_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::Whole(Kind::Blob),
          size: u64::try_from(w2.len()).unwrap(),
        },
        &w2,
      );
      writer.finish().unwrap();
    }
    let dummy_id = name_of(format, Kind::Blob, &b0).unwrap();
    let req = build_request("", &dummy_id.to_string(), b"refs/heads/main", &pack);

    let (tx, rx) = std::sync::mpsc::sync_channel::<(bool, bool)>(1);
    crate::daemon::observe_first(&daemon, move |_| {
      let task = slates_rt::futures::spawn(async move {
        let mut lender = crate::vcs_http::git::ThisShard;
        let pack_start = req.windows(4).position(|w| w == b"PACK").unwrap();

        // Helper closure-like setup for both (a) charge_raw_root_bytes and (b) enqueue_with_worker_slice.
        let mut results = [false; 2];
        for (case_idx, repo) in [repo_a, repo_b].into_iter().enumerate() {
          let mut push = crate::state::with_state(|state| {
            let mut push =
              ReceivePack::start(state, (&owner(), repo), false, &mut Vec::new(), Unpresented)
                .expect("start b4");
            // Total admission 320 KiB: W1 (verify_pool) + W2 (pending_batch) hold 256 KiB,
            // leaving only ~64 KiB (< 128 KiB needed by Raw root OR worker_admission) until flushed!
            push.admission = slates_git::Admission::new(320 * 1024);
            push
          })
          .expect("state");
          let meta = crate::state::with_state(|state| push.dispatch_meta(state)).expect("state");
          let _ = crate::state::with_state(|state| push.input_request_step_on_shard(state, &req))
            .expect("state")
            .expect("req");
          let mut raw_reader = slates_git::unpack::RawPackReader::new(format, u64::MAX, 0);
          let mut batch = slates_git::unpack::RawBatch::default();
          let _ = raw_reader
            .read_raw(&req[pack_start..], &mut batch, u64::MAX)
            .expect("read raw");
          push
            .session
            .begin_raw_pack(batch.objects_declared.unwrap(), &mut push.admission)
            .expect("begin raw");
          let mut entries = batch.entries.into_iter();
          // Entry 0: B0 -> ingest and settle into Quarantine.
          let u0 = push
            .session
            .ingest_raw_entry(entries.next().unwrap(), &mut push.admission)
            .expect("ingest b0")
            .unwrap();
          push.pending_batch.push(u0);
          push
            .flush_pending_blocking(&mut lender, &meta)
            .await
            .expect("settle b0");
          // Entry 1: D0 -> waiting OFS_DELTA.
          let none1 = push
            .session
            .ingest_raw_entry(entries.next().unwrap(), &mut push.admission)
            .expect("ingest d0");
          assert!(none1.is_none());
          // Entry 2: W1 -> launch into verify_pool (un-settled, holds 128 KiB of push.admission).
          let u2 = push
            .session
            .ingest_raw_entry(entries.next().unwrap(), &mut push.admission)
            .expect("ingest w1")
            .unwrap();
          push.verify_pool.ensure_workers(&meta);
          push.pending_batch.push(u2);
          push
            .launch_pending_raw(&meta, super::LaunchMode::RemoteAsync)
            .expect("launch w1");
          // Entry 3: W2 -> leave queued in pending_batch (holds 128 KiB of push.admission).
          let u3 = push
            .session
            .ingest_raw_entry(entries.next().unwrap(), &mut push.admission)
            .expect("ingest w2")
            .unwrap();
          push.pending_batch.push(u3);
          assert!(!push.verify_pool.is_empty() && !push.pending_batch.is_empty());
          assert!(
            push.admission.left() < 96 * 1024,
            "precondition: active Whole holds must leave < 96 KiB (left={})",
            push.admission.left()
          );

          let mut trees = push
            .session
            .extract_ofs_delta_forest()
            .expect("extract ofs");
          assert_eq!(trees.len(), 1);
          if case_idx == 0 {
            // Case (a): charge_raw_root_bytes needs 128 KiB while verify_pool + pending_batch hold 256 KiB.
            let charged = push
              .charge_raw_root_bytes(&mut lender, &meta, 0, b0.clone())
              .await
              .expect("lend");
            results[0] = charged.is_some() && push.deferred_error.is_none();
            if let Some((_, hold)) = charged {
              push.admission.release(hold);
            }
            for t in trees {
              push.release_holds(t.holds);
            }
          } else {
            // Case (b): enqueue_with_worker_slice needs min_need (~128 KiB) while verify_pool +
            // pending_batch hold 256 KiB.
            let mut tree = trees.pop().unwrap();
            let tree_holds = core::mem::take(&mut tree.holds);
            let root_hold = push.admission.hold(0).expect("zero root hold");
            let queue_cap = push.delta_queue_cap(&meta);
            push
              .enqueue_with_worker_slice(
                &mut lender,
                &meta,
                (queue_cap, 0),
                (
                  tree,
                  slates_git::unpack::DeltaTreeRootBytes::Raw(b0.clone()),
                  root_hold,
                  tree_holds,
                ),
              )
              .await
              .expect("enqueue");
            push
              .drain_delta_pool_blocking(&mut lender, false)
              .await
              .expect("drain");
            results[1] = push.deferred_error.is_none();
          }
          push.clear_pipeline();
        }
        let _ = tx.send((results[0], results[1]));
      })
      .expect("spawn b4 test");
      slates_rt::futures::detach(task).expect("detach");
    });
    let (case_a, case_b) = rx
      .recv_timeout(std::time::Duration::from_secs(30))
      .expect("b4 recv");
    daemon.stop();
    assert!(
      case_a,
      "Blocker 4a: charge_raw_root_bytes must flush verify_pool + pending_batch before failing PastAdmission"
    );
    assert!(
      case_b,
      "Blocker 4b: enqueue_with_worker_slice must flush verify_pool + pending_batch before clamping worker_admission < min_need"
    );
  }

  /// Collects all emitted entry payloads and final pack checksum by feeding `tail` + EOF into
  /// `pump` (after optional promotion or inline continuation).
  async fn collect_pump_tail(
    pump: &mut super::RawInflatePump,
    tail: &[u8],
    already_seen: &mut Vec<Vec<u8>>,
  ) -> ObjectId {
    assert!(pump.try_push_chunk(tail));
    assert!(pump.try_push_eof());
    let mut done_checksum = None;
    loop {
      match pump.wait_next().await {
        super::PumpWait::Event(super::InflateEvent::Batch(batch)) => {
          let bytes = batch.payload_bytes;
          for entry in batch.entries {
            already_seen.push(entry.payload);
          }
          pump.return_batch_credit(bytes);
        }
        super::PumpWait::Event(super::InflateEvent::Done { checksum, .. }) => {
          done_checksum = Some(checksum);
          break;
        }
        super::PumpWait::Event(super::InflateEvent::Failed(at, r)) => {
          panic!("unexpected inflate failure at {at}: {r:?}");
        }
        super::PumpWait::InputSlotFree => {}
        super::PumpWait::Closed | super::PumpWait::Aborted => break,
      }
    }
    finish_and_join_pump(pump).await;
    done_checksum.expect("pump must emit Done checksum")
  }

  /// Drains any non-terminal inline batches from `pump` into `seen`.
  fn drain_inline_batches(pump: &mut super::RawInflatePump, seen: &mut Vec<Vec<u8>>) {
    loop {
      match pump.try_recv_event() {
        super::TryInflateRecv::Event(super::InflateEvent::Batch(batch)) => {
          for entry in batch.entries {
            seen.push(entry.payload);
          }
        }
        super::TryInflateRecv::Event(ev) => {
          panic!(
            "unexpected pre-promote event: done={}",
            matches!(ev, super::InflateEvent::Done { .. })
          );
        }
        super::TryInflateRecv::Empty => break,
        super::TryInflateRecv::Aborted => panic!("unexpected pre-promote abort"),
      }
    }
  }

  /// Starts an inline pump on `pack[..split_at]` and drains any pre-promotion batches.
  fn start_inline_prefix(
    pack: &[u8],
    split_at: usize,
    promote_bytes: u64,
  ) -> (super::RawInflatePump, Vec<Vec<u8>>) {
    let mut pump = super::RawInflatePump::start_inline(
      ObjectFormat::Sha1,
      4 << 20,
      0,
      256 * 1024,
      256 * 1024,
      promote_bytes,
    );
    let mut seen = Vec::new();
    assert!(pump.try_push_chunk(&pack[..split_at]));
    drain_inline_batches(&mut pump, &mut seen);
    (pump, seen)
  }

  /// Feeds `pack[split_at..]` + EOF into `pump` and asserts exact checksum and payload equality.
  async fn assert_pump_tail_matches(
    pump: &mut super::RawInflatePump,
    tail: &[u8],
    seen: &mut Vec<Vec<u8>>,
    expected_payloads: &[Vec<u8>],
    expected_checksum: ObjectId,
  ) {
    let checksum = collect_pump_tail(pump, tail, seen).await;
    assert_eq!(checksum, expected_checksum);
    assert_eq!(seen.as_slice(), expected_payloads);
  }

  /// Runs one `try_promote_dedicated` boundary test splitting `pack` at `split_at`, checking that
  /// promotion succeeds using `incoming_len` (`bytes_fed + incoming_len >= promote_bytes`),
  /// preserves any partial header / mid-entry zlib stream / non-empty `init.batch`, and matches
  /// the expected payloads and pack checksum byte for byte.
  async fn assert_promote_at_split(
    pack: &[u8],
    split_at: usize,
    expected_payloads: &[Vec<u8>],
    expected_checksum: ObjectId,
    promote_bytes: u64,
  ) {
    let (mut pump, mut seen) = start_inline_prefix(pack, split_at, promote_bytes);
    let remaining = u64::try_from(pack.len() - split_at).unwrap();
    if u64::try_from(split_at).unwrap() < promote_bytes && seen.is_empty() {
      assert!(!pump.try_promote_dedicated(0).await && pump.is_inline());
    }
    assert!(
      pump.try_promote_dedicated(remaining).await && !pump.is_inline(),
      "promotion must succeed at split={split_at} when bytes_fed + remaining >= promote_bytes"
    );
    assert_pump_tail_matches(
      &mut pump,
      &pack[split_at..],
      &mut seen,
      expected_payloads,
      expected_checksum,
    )
    .await;
  }

  /// Saturates every `BulkPool` helper inbox (`1` gated running job + `INBOX_SLOTS` queued jobs,
  /// `waiters == 0`) on a clean daemon and returns `(gate_txs, handles)` for later release.
  async fn saturate_bulk_helpers(
    workers: usize,
  ) -> (
    Vec<std::sync::mpsc::SyncSender<()>>,
    Vec<crate::bulk_pool::JobHandle<()>>,
  ) {
    let (started_tx, mut started_rx) =
      slates_rt::sync::channel_with::<()>(workers.max(1), 1).expect("started channel");
    let mut gate_txs = Vec::new();
    let mut handles = Vec::new();
    for _ in 0..workers {
      let s_tx = started_tx.clone();
      let (g_tx, g_rx) = std::sync::mpsc::sync_channel::<()>(1);
      gate_txs.push(g_tx);
      handles.push(crate::bulk_pool::spawn_job(move || {
        let _ = s_tx.try_send(());
        let _ = g_rx.recv();
      }));
    }
    for _ in 0..workers {
      started_rx
        .recv()
        .await
        .expect("all helpers must enter gated job");
    }
    for _ in 0..(workers * crate::bulk_pool::INBOX_SLOTS) {
      handles.push(crate::bulk_pool::spawn_job(|| ()));
    }
    (gate_txs, handles)
  }

  /// Releases gated jobs from [`saturate_bulk_helpers`] and joins all handles.
  async fn release_saturated_helpers(
    gate_txs: Vec<std::sync::mpsc::SyncSender<()>>,
    handles: Vec<crate::bulk_pool::JobHandle<()>>,
  ) {
    for g_tx in gate_txs {
      let _ = g_tx.send(());
    }
    for handle in handles {
      handle.join().await;
    }
  }

  /// Polls `pump.try_promote_dedicated(1)` once and drops the future immediately, returning `true`
  /// iff it yielded `Poll::Pending` inside `prepare_dedicated_pump().await`.
  async fn poll_once_and_cancel_promote(pump: &mut super::RawInflatePump) -> bool {
    let mut fut = Box::pin(pump.try_promote_dedicated(1));
    core::future::poll_fn(|cx| std::task::Poll::Ready(fut.as_mut().poll(cx).is_pending())).await
  }

  /// Exercises deterministic cancellation during `prepare_dedicated_pump().await` on a clean
  /// daemon by saturating every `BulkPool` helper inbox (`1` gated running job + `INBOX_SLOTS`
  /// queued jobs, `waiters == 0`), polling `try_promote_dedicated` once to `Poll::Pending`,
  /// dropping the future, and verifying lossless inline completion plus full dedicated slot release.
  async fn assert_promote_cancellation_mid_prepare(
    pack: &[u8],
    split_at: usize,
    expected_payloads: &[Vec<u8>],
    expected_checksum: ObjectId,
  ) {
    let workers = crate::bulk_pool::worker_count();
    let dedicated_total = count_dedicated_helpers();
    assert!(workers > 0 && dedicated_total > 0);
    let (gate_txs, handles) = saturate_bulk_helpers(workers).await;
    let (mut pump, mut seen) = start_inline_prefix(pack, split_at, 1);
    let was_pending = poll_once_and_cancel_promote(&mut pump).await;
    assert!(was_pending && pump.is_inline());
    release_saturated_helpers(gate_txs, handles).await;
    assert_pump_tail_matches(
      &mut pump,
      &pack[split_at..],
      &mut seen,
      expected_payloads,
      expected_checksum,
    )
    .await;
    assert_eq!(count_dedicated_helpers(), dedicated_total);
  }

  /// R4 Item 5 (P3) behavioral suite: tests `try_promote_dedicated` across (a) partial pack
  /// header, (b) mid-entry zlib stream, (c) non-empty `init.batch`, (d) promotion failure when
  /// dedicated slots are saturated, and (e) cancellation during `prepare_dedicated_pump().await`.
  #[test]
  fn w12_b1_r4_p3_try_promote_dedicated_boundaries_failure_and_cancellation() {
    let blob_1 = vec![b'P'; 2048];
    let blob_2: Vec<u8> = (0..4096usize)
      .map(|idx| u8::try_from((idx.wrapping_mul(37).wrapping_add(idx >> 5)) & 0xff).unwrap())
      .collect();
    let blob_3 = b"tail-entry-after-promotion\n".to_vec();
    let (pack, _) = slates_git::pack::of_whole_placed(
      ObjectFormat::Sha1,
      [
        (Kind::Blob, &blob_1[..]),
        (Kind::Blob, &blob_2[..]),
        (Kind::Blob, &blob_3[..]),
      ]
      .into_iter(),
    )
    .unwrap();
    let expected_checksum =
      ObjectId::from_bytes(ObjectFormat::Sha1, &pack[pack.len() - 20..]).unwrap();
    let expected_payloads = vec![blob_1, blob_2, blob_3];

    let split_partial_pack_hdr = 5usize;
    let split_mid_zlib = 12 + 24;
    let split_non_empty_batch = {
      let mut probe = slates_git::unpack::RawPackReader::new(ObjectFormat::Sha1, 4 << 20, 0);
      let mut batch = slates_git::unpack::RawBatch::default();
      let mut pos = 0usize;
      while batch.entries.is_empty() && pos < pack.len() {
        let _ = probe
          .read_raw(&pack[pos..pos + 1], &mut batch, u64::MAX)
          .unwrap();
        pos += 1;
      }
      assert_eq!(batch.entries.len(), 1);
      pos
    };

    let daemon = crate::daemon::audit_daemon_of_configured(2, |_| {});
    let pack_main = pack.clone();
    let payloads_main = expected_payloads.clone();
    let (tx, rx) = std::sync::mpsc::sync_channel::<bool>(1);
    crate::daemon::observe_first(&daemon, move |_| {
      let task = slates_rt::futures::spawn(async move {
        let total_len = u64::try_from(pack_main.len()).unwrap();
        // (a) Partial PACK header split + incoming chunk_len threshold crossing.
        assert_promote_at_split(
          &pack_main,
          split_partial_pack_hdr,
          &payloads_main,
          expected_checksum,
          total_len,
        )
        .await;
        // (b) Mid-entry zlib stream split.
        assert_promote_at_split(
          &pack_main,
          split_mid_zlib,
          &payloads_main,
          expected_checksum,
          total_len,
        )
        .await;
        // (c) Non-empty `init.batch` preserved across promotion.
        assert_promote_at_split(
          &pack_main,
          split_non_empty_batch,
          &payloads_main,
          expected_checksum,
          total_len,
        )
        .await;
        // (d) Promotion failure when all dedicated helpers are saturated leaves Inline lossless.
        {
          let mut held = Vec::new();
          while let Some(w) = crate::bulk_pool::try_reserve_dedicated() {
            held.push(w);
          }
          assert!(!held.is_empty());
          let mut pump = super::RawInflatePump::start_inline(
            ObjectFormat::Sha1,
            4 << 20,
            0,
            256 * 1024,
            256 * 1024,
            1,
          );
          assert!(pump.try_push_chunk(&pack_main[..split_non_empty_batch]));
          let mut seen = Vec::new();
          while let super::TryInflateRecv::Event(super::InflateEvent::Batch(batch)) =
            pump.try_recv_event()
          {
            for entry in batch.entries {
              seen.push(entry.payload);
            }
          }
          assert!(
            !pump.try_promote_dedicated(total_len).await,
            "promotion must return false cleanly when dedicated slots are saturated"
          );
          assert!(pump.is_inline());
          let checksum =
            collect_pump_tail(&mut pump, &pack_main[split_non_empty_batch..], &mut seen).await;
          assert_eq!(checksum, expected_checksum);
          assert_eq!(seen, payloads_main);
          drop(held);
        }
        let _ = tx.send(true);
      })
      .expect("spawn p3 promote test");
      slates_rt::futures::detach(task).expect("detach");
    });
    let ok = rx
      .recv_timeout(std::time::Duration::from_secs(30))
      .expect("p3 promote recv");
    daemon.stop();
    assert!(ok);

    // (e) Deterministic cancellation during prepare_dedicated_pump().await on a fresh daemon
    // with zero prior dedicated jobs so every helper inbox starts completely empty.
    let daemon_cancel = crate::daemon::audit_daemon_of_configured(2, |_| {});
    let (tx2, rx2) = std::sync::mpsc::sync_channel::<bool>(1);
    crate::daemon::observe_first(&daemon_cancel, move |_| {
      let task = slates_rt::futures::spawn(async move {
        assert_promote_cancellation_mid_prepare(
          &pack,
          split_non_empty_batch,
          &expected_payloads,
          expected_checksum,
        )
        .await;
        let _ = tx2.send(true);
      })
      .expect("spawn p3 promote cancel test");
      slates_rt::futures::detach(task).expect("detach");
    });
    let ok_cancel = rx2
      .recv_timeout(std::time::Duration::from_secs(30))
      .expect("p3 promote cancel recv");
    daemon_cancel.stop();
    assert!(ok_cancel);
  }

  /// R4 Item 6 (P3) behavioral regression: `waiting_ofs_bytes` must count ONLY `OfsDelta` entries
  /// (never `RefDelta`), and `pump_streaming_ofs_deltas` must NOT initialize `delta_pool` when no
  /// `OFS_DELTA` trees exist or when a single small `OFS_DELTA` tree runs inline.
  #[test]
  fn w12_b1_r4_p3_waiting_ofs_bytes_ignores_ref_delta_and_defers_delta_pool_init() {
    let store = crate::test_store::TestStore::start("w12-b1-r4-p3-ofs-bytes");
    let handle = store.handle();
    let daemon = crate::daemon::audit_daemon_of_configured(4, move |config| {
      config.vcs_disk = Some(handle);
    });
    crate::test_store::keep_landed(&daemon);
    let repo = make_repo(&daemon, "w12-b1-r4-p3-ofs-bytes-repo");

    // Build a pack with a Whole base + large RefDelta payload (> 64 KiB, zero OFS_DELTA entries).
    let format = ObjectFormat::Sha1;
    let base = b"ref-base\n".to_vec();
    let base_id = name_of(format, Kind::Blob, &base).unwrap();
    let big_insert = vec![b'R'; 96 * 1024];
    let mut ref_delta = Vec::new();
    slates_git::delta::write_sizes(
      slates_git::delta::Sizes {
        source: u64::try_from(base.len()).unwrap(),
        target: u64::try_from(big_insert.len()).unwrap(),
      },
      &mut ref_delta,
    );
    slates_git::delta::write_insert(&big_insert, &mut ref_delta);
    let child_id = name_of(format, Kind::Blob, &big_insert).unwrap();
    let mut tree_bytes = Vec::new();
    tree_bytes.extend_from_slice(b"100644 a.bin\0");
    tree_bytes.extend_from_slice(base_id.as_bytes());
    tree_bytes.extend_from_slice(b"100644 b.bin\0");
    tree_bytes.extend_from_slice(child_id.as_bytes());
    let tree_id = name_of(format, Kind::Tree, &tree_bytes).unwrap();
    let commit_bytes = format!(
      "tree {tree_id}\nauthor A <a@b.c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\nref only\n"
    )
    .into_bytes();
    let commit_id = name_of(format, Kind::Commit, &commit_bytes).unwrap();
    let mut pack = Vec::new();
    {
      let mut writer = slates_git::pack::Writer::new(format, 4, &mut pack);
      let mut next = entry::PACK_HEADER_LEN;
      let (_, after) = write_deflated_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::Whole(Kind::Blob),
          size: u64::try_from(base.len()).unwrap(),
        },
        &base,
      );
      next = after;
      let (_, after) = write_deflated_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::RefDelta { base: base_id },
          size: u64::try_from(ref_delta.len()).unwrap(),
        },
        &ref_delta,
      );
      next = after;
      let (_, after) = write_deflated_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::Whole(Kind::Tree),
          size: u64::try_from(tree_bytes.len()).unwrap(),
        },
        &tree_bytes,
      );
      next = after;
      let _ = write_deflated_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::Whole(Kind::Commit),
          size: u64::try_from(commit_bytes.len()).unwrap(),
        },
        &commit_bytes,
      );
      writer.finish().unwrap();
    }
    let req = build_request("", &commit_id.to_string(), b"refs/heads/main", &pack);

    let (tx, rx) = std::sync::mpsc::sync_channel::<(u64, bool, Received)>(1);
    crate::daemon::observe_first(&daemon, move |_| {
      let task = slates_rt::futures::spawn(async move {
        let mut lender = crate::vcs_http::git::ThisShard;
        let mut push = crate::state::with_state(|state| {
          ReceivePack::start(state, (&owner(), repo), false, &mut Vec::new(), Unpresented)
            .expect("start ref-only")
        })
        .expect("state");
        let mut max_waiting_ofs = 0u64;
        for piece in req.chunks(8 * 1024) {
          push
            .input_pipelined(&mut lender, piece)
            .await
            .expect("lend")
            .expect("input");
          max_waiting_ofs = max_waiting_ofs.max(push.waiting_ofs_bytes);
        }
        push
          .end_pipelined(&mut lender)
          .await
          .expect("lend")
          .expect("end");
        let delta_init_after_pass2a = push.delta_pool.ever_initialized();
        while push.is_resolving() {
          push
            .resolve_step_pipelined(&mut lender)
            .await
            .expect("lend")
            .expect("resolve");
        }
        let rec = answer_push(&mut push).await;
        let _ = tx.send((max_waiting_ofs, delta_init_after_pass2a, rec));
      })
      .expect("spawn p3 ofs-bytes test");
      slates_rt::futures::detach(task).expect("detach");
    });
    let (max_waiting_ofs, delta_init_after_pass2a, rec) = rx
      .recv_timeout(std::time::Duration::from_secs(30))
      .expect("p3 ofs-bytes recv");
    daemon.stop();
    assert!(matches!(rec.outcomes[0], Outcome::Ok(_)));
    assert_eq!(
      max_waiting_ofs, 0,
      "RefDelta entries must NEVER increment waiting_ofs_bytes (got {max_waiting_ofs})"
    );
    assert!(
      !delta_init_after_pass2a,
      "Pass 2A must not initialize DeltaForestPool when zero OFS_DELTA entries exist"
    );
  }

  /// Independent serial oracle helper: verifies whether serial `ReceivePack::input` + `end`
  /// accepts `req` under `admission_bytes` on a fresh repository.
  async fn serial_push_accepts_under_admission(
    repo: RepositoryId,
    req: &[u8],
    admission_bytes: u64,
    chunk_size: usize,
  ) -> bool {
    let mut push = crate::state::with_state(|state| {
      let mut push =
        ReceivePack::start(state, (&owner(), repo), false, &mut Vec::new(), Unpresented)
          .expect("start serial oracle");
      push.admission = slates_git::Admission::new(admission_bytes);
      push
    })
    .expect("state");
    for piece in req.chunks(chunk_size) {
      let step = crate::state::with_state(|state| push.input(state, piece)).expect("state");
      if step.is_err() {
        return false;
      }
    }
    let ended = crate::state::with_state(|state| push.end(state)).expect("state");
    if ended.is_err() {
      return false;
    }
    let rec = answer_push(&mut push).await;
    matches!(rec.outcomes.first(), Some(Outcome::Ok(_)))
  }

  /// Builds a compressible pack for R5 Blocker 1: Entry 0 = `entry0_len` Whole blob,
  /// optional Entry 1 = `ofs_len` OFS_DELTA on Entry 0, followed by `big_len` Whole blob,
  /// plus valid Tree and Commit.
  fn build_r5_b1_pack(
    entry0_len: usize,
    ofs_len: Option<usize>,
    big_len: usize,
  ) -> (Vec<u8>, ObjectId) {
    let format = ObjectFormat::Sha1;
    let b0 = vec![b'A'; entry0_len];
    let b0_id = name_of(format, Kind::Blob, &b0).unwrap();
    let b1 = vec![b'B'; big_len];
    let b1_id = name_of(format, Kind::Blob, &b1).unwrap();
    let mut tree_entries = vec![("a0.bin", b0_id), ("z1.bin", b1_id)];
    let ofs_delta = ofs_len.map(|len| {
      let target = vec![b'D'; len];
      let target_id = name_of(format, Kind::Blob, &target).unwrap();
      let mut delta = Vec::new();
      slates_git::delta::write_sizes(
        slates_git::delta::Sizes {
          source: u64::try_from(b0.len()).unwrap(),
          target: u64::try_from(target.len()).unwrap(),
        },
        &mut delta,
      );
      slates_git::delta::write_insert(&target, &mut delta);
      tree_entries.push(("d1.bin", target_id));
      delta
    });
    tree_entries.sort_by_key(|(name, _)| *name);
    let mut tree = Vec::new();
    for (name, id) in &tree_entries {
      tree.extend_from_slice(b"100644 ");
      tree.extend_from_slice(name.as_bytes());
      tree.push(0);
      tree.extend_from_slice(id.as_bytes());
    }
    let tree_id = name_of(format, Kind::Tree, &tree).unwrap();
    let commit = format!(
      "tree {tree_id}\nauthor A <a@b.c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\nr5 b1\n"
    )
    .into_bytes();
    let commit_id = name_of(format, Kind::Commit, &commit).unwrap();
    let total = 4 + u32::from(ofs_delta.is_some());
    let mut pack = Vec::new();
    {
      let mut writer = slates_git::pack::Writer::new(format, total, &mut pack);
      let mut next = entry::PACK_HEADER_LEN;
      let (b0_off, after) = write_deflated_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::Whole(Kind::Blob),
          size: u64::try_from(b0.len()).unwrap(),
        },
        &b0,
      );
      next = after;
      if let Some(delta) = &ofs_delta {
        let (_, after) = write_deflated_entry(
          &mut writer,
          next,
          Header {
            representation: Representation::OfsDelta { base: b0_off },
            size: u64::try_from(delta.len()).unwrap(),
          },
          delta,
        );
        next = after;
      }
      for (kind, bytes) in [
        (Kind::Blob, &b1),
        (Kind::Tree, &tree),
        (Kind::Commit, &commit),
      ] {
        let (_, after) = write_deflated_entry(
          &mut writer,
          next,
          Header {
            representation: Representation::Whole(kind),
            size: u64::try_from(bytes.len()).unwrap(),
          },
          bytes,
        );
        next = after;
      }
      writer.finish().unwrap();
    }
    (pack, commit_id)
  }

  /// Drives one full pipelined push under explicit `admission_bytes` and returns `Ok(Received)` or
  /// `Err(PushFailed)`.
  async fn drive_pipelined_under_admission(
    repo: RepositoryId,
    req: &[u8],
    admission_bytes: u64,
    chunk_size: usize,
  ) -> Result<Received, crate::git_push::PushFailed> {
    let mut lender = crate::vcs_http::git::ThisShard;
    let mut push = crate::state::with_state(|state| {
      let mut push =
        ReceivePack::start(state, (&owner(), repo), false, &mut Vec::new(), Unpresented)
          .expect("start pipelined");
      push.admission = slates_git::Admission::new(admission_bytes);
      push
    })
    .expect("state");
    for piece in req.chunks(chunk_size) {
      push
        .input_pipelined(&mut lender, piece)
        .await
        .expect("lend")?;
    }
    push.end_pipelined(&mut lender).await.expect("lend")?;
    while push.is_resolving() {
      push
        .resolve_step_pipelined(&mut lender)
        .await
        .expect("lend")?;
    }
    Ok(answer_push(&mut push).await)
  }

  /// Builds a pack with an unresolvable `REF_DELTA -> OFS_DELTA (80 KiB)` pair followed by a
  /// `480 KiB` `Whole` blob (`< 520 KiB` so `RawPackReader` emits it into `ingest_raw_batch`,
  /// exercising `ReclaimForEntry` with unresolvable `waiting_ofs_bytes` -> `PastAdmission` without
  /// looping).
  fn build_unresolvable_ofs_plus_oversize_pack() -> (Vec<u8>, ObjectId) {
    let format = ObjectFormat::Sha1;
    let missing_base = ObjectId::from_bytes(format, &[0xAB; 20]).unwrap();
    let ref_delta = build_patch_delta(32, b"missing-base-00!");
    let ofs_insert = vec![b'O'; 80 * 1024];
    let mut ofs_delta = Vec::new();
    slates_git::delta::write_sizes(
      slates_git::delta::Sizes {
        source: 32,
        target: u64::try_from(ofs_insert.len()).unwrap(),
      },
      &mut ofs_delta,
    );
    slates_git::delta::write_insert(&ofs_insert, &mut ofs_delta);
    let huge = vec![b'H'; 480 * 1024];
    let huge_id = name_of(format, Kind::Blob, &huge).unwrap();
    let mut pack = Vec::new();
    {
      let mut writer = slates_git::pack::Writer::new(format, 3, &mut pack);
      let mut next = entry::PACK_HEADER_LEN;
      let (ref_off, after) = write_deflated_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::RefDelta { base: missing_base },
          size: u64::try_from(ref_delta.len()).unwrap(),
        },
        &ref_delta,
      );
      next = after;
      let (_, after) = write_deflated_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::OfsDelta { base: ref_off },
          size: u64::try_from(ofs_delta.len()).unwrap(),
        },
        &ofs_delta,
      );
      next = after;
      let _ = write_deflated_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::Whole(Kind::Blob),
          size: u64::try_from(huge.len()).unwrap(),
        },
        &huge,
      );
      writer.finish().unwrap();
    }
    (pack, huge_id)
  }

  /// Verifies Blocker 1 cases on a daemon of `shards` shards (both 1-shard and multi-core).
  fn run_r5_b1_on_shard_count(shards: u16, tag: &str) {
    let store = crate::test_store::TestStore::start(tag);
    let handle = store.handle();
    let daemon = crate::daemon::audit_daemon_of_configured(shards, move |config| {
      config.vcs_disk = Some(handle);
    });
    crate::test_store::keep_landed(&daemon);
    let repo_serial = make_repo(&daemon, &format!("{tag}-serial"));
    let repo_whole = make_repo(&daemon, &format!("{tag}-whole"));
    let repo_ofs = make_repo(&daemon, &format!("{tag}-ofs"));
    let repo_huge = make_repo(&daemon, &format!("{tag}-huge"));

    // Choose admission = 520 KiB (`Recent` cap = 520 / 8 = 65 KiB) with Entry 0 = 75 KiB
    // (> 65 KiB so serial `Recent` does NOT retain it, < 86 KiB 4-shard slot_cap so pipelined
    // `pending_batch` holds it deterministically on both 1-shard and 4-shard) and big Entry = 450 KiB.
    let admission_budget = 520 * 1024u64;
    let (pack_w, tip_w) = build_r5_b1_pack(75 * 1024, None, 450 * 1024);
    let req_w = build_request("", &tip_w.to_string(), b"refs/heads/main", &pack_w);
    let (pack_o, tip_o) = build_r5_b1_pack(75 * 1024, Some(80 * 1024), 450 * 1024);
    let req_o = build_request("", &tip_o.to_string(), b"refs/heads/main", &pack_o);
    let (pack_h, tip_h) = build_unresolvable_ofs_plus_oversize_pack();
    let req_h = build_request("", &tip_h.to_string(), b"refs/heads/main", &pack_h);

    let (tx, rx) = std::sync::mpsc::sync_channel::<(bool, bool, bool, bool)>(1);
    crate::daemon::observe_first(&daemon, move |_| {
      let task = slates_rt::futures::spawn(async move {
        let serial_ok =
          serial_push_accepts_under_admission(repo_serial, &req_w, admission_budget, 1).await;
        let whole_res =
          drive_pipelined_under_admission(repo_whole, &req_w, admission_budget, 16 * 1024).await;
        let whole_ok = matches!(
          whole_res.as_ref().ok().and_then(|r| r.outcomes.first()),
          Some(Outcome::Ok(_))
        );
        let ofs_res =
          drive_pipelined_under_admission(repo_ofs, &req_o, admission_budget, 16 * 1024).await;
        let ofs_ok = matches!(
          ofs_res.as_ref().ok().and_then(|r| r.outcomes.first()),
          Some(Outcome::Ok(_))
        );
        let huge_res =
          drive_pipelined_under_admission(repo_huge, &req_h, admission_budget, 16 * 1024).await;
        let huge_past = matches!(
          huge_res.as_ref().ok().and_then(|r| r.unpacked.as_ref()),
          Some(Err(slates_git::receive::PackRefused {
            why: slates_git::receive::PackRefusal::Unpack(
              slates_git::unpack::Refusal::PastAdmission(_)
            ),
            ..
          }))
        );
        let _ = tx.send((serial_ok, whole_ok, ofs_ok, huge_past));
      })
      .expect("spawn r5 b1");
      slates_rt::futures::detach(task).expect("detach");
    });
    let (serial_ok, whole_ok, ofs_ok, huge_past) = rx
      .recv_timeout(std::time::Duration::from_secs(30))
      .expect("r5 b1 recv");
    daemon.stop();
    assert!(
      serial_ok,
      "shards={shards}: serial oracle must accept 60 KiB + 440 KiB pack under 500 KiB admission"
    );
    assert!(
      whole_ok,
      "shards={shards}: streaming ingest must flush pending_batch/verify_pool before PastAdmission"
    );
    assert!(
      ofs_ok,
      "shards={shards}: streaming ingest must flush pending_batch + waiting_ofs_bytes before PastAdmission"
    );
    assert!(
      huge_past,
      "shards={shards}: unresolvable waiting_ofs_bytes + genuinely oversized entry must return PastAdmission without looping"
    );
  }

  /// R5 Blocker 1 (red-first): streaming Pass 1 `ingest_raw_slice_on_shard` must flush live
  /// `verify_pool`, `pending_batch`, `delta_pool`, and `waiting_ofs_bytes` holds before failing
  /// `PastAdmission` on both 1-shard and multi-core daemons, and never infinite-loop when waiting
  /// `OFS_DELTA`s depend on an unresolved `REF_DELTA`.
  #[test]
  fn w12_b1_r5_b1_streaming_ingest_flushes_pipeline_and_ofs_holds_before_past_admission() {
    run_r5_b1_on_shard_count(1, "w12-b1-r5-b1-1shard");
    run_r5_b1_on_shard_count(4, "w12-b1-r5-b1-4shard");
  }

  /// Generates a deterministic pseudo-random incompressible byte buffer of `len` bytes seeded by
  /// `seed` so DEFLATE-packed size stays close to `len`.
  fn make_incompressible_blob(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
      state ^= state << 13;
      state ^= state >> 7;
      state ^= state << 17;
      out.push(u8::try_from(state & 0xff).unwrap());
    }
    out
  }

  /// Builds a ~600 KiB multi-chunk pack for R5 Blocker 2 where Chunk 1 (300 KiB) contains
  /// incompressible Whole blobs + a Tree populating `TreeEdgeSet` + `whole_compressed` +
  /// `pending_batch` while every individual object stays <= 112 KiB so serial intake easily fits.
  fn build_r5_b2_two_chunk_pack() -> (Vec<u8>, ObjectId) {
    let format = ObjectFormat::Sha1;
    let blob_lens: [usize; 6] = [
      110 * 1024,
      110 * 1024,
      80 * 1024,
      100 * 1024,
      100 * 1024,
      100 * 1024,
    ];
    let mut blobs = Vec::new();
    let mut tree_entries = Vec::new();
    for (idx, &len) in blob_lens.iter().enumerate() {
      let bytes = make_incompressible_blob(u64::try_from(idx + 1).unwrap(), len);
      let id = name_of(format, Kind::Blob, &bytes).unwrap();
      tree_entries.push((format!("big-{idx:02}.bin"), id));
      blobs.push(bytes);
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
    let commit = format!(
      "tree {tree_id}\nauthor A <a@b.c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\nr5 b2\n"
    )
    .into_bytes();
    let commit_id = name_of(format, Kind::Commit, &commit).unwrap();
    let mut pack = Vec::new();
    {
      let total = u32::try_from(blobs.len() + 2).unwrap();
      let mut writer = slates_git::pack::Writer::new(format, total, &mut pack);
      let mut next = entry::PACK_HEADER_LEN;
      for blob in &blobs {
        let (_, after) = write_entry(
          &mut writer,
          next,
          Header {
            representation: Representation::Whole(Kind::Blob),
            size: u64::try_from(blob.len()).unwrap(),
          },
          blob,
        );
        next = after;
      }
      for (kind, bytes) in [(Kind::Tree, &tree), (Kind::Commit, &commit)] {
        let (_, after) = write_entry(
          &mut writer,
          next,
          Header {
            representation: Representation::Whole(kind),
            size: u64::try_from(bytes.len()).unwrap(),
          },
          bytes,
        );
        next = after;
      }
      writer.finish().unwrap();
    }
    (pack, commit_id)
  }

  /// Feeds `chunk2`, ends the pipelined push, resolves remaining deltas, and answers the push.
  async fn finish_chunk2_push(
    push: &mut ReceivePack,
    lender: &mut crate::vcs_http::git::ThisShard,
    chunk2: &[u8],
  ) -> Result<Received, crate::git_push::PushFailed> {
    push.input_pipelined(lender, chunk2).await.expect("lend")?;
    push.end_pipelined(lender).await.expect("lend")?;
    while push.is_resolving() {
      push.resolve_step_pipelined(lender).await.expect("lend")?;
    }
    Ok(answer_push(push).await)
  }

  /// Drives the two-chunk R5 Blocker 2 push on `repo` under `admission_limit`, returning
  /// `(left_before_chunk2, outcome)`.
  async fn drive_two_chunk_b2_push(
    repo: RepositoryId,
    req: &[u8],
    chunk1_len: usize,
    admission_limit: u64,
  ) -> (u64, Result<Received, crate::git_push::PushFailed>) {
    let mut lender = crate::vcs_http::git::ThisShard;
    let mut push = crate::state::with_state(|state| {
      let mut push =
        ReceivePack::start(state, (&owner(), repo), false, &mut Vec::new(), Unpresented)
          .expect("start b2");
      push.admission = slates_git::Admission::new(admission_limit);
      push
    })
    .expect("state");
    let (chunk1, chunk2) = req.split_at(chunk1_len);
    let chunk2_u64 = u64::try_from(chunk2.len()).unwrap();
    for piece in chunk1.chunks(32 * 1024) {
      if let Err(err) = push
        .input_pipelined(&mut lender, piece)
        .await
        .expect("lend")
      {
        return (push.admission.left(), Err(err));
      }
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    while push.admission.left() >= chunk2_u64 && std::time::Instant::now() < deadline {
      if let Err(err) = push.input_pipelined(&mut lender, &[]).await.expect("lend") {
        return (push.admission.left(), Err(err));
      }
      slates_rt::futures::yield_now().await;
    }
    let left_before_chunk2 = push.admission.left();
    let outcome = finish_chunk2_push(&mut push, &mut lender, chunk2).await;
    (left_before_chunk2, outcome)
  }

  /// R5 Blocker 2 (red-first): multi-chunk `input_pipelined` must reclaim live pipeline/cache
  /// holds BEFORE `input_request_step_on_shard` -> `Session::note_pack_bytes` whenever
  /// `admission.left() < arriving_chunk.len()`, matching serial `Session::input_into`.
  #[test]
  fn w12_b1_r5_b2_multi_chunk_input_pipelined_reclaims_holds_before_note_pack_bytes() {
    let store = crate::test_store::TestStore::start("w12-b1-r5-b2-chunks");
    let handle = store.handle();
    let daemon = crate::daemon::audit_daemon_of_configured(4, move |config| {
      config.vcs_disk = Some(handle);
    });
    crate::test_store::keep_landed(&daemon);
    let repo_serial = make_repo(&daemon, "w12-b1-r5-b2-serial");
    let repo_pipe = make_repo(&daemon, "w12-b1-r5-b2-pipe");

    let (pack, tip) = build_r5_b2_two_chunk_pack();
    let req = build_request("", &tip.to_string(), b"refs/heads/main", &pack);
    let admission_limit = 820_000u64;
    let chunk1_len = 300 * 1024usize;
    let chunk2_u64 = u64::try_from(req.len() - chunk1_len).unwrap();
    assert!(req.len() > chunk1_len + 280 * 1024);

    let (tx, rx) =
      std::sync::mpsc::sync_channel::<(bool, u64, Result<Received, crate::git_push::PushFailed>)>(
        1,
      );
    crate::daemon::observe_first(&daemon, move |_| {
      let task = slates_rt::futures::spawn(async move {
        let serial_ok =
          serial_push_accepts_under_admission(repo_serial, &req, admission_limit, 16 * 1024).await;
        let (left_before_chunk2, outcome) =
          drive_two_chunk_b2_push(repo_pipe, &req, chunk1_len, admission_limit).await;
        let _ = tx.send((serial_ok, left_before_chunk2, outcome));
      })
      .expect("spawn r5 b2");
      slates_rt::futures::detach(task).expect("detach");
    });
    let (serial_ok, left_before_chunk2, outcome) = rx
      .recv_timeout(std::time::Duration::from_secs(30))
      .expect("r5 b2 recv");
    daemon.stop();
    assert!(
      serial_ok,
      "serial oracle must accept 600 KiB pack under {admission_limit} B admission"
    );
    assert!(
      left_before_chunk2 < chunk2_u64,
      "precondition: Chunk 1 live holds must drop left ({left_before_chunk2}) below Chunk 2 ({chunk2_u64})"
    );
    let rec = outcome
      .expect("Chunk 2 must reclaim live holds instead of PushFailed::Exchange(PastAdmission)");
    assert!(
      matches!(rec.outcomes.first(), Some(Outcome::Ok(_))),
      "multi-chunk push must succeed, got {rec:?}"
    );
  }

  /// Builds a thin pack for R5 Blocker 3: `blob_count` small `Whole` blobs + 1 `Whole` Tree
  /// referencing all of them plus `ext_child` (populating `TreeEdgeSet`), 1 external `REF_DELTA`
  /// against `ext_base_id`, and 1 `Whole` Commit with parent `seed_commit_id`.
  fn build_r5_b3_thin_pack(
    blob_count: u32,
    ext_base: &[u8],
    ext_base_id: ObjectId,
    seed_commit_id: ObjectId,
  ) -> (Vec<u8>, ObjectId) {
    let format = ObjectFormat::Sha1;
    let patch = b"r5-b3-thin-patch";
    let target_len = (32 * 1024usize).min(ext_base.len());
    let mut ext_child = ext_base[..target_len].to_vec();
    ext_child[..patch.len()].copy_from_slice(patch);
    let ext_child_id = name_of(format, Kind::Blob, &ext_child).unwrap();
    let mut delta = Vec::new();
    slates_git::delta::write_sizes(
      slates_git::delta::Sizes {
        source: u64::try_from(ext_base.len()).unwrap(),
        target: u64::try_from(ext_child.len()).unwrap(),
      },
      &mut delta,
    );
    slates_git::delta::write_insert(patch, &mut delta);
    let copy_len = u64::try_from(ext_child.len() - patch.len()).unwrap();
    let copy_off = u64::try_from(patch.len()).unwrap();
    slates_git::delta::write_copy(copy_off, copy_len, &mut delta).unwrap();

    let mut tree_entries = vec![("z-ext.bin".to_string(), ext_child_id)];
    let mut blobs = Vec::with_capacity(usize::try_from(blob_count).unwrap());
    for idx in 0..blob_count {
      let body = format!("r5-b3-leaf-{idx:05}\n").into_bytes();
      let id = name_of(format, Kind::Blob, &body).unwrap();
      tree_entries.push((format!("f-{idx:05}.txt"), id));
      blobs.push(body);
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
    let commit = format!(
      "tree {tree_id}\nparent {seed_commit_id}\nauthor A <a@b.c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\nr5 b3 thin\n"
    )
    .into_bytes();
    let commit_id = name_of(format, Kind::Commit, &commit).unwrap();

    let total = blob_count + 3;
    let mut pack = Vec::new();
    {
      let mut writer = slates_git::pack::Writer::new(format, total, &mut pack);
      let mut next = entry::PACK_HEADER_LEN;
      for body in &blobs {
        let (_, after) = write_deflated_entry(
          &mut writer,
          next,
          Header {
            representation: Representation::Whole(Kind::Blob),
            size: u64::try_from(body.len()).unwrap(),
          },
          body,
        );
        next = after;
      }
      let (_, after) = write_deflated_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::Whole(Kind::Tree),
          size: u64::try_from(tree.len()).unwrap(),
        },
        &tree,
      );
      next = after;
      let (_, after) = write_deflated_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::Whole(Kind::Commit),
          size: u64::try_from(commit.len()).unwrap(),
        },
        &commit,
      );
      next = after;
      let _ = write_deflated_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::RefDelta { base: ext_base_id },
          size: u64::try_from(delta.len()).unwrap(),
        },
        &delta,
      );
      writer.finish().unwrap();
    }
    (pack, commit_id)
  }

  /// Seeds `repo` with a commit holding one `base_len`-byte blob and returns `(base_bytes,
  /// base_id, commit_id)`.
  async fn seed_external_base_repo(
    repo: RepositoryId,
    base_len: usize,
  ) -> (Vec<u8>, ObjectId, ObjectId) {
    let format = ObjectFormat::Sha1;
    let mut base = vec![b'E'; base_len];
    base[..16].copy_from_slice(b"r5-b3-ext-base0!");
    let base_id = name_of(format, Kind::Blob, &base).unwrap();
    let mut tree = Vec::new();
    tree.extend_from_slice(b"100644 z-ext.bin\0");
    tree.extend_from_slice(base_id.as_bytes());
    let tree_id = name_of(format, Kind::Tree, &tree).unwrap();
    let commit = format!(
      "tree {tree_id}\nauthor A <a@b.c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\nseed ext\n"
    )
    .into_bytes();
    let commit_id = name_of(format, Kind::Commit, &commit).unwrap();
    let mut pack = Vec::new();
    {
      let mut writer = slates_git::pack::Writer::new(format, 3, &mut pack);
      let mut next = entry::PACK_HEADER_LEN;
      for (kind, bytes) in [
        (Kind::Blob, &base),
        (Kind::Tree, &tree),
        (Kind::Commit, &commit),
      ] {
        let (_, after) = write_deflated_entry(
          &mut writer,
          next,
          Header {
            representation: Representation::Whole(kind),
            size: u64::try_from(bytes.len()).unwrap(),
          },
          bytes,
        );
        next = after;
      }
      writer.finish().unwrap();
    }
    let req = build_request("", &commit_id.to_string(), b"refs/heads/main", &pack);
    let rec = drive_full_push(repo, req).await;
    assert!(matches!(rec.outcomes.first(), Some(Outcome::Ok(_))));
    (base, base_id, commit_id)
  }

  /// Seeds `repo` with an external `base_len` blob, feeds a `blob_count`-leaf thin pack that
  /// populates `TreeEdgeSet`, pins `admission.left()` to `pinned_left` before Pass 2B, and runs
  /// resolve + answer.
  async fn drive_thin_pinned_outside_push(
    repo: RepositoryId,
    blob_count: u32,
    base_len: usize,
    pinned_left: u64,
  ) -> Received {
    let mut lender = crate::vcs_http::git::ThisShard;
    let (base, base_id, seed) = seed_external_base_repo(repo, base_len).await;
    let (thin, tip) = build_r5_b3_thin_pack(blob_count, &base, base_id, seed);
    let req = build_request(
      &seed.to_string(),
      &tip.to_string(),
      b"refs/heads/main",
      &thin,
    );
    let mut push = crate::state::with_state(|state| {
      ReceivePack::start(state, (&owner(), repo), false, &mut Vec::new(), Unpresented)
        .expect("start b3")
    })
    .expect("state");
    for piece in req.chunks(16 * 1024) {
      push
        .input_pipelined(&mut lender, piece)
        .await
        .expect("lend")
        .expect("input b3");
    }
    push
      .end_pipelined(&mut lender)
      .await
      .expect("lend")
      .expect("end b3");
    assert!(push.is_resolving() && push.session.has_tree_edges());
    let pin = push
      .admission
      .hold(push.admission.left().saturating_sub(pinned_left))
      .expect("pin b3");
    while push.is_resolving() {
      push
        .resolve_step_pipelined(&mut lender)
        .await
        .expect("lend")
        .expect("resolve b3");
    }
    let rec = answer_push(&mut push).await;
    push.admission.release(pin);
    rec
  }

  /// R5 Blocker 3 (red-first): Pass 2B thin-pack `extract_outside_on_shard` must invalidate
  /// optional `TreeEdgeSet` holds on `PastAdmission` or `IndexedObjects::refused()`, retrying once
  /// so recoverable thin pushes succeed, and reporting `Refusal::PastAdmission` (NEVER
  /// `DeltaBaseMissing`) when genuinely over admission after invalidation.
  #[test]
  fn w12_b1_r5_b3_extract_outside_invalidates_tree_edges_and_reports_past_admission() {
    let store = crate::test_store::TestStore::start("w12-b1-r5-b3-outside");
    let handle = store.handle();
    let daemon = crate::daemon::audit_daemon_of_configured(4, move |config| {
      config.vcs_disk = Some(handle);
    });
    crate::test_store::keep_landed(&daemon);
    let repo_ok = make_repo(&daemon, "w12-b1-r5-b3-ok");
    let repo_past = make_repo(&daemon, "w12-b1-r5-b3-past");

    let (tx, rx) = std::sync::mpsc::sync_channel::<(Received, Received)>(1);
    crate::daemon::observe_first(&daemon, move |_| {
      let task = slates_rt::futures::spawn(async move {
        // (a) Recoverable: 2,500-blob TreeEdgeSet (~92 KiB) + 450 KiB base pinned at 430 KiB.
        let rec_a = drive_thin_pinned_outside_push(repo_ok, 2500, 450 * 1024, 430 * 1024).await;
        // (b) Over admission even after invalidating TreeEdgeSet: 192 KiB base pinned at 24 KiB.
        let rec_b = drive_thin_pinned_outside_push(repo_past, 1600, 192 * 1024, 24 * 1024).await;
        let _ = tx.send((rec_a, rec_b));
      })
      .expect("spawn r5 b3");
      slates_rt::futures::detach(task).expect("detach");
    });
    let (rec_a, rec_b) = rx
      .recv_timeout(std::time::Duration::from_secs(30))
      .expect("r5 b3 recv");
    daemon.stop();
    assert!(
      matches!(rec_a.outcomes.first(), Some(Outcome::Ok(_))),
      "Blocker 3a: thin pack must invalidate TreeEdgeSet and succeed, got {rec_a:?}"
    );
    assert!(
      matches!(
        rec_b.unpacked,
        Some(Err(slates_git::receive::PackRefused {
          why: slates_git::receive::PackRefusal::Unpack(
            slates_git::unpack::Refusal::PastAdmission(_)
          ),
          ..
        }))
      ),
      "Blocker 3b: over-admission thin pack must report PastAdmission (NEVER DeltaBaseMissing), got {:?}",
      rec_b.unpacked
    );
  }

  /// Builds a pack containing one 16 KiB `Whole` base blob plus `star_count` valid 4-byte
  /// zero-byte-target `OFS_DELTA` children (tiny `delta_bytes`, `target == 0`, root `16 KiB` below
  /// the inline digest cap, exercising the per-node structural floor in `total_work_bytes`).
  fn build_zero_target_ofs_star_pack(star_count: u32) -> (Vec<u8>, ObjectId) {
    let format = ObjectFormat::Sha1;
    let base = vec![b'0'; 16_384];
    let empty_id = name_of(format, Kind::Blob, b"").unwrap();
    let mut zero_delta = Vec::new();
    slates_git::delta::write_sizes(
      slates_git::delta::Sizes {
        source: u64::try_from(base.len()).unwrap(),
        target: 0,
      },
      &mut zero_delta,
    );
    let mut tree = Vec::new();
    tree.extend_from_slice(b"100644 empty.txt\0");
    tree.extend_from_slice(empty_id.as_bytes());
    let tree_id = name_of(format, Kind::Tree, &tree).unwrap();
    let commit = format!(
      "tree {tree_id}\nauthor A <a@b.c> 1700000000 +0000\ncommitter A <a@b.c> 1700000000 +0000\n\nzero star\n"
    )
    .into_bytes();
    let commit_id = name_of(format, Kind::Commit, &commit).unwrap();
    let mut pack = Vec::new();
    {
      let mut writer = slates_git::pack::Writer::new(format, star_count + 3, &mut pack);
      let mut next = entry::PACK_HEADER_LEN;
      let (base_off, after) = write_deflated_entry(
        &mut writer,
        next,
        Header {
          representation: Representation::Whole(Kind::Blob),
          size: u64::try_from(base.len()).unwrap(),
        },
        &base,
      );
      next = after;
      for _ in 0..star_count {
        let (_, after) = write_deflated_entry(
          &mut writer,
          next,
          Header {
            representation: Representation::OfsDelta { base: base_off },
            size: u64::try_from(zero_delta.len()).unwrap(),
          },
          &zero_delta,
        );
        next = after;
      }
      for (kind, bytes) in [(Kind::Tree, &tree), (Kind::Commit, &commit)] {
        let (_, after) = write_deflated_entry(
          &mut writer,
          next,
          Header {
            representation: Representation::Whole(kind),
            size: u64::try_from(bytes.len()).unwrap(),
          },
          bytes,
        );
        next = after;
      }
      writer.finish().unwrap();
    }
    (pack, commit_id)
  }

  /// R5 Polish P3 (red-first): single-tree inline delta cap must use SHA-1/digest throughput over
  /// `PROVISION_FLOOR_NS` (not raw BLAKE3 `group_bytes`) AND enforce the per-node structural floor
  /// so both a 256 KiB single-child delta tree and a 2,700 zero-byte-target delta star offload to
  /// `DeltaForestPool` instead of stalling Shard 0 inline.
  #[test]
  fn w12_b1_r5_p3_inline_delta_cap_uses_digest_rate_and_offloads_zero_target_star() {
    let store = crate::test_store::TestStore::start("w12-b1-r5-p3-inline");
    let handle = store.handle();
    let daemon = crate::daemon::audit_daemon_of_configured(4, move |config| {
      config.vcs_disk = Some(handle);
      // Pin release-scale BLAKE3 (~4 GB/s -> group_bytes ~1 MiB) vs SHA-1/MD5 (~400 MB/s ->
      // inline_delta_bytes ~20 KiB) so the test is hardware- and build-profile-independent.
      config.blake3_bytes_per_second = 4_000_000_000;
      config.svn_digest_bytes_per_second = 400_000_000;
    });
    crate::test_store::keep_landed(&daemon);
    let repo_blob = make_repo(&daemon, "w12-b1-r5-p3-blob");
    let repo_star = make_repo(&daemon, "w12-b1-r5-p3-star");

    // (a) Single OFS_DELTA tree: 256 KiB base + 1 child (total_work = 512 KiB < BLAKE3 group_bytes
    // ~1 MiB, but >> SHA-1/digest PROVISION_FLOOR_NS slice).
    let (pack_a, tip_a, _) = build_single_ofs_chain_pack(256 * 1024, 1);
    let req_a = build_request("", &tip_a.to_string(), b"refs/heads/main", &pack_a);
    // (b) 2,700 zero-byte-target OFS_DELTA star on an empty base.
    let (pack_b, tip_b) = build_zero_target_ofs_star_pack(2_700);
    let req_b = build_request("", &tip_b.to_string(), b"refs/heads/main", &pack_b);

    let (tx, rx) = std::sync::mpsc::sync_channel::<(bool, bool, Received, Received)>(1);
    crate::daemon::observe_first(&daemon, move |_| {
      let task = slates_rt::futures::spawn(async move {
        let mut lender = crate::vcs_http::git::ThisShard;
        let mut results = Vec::new();
        for (repo, req) in [(repo_blob, req_a), (repo_star, req_b)] {
          let mut push = crate::state::with_state(|state| {
            ReceivePack::start(state, (&owner(), repo), false, &mut Vec::new(), Unpresented)
              .expect("start p3")
          })
          .expect("state");
          for piece in req.chunks(16 * 1024) {
            push
              .input_pipelined(&mut lender, piece)
              .await
              .expect("lend")
              .expect("input");
          }
          push
            .end_pipelined(&mut lender)
            .await
            .expect("lend")
            .expect("end");
          while push.is_resolving() {
            push
              .resolve_step_pipelined(&mut lender)
              .await
              .expect("lend")
              .expect("resolve");
          }
          let offloaded = push.delta_pool.ever_initialized();
          let rec = answer_push(&mut push).await;
          results.push((offloaded, rec));
        }
        let (off_b, rec_b) = results.pop().unwrap();
        let (off_a, rec_a) = results.pop().unwrap();
        let _ = tx.send((off_a, off_b, rec_a, rec_b));
      })
      .expect("spawn r5 p3");
      slates_rt::futures::detach(task).expect("detach");
    });
    let (off_a, off_b, rec_a, rec_b) = rx
      .recv_timeout(std::time::Duration::from_secs(30))
      .expect("r5 p3 recv");
    daemon.stop();
    assert!(matches!(rec_a.outcomes.first(), Some(Outcome::Ok(_))));
    assert!(matches!(rec_b.outcomes.first(), Some(Outcome::Ok(_))));
    assert!(
      off_a,
      "256 KiB base + 1 child (512 KiB work) must offload to DeltaForestPool under digest-rate inline cap"
    );
    assert!(
      off_b,
      "2,700 zero-byte-target delta star must offload to DeltaForestPool under structural floor"
    );
  }
}
