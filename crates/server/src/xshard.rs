//! Cross-shard calls for the daemon's own loops (§4.3 "cross-shard work is a message on a bounded ring";
//! D-7 "one owning shard per volume; bridge queues pinned to the owner"): run a closure on another
//! shard's state and, when the caller needs it, await the result on this shard. The fleet's record plane
//! uses it to reach every owner shard's volumes from the control shard, which alone holds the peer
//! sessions: a seal is walked where its volume lives, its archive moved to the coordinator by value, and
//! the placement recorded back where the volume lives.
//!
//! The mechanism is the one the verbs' forward and the NFS bridge queue already use — a `Control::Spawn`
//! to the target shard, whose task runs the work under that shard's `with_state` and spawns a task back
//! that delivers the result — with the reply kept in a per-shard thread-local pending map (no lock, D-7)
//! and the awaiting task woken. Every call is bounded: a spawn is refused typed (`ControlFull`) at the
//! shard's admission bound rather than queued without limit, and an awaited call is raced against a
//! deadline ([`call_within`]) so a shard that never answers cannot hold the caller forever (banned item
//! 8). A closure whose result no one needs runs fire-and-forget ([`run_on`]), which is not a swallowed
//! error (banned item 9): the work runs to completion on its shard, or the spawn is refused to the caller.
//! A call to the caller's own shard runs the closure directly, so the same code path serves one shard and
//! many (R8).
//!
//! What goes back is never refused for want of room (§4.3, goal 238, A-296): a reply, a scatter part's result or a
//! call's answer that meets the origin's full control channel is kept by the sending shard's carrier ([`carrier`]),
//! behind anything kept for the same shard, for as long as that shard lives. The carrier asks the full shard to tell it
//! when its channel next has room (A-279's room wake, `slates_rt::room`) and sends what it keeps when the drain that
//! made the room says so, with no timer. It needs no task per message, so neither a full task arena nor the runtime's
//! admission, where a task refused there answers its client, can refuse one; what it keeps answers requests in flight,
//! which bound it (`DaemonConfig::kept_bound`), and every wait is counted ([`room_waits`]). Measured on main 80be552a
//! before: 4,074 to 4,518 results a run of the 3,000-client load rung dropped after one coordinator period's wait. A
//! scatter's part on its way out waits for room the same way, in its target's own time ([`given_room_in_shard_time`], A-426).

use std::any::Any;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::task::{Context, Poll, Waker};

use slates_rt::control::Control;
use slates_rt::error::RtError;
use slates_rt::registry;
use slates_rt::task::SpawnRequest;

use crate::state::{self, ShardState};

thread_local! {
  /// Calls this shard has sent to another and is awaiting the result of, by call id; only this shard's
  /// thread touches it, so it needs no lock (D-7: no locks on data paths).
  static PENDING: RefCell<BTreeMap<u64, Slot>> = const { RefCell::new(BTreeMap::new()) };
  /// The next call id this shard hands out.
  static NEXT_CALL: Cell<u64> = const { Cell::new(1) };
}

/// A call awaiting its result: the result once it lands (type-erased for the map, downcast by the
/// awaiting future), and the waker of the task awaiting it.
struct Slot {
  result: Option<Box<dyn Any + Send>>,
  waker: Option<Waker>,
}

fn register() -> u64 {
  let id = NEXT_CALL.with(|next| {
    let id = next.get();
    next.set(id.wrapping_add(1));
    id
  });
  PENDING.with(|map| {
    map.borrow_mut().insert(
      id,
      Slot {
        result: None,
        waker: None,
      },
    )
  });
  id
}

fn forget(id: u64) {
  PENDING.with(|map| map.borrow_mut().remove(&id));
}

/// Hands a call's result to the awaiting task and wakes it (run on the origin shard, by the task the
/// target spawned back). A call already forgotten (timed out) drops the result.
fn deliver(id: u64, result: Box<dyn Any + Send>) {
  PENDING.with(|map| {
    if let Some(slot) = map.borrow_mut().get_mut(&id) {
      slot.result = Some(result);
      if let Some(waker) = slot.waker.take() {
        waker.wake();
      }
    }
  });
}

std::thread_local! {
  /// [`run_on_counted`]'s refused spawns on this thread: work that never ran on its shard. Per thread, so each shard
  /// reports its own, and never through the shard's state, which a caller may be borrowing.
  static RUN_REFUSED: Cell<u64> = const { Cell::new(0) };
}

/// [`run_on`] for a caller with nothing to do on a refusal (a placement fact recorded on its owner shard, which the
/// next period re-derives): the refusal is counted on this thread (`xshard.run_refused`), where eight callers dropped
/// it before 2026-10-07.
pub fn run_on_counted(
  origin: u16,
  shard: u16,
  work: impl FnOnce(&mut ShardState) + Send + 'static,
) {
  if run_on(origin, shard, work).is_err() {
    RUN_REFUSED.with(|count| count.set(count.get().saturating_add(1)));
  }
}

/// The spawns [`run_on_counted`] saw refused on this thread, so far.
pub fn run_refused() -> u64 {
  RUN_REFUSED.with(Cell::get)
}

/// Format: the status counter of refused cross-shard runs ([`run_on_counted`]).
pub(crate) const RUN_REFUSED_COUNTER: &str = "xshard.run_refused";

/// Runs `work` on `shard`'s state — directly when `shard` is this shard (`origin`), else as a task there —
/// delivering nothing back. The spawn is refused typed at the target's admission bound.
pub fn run_on(
  origin: u16,
  shard: u16,
  work: impl FnOnce(&mut ShardState) + Send + 'static,
) -> Result<(), RtError> {
  if shard == origin {
    state::with_state_counted(work);
    return Ok(());
  }
  let task = SpawnRequest::new(
    Box::pin(async move {
      state::with_state_counted(work);
    }),
    None,
  );
  registry::send_control(shard, Control::Spawn(Box::new(task)))
}

/// The future a call's result arrives on: ready when the target's task delivered it, or at once when the
/// call ran on this shard; `None` if the target's state was unavailable, the call was delivered back
/// as something else, or the entry vanished.
pub struct CrossShardCall<T> {
  /// The shard the call runs on, whose own time [`within_shard_time`] judges the wait by.
  target: u16,
  id: Option<u64>,
  ready: Option<Option<T>>,
  // The registration belongs to this thread; neither polling nor dropping may migrate it.
  _thread: PhantomData<*const ()>,
}

impl<T> Drop for CrossShardCall<T> {
  fn drop(&mut self) {
    if let Some(id) = self.id.take() {
      forget(id);
    }
  }
}

// The call holds no self-reference (an id, an optional ready value, a marker), so moving it is sound.
impl<T> Unpin for CrossShardCall<T> {}

impl<T: 'static> Future for CrossShardCall<T> {
  type Output = Option<T>;

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<T>> {
    let this = self.get_mut();
    if let Some(ready) = this.ready.take() {
      return Poll::Ready(ready);
    }
    let Some(id) = this.id else {
      return Poll::Ready(None);
    };
    PENDING.with(|map| {
      let mut map = map.borrow_mut();
      let Some(slot) = map.get_mut(&id) else {
        return Poll::Ready(None);
      };
      match slot.result.take() {
        Some(result) => {
          map.remove(&id);
          Poll::Ready(result.downcast::<Option<T>>().ok().and_then(|boxed| *boxed))
        }
        None => {
          slot.waker = Some(cx.waker().clone());
          Poll::Pending
        }
      }
    })
  }
}

/// A one-shot answer this shard awaits from whichever shard meets its event (a forwarded write's deferred completion,
/// `crate::verbs::await_deferred_completion`): the call, awaited here, judged in `target`'s time, and the id
/// [`answer_awaited`] completes it by from any shard. Dropping the call forgets the registration, so a late answer is
/// dropped where it lands.
pub(crate) fn awaited<T: 'static>(target: u16) -> (CrossShardCall<T>, u64) {
  let id = register();
  (
    CrossShardCall {
      target,
      id: Some(id),
      ready: None,
      _thread: PhantomData,
    },
    id,
  )
}

/// Completes `id`, a call [`awaited`] registered on shard `origin`, with `value`: carried there as any result is
/// ([`send_back`]), so it may be sent from inside a step of `origin` itself.
pub(crate) fn answer_awaited<T: Send + 'static>(origin: u16, id: u64, value: T) {
  send_back(
    origin,
    SpawnRequest::new(
      Box::pin(async move {
        deliver(id, Box::new(Some(value)));
      }),
      None,
    ),
  );
}

/// Sends `back`, the task that carries a result home to `origin` (a reply to its client, an awaited call's answer): at
/// once when `origin`'s control channel has room, else kept by this shard's carrier until it has ([`carry`]), for as
/// long as `origin` lives (§4.3: backpressure, never a drop). Only an origin gone (its client with it) leaves the result
/// undelivered, counted on this shard (`xshard.reply_dropped`). The caller holds nothing while the result waits.
///
/// History: before 2026-10-07 every refusal dropped the result at once and unseen. Until 2026-11-18 one still refused
/// after a coordinator period was dropped: about 4,300 a run of the 3,000-client rung on main, every one an
/// acknowledgement scatter's part. The merge of agents/perf-replies that day made each wait in its own task while its
/// origin lived, which a full arena could refuse; the carrier needs no task of its own.
pub fn send_back(origin: u16, back: SpawnRequest) {
  if carry(origin, Control::Spawn(Box::new(back))).is_err() {
    state::with_state_counted(|s| s.count(REPLY_DROPPED, 1));
  }
}

/// Sends `message` to `target` at once, or keeps it for this shard's carrier ([`carrier`]) when `target`'s control
/// channel is full, or when messages for `target` are kept already, so they reach it in the order they were sent. A kept
/// message waits for room for as long as `target` lives. Nothing is spawned for it, so neither this shard's task arena
/// nor a borrow of its runtime can refuse it: a task refused at admission is dropped inside the runtime's admission,
/// where no task can be spawned, and its guard answers its client through here ([`AnswerUnstarted`]).
///
/// Refused, with the message dropped and every reply guard in it standing down, so the caller counts the loss: `target`
/// gone; or a full channel while no carrier runs (before the shard's start spawns it, after its shutdown), or with the
/// most messages kept that [`crate::config::DaemonConfig::kept_bound`] allows, which the requests in flight never reach
/// (counted `xshard.keep_refused`).
///
/// **What bounds the waiting (CLAUDE.md §2 item 8).** A kept message is a reply or a result another shard waits for: a
/// client's reply (each client holds at most its region's `slots` of credit), an acknowledgement part's result (at most
/// `ack_scatter_bound` scatters a shard), or what a task awaits or sends (a call's result, a connection's end). So
/// what a shard keeps is at most what the daemon has in flight, and the derived bound is that sum. Every kept message is
/// counted as a wait for room ([`room_waits`]).
fn carry(target: u16, message: Control) -> Result<(), RtError> {
  // Through `try_with`: a message sent from a value dropped in the thread's local storage teardown (a write-back's
  // footprint through `run_on_waiting`) finds no keeper and no carrier left, and is refused as one sent after the
  // shard's shutdown is, its reply guards standing down.
  let Ok(behind) = KEPT.try_with(|kept| {
    kept.try_borrow().is_ok_and(|kept| {
      kept
        .queues
        .get(&target)
        .is_some_and(|queue| !queue.is_empty())
    })
  }) else {
    discarding_unsent(|| drop(message));
    return Err(RtError::ControlFull { shard: target });
  };
  let unsent = if behind {
    message
  } else {
    match registry::send_control_or_return(target, message) {
      Ok(()) => return Ok(()),
      Err(registry::RefusedControl {
        error: RtError::ControlFull { .. },
        message: Some(unsent),
      }) => unsent,
      Err(refused) => {
        discarding_unsent(|| drop(refused.message));
        return Err(refused.error);
      }
    }
  };
  match keep(target, unsent) {
    Ok(carrier) => {
      if let Some(carrier) = carrier {
        carrier.wake();
      }
      Ok(())
    }
    Err(unkept) => {
      discarding_unsent(|| drop(unkept));
      Err(RtError::ControlFull { shard: target })
    }
  }
}

/// Puts `message` behind what this shard keeps for `target`, counted as a wait for room: the carrier's waker, for the
/// caller to wake once the keeper is let go, when this is the first message kept for `target` and the carrier waits
/// (it must ask `target` for room, [`asked_for_room`]). A message kept behind others needs no wake: every poll of the
/// carrier that leaves messages kept for `target` asks it, and the first one's wake brought such a poll. The message
/// back, unkept, when no carrier runs, the bound is reached (both counted `xshard.keep_refused`), or the keeper is
/// borrowed, which nothing allows: the keeper is borrowed only inside this module's functions, and none of them keeps
/// while it holds the borrow.
fn keep(target: u16, message: Control) -> Result<Option<Waker>, Control> {
  KEPT.with(|kept| {
    let Ok(mut kept) = kept.try_borrow_mut() else {
      return Err(message);
    };
    let Some(bound) = kept.bound else {
      kept.refused = kept.refused.saturating_add(1);
      return Err(message);
    };
    if kept.held >= bound {
      kept.refused = kept.refused.saturating_add(1);
      return Err(message);
    }
    kept.held = kept.held.saturating_add(1);
    let queue = kept.queues.entry(target).or_default();
    let first = queue.is_empty();
    queue.push_back((message, RoomWait::begin()));
    Ok(if first { kept.carrier.take() } else { None })
  })
}

/// Sends what this shard keeps, each target's messages in order until its channel is full: the targets whose channels
/// are still full, which the carrier asks for room. What was kept for a target that is gone is let go of
/// ([`let_go_of`]): its clients went with it.
fn flush_kept() -> Vec<u16> {
  let mut gone = Vec::new();
  let full = KEPT.with(|kept| {
    // Never borrowed here: the keeper is borrowed only inside this module's functions, and none of them keeps while it
    // holds the borrow (a message let go of is dropped after the borrow ends).
    let Ok(mut kept) = kept.try_borrow_mut() else {
      return Vec::new();
    };
    for (target, queue) in &mut kept.queues {
      flush_queue(*target, queue, &mut gone);
    }
    kept.queues.retain(|_, queue| !queue.is_empty());
    kept.held = kept.queues.values().map(VecDeque::len).sum();
    kept.queues.keys().copied().collect()
  });
  let_go_of(gone);
  full
}

/// Sends what this shard keeps for `target`, in order until its channel is full: the carrier's second try, after it
/// asked `target` for room. A target gone lets go of it ([`let_go_of`]).
fn flush_kept_for(target: u16) {
  let mut gone = Vec::new();
  KEPT.with(|kept| {
    let Ok(mut kept) = kept.try_borrow_mut() else {
      return;
    };
    let Some(queue) = kept.queues.get_mut(&target) else {
      return;
    };
    flush_queue(target, queue, &mut gone);
    if queue.is_empty() {
      kept.queues.remove(&target);
    }
    kept.held = kept.queues.values().map(VecDeque::len).sum();
  });
  let_go_of(gone);
}

/// Takes what this shard keeps for `target` out of the keeper, for [`let_go_of`]: `target` has left its loop and will
/// never drain its channel again.
fn take_kept_for(target: u16) -> Vec<(Option<Control>, RoomWait)> {
  KEPT.with(|kept| {
    kept.try_borrow_mut().map_or_else(
      |_| Vec::new(),
      |mut kept| {
        let queue = kept.queues.remove(&target).unwrap_or_default();
        kept.held = kept.held.saturating_sub(queue.len());
        queue
          .into_iter()
          .map(|(message, wait)| (Some(message), wait))
          .collect()
      },
    )
  })
}

/// Asks `target`, whose control channel refused a send, to tell this shard when that channel next has room, for the task
/// polled now (`slates_rt::futures::want_room`; A-279's room wake, `slates_rt::room`). The caller then tries its send
/// once more and waits only if that try is refused too: either the try finds the room a drain made meanwhile, or that
/// drain finds the ask and wakes the task. `false` when `target` has left its loop, so it will never drain again. An ask
/// refused otherwise is counted (`xshard.room_wait_refused`) and answers `true`, so the try is made all the same: only a
/// task's poll on a shard can ask, which every caller is, so it is a tripwire.
fn asked_for_room(target: u16) -> bool {
  match slates_rt::futures::want_room(target) {
    Ok(()) => true,
    Err(RtError::ShardGone { .. }) => false,
    Err(_) => {
      state::with_state_counted(|s| s.count(ROOM_WAIT_REFUSED, 1));
      true
    }
  }
}

/// Sends `queue`'s messages to `target` in order until its channel is full (the rest stay, the first refused at the
/// front); a target gone moves them all to `gone`. A sent message's wait ends as its [`RoomWait`] drops.
fn flush_queue(
  target: u16,
  queue: &mut VecDeque<(Control, RoomWait)>,
  gone: &mut Vec<(Option<Control>, RoomWait)>,
) {
  while let Some((message, wait)) = queue.pop_front() {
    match registry::send_control_or_return(target, message) {
      Ok(()) => {}
      Err(registry::RefusedControl {
        error: RtError::ControlFull { .. },
        message: Some(unsent),
      }) => {
        queue.push_front((unsent, wait));
        return;
      }
      Err(refused) => {
        gone.push((refused.message, wait));
        gone.extend(queue.drain(..).map(|(message, wait)| (Some(message), wait)));
        return;
      }
    }
  }
}

/// Lets go of messages that can no longer be carried (their shard gone, or this shard's carrier ended): each reply
/// guard in them stands down, and they are counted (`xshard.reply_dropped`).
fn let_go_of(gone: Vec<(Option<Control>, RoomWait)>) {
  if gone.is_empty() {
    return;
  }
  let dropped = u64::try_from(gone.len()).unwrap_or(u64::MAX);
  discarding_unsent(|| drop(gone));
  state::with_state_counted(|s| s.count(REPLY_DROPPED, dropped));
}

/// What this shard keeps for other shards whose control channels were full ([`carry`]), and its carrier's hold on it.
struct Kept {
  /// By target shard, in the order they were kept, each with its wait for room.
  queues: BTreeMap<u16, VecDeque<(Control, RoomWait)>>,
  /// How many are kept, in all the queues.
  held: usize,
  /// The most that may be kept at once (`DaemonConfig::kept_bound`), set while a carrier runs; `None` before its start
  /// and after its end, when nothing is kept and a full channel is refused to the sender.
  bound: Option<usize>,
  /// The carrier's waker while it waits, taken by the next keep.
  carrier: Option<Waker>,
  /// Messages refused for want of a carrier or past the bound (`xshard.keep_refused`).
  refused: u64,
}

impl Kept {
  const fn new() -> Kept {
    Kept {
      queues: BTreeMap::new(),
      held: 0,
      bound: None,
      carrier: None,
      refused: 0,
    }
  }
}

impl Drop for Kept {
  fn drop(&mut self) {
    // At the thread's end, a message still kept (none once the carrier has ended, which lets go of them first) must
    // not reach for the shard's state, which may be gone by then: every reply guard in it stands down. A flag already
    // gone reads as standing down to the guards.
    let _ = DISCARDING_UNSENT.try_with(|discarding| discarding.set(true));
  }
}

thread_local! {
  /// What this shard keeps for other shards ([`Kept`]); only this shard's thread touches it, so it needs no lock (D-7).
  static KEPT: RefCell<Kept> = const { RefCell::new(Kept::new()) };
}

/// The carrier: sends what this shard keeps for other shards whose control channels were full ([`carry`]), each
/// target's messages in order. A target whose channel is still full is asked to tell this shard when it next has room
/// ([`asked_for_room`], A-279's room wake) and tried once more; then the carrier waits, with no timer, until a target it
/// asked drains its channel, which wakes it here, or the first message is kept for a target it has not asked. A target
/// that has left its loop is let go of, with what is kept for it. Each shard's start spawns the carrier before anything
/// else (`crate::daemon`), so nothing the shard sends is without it; `bound` is the most it keeps at once
/// ([`crate::config::DaemonConfig::kept_bound`]). Dropped at the shard's shutdown, it lets go of what it keeps (counted
/// `xshard.reply_dropped`: the clients go with the daemon), and the shard keeps nothing more.
pub(crate) fn carrier(bound: usize) -> Carrier {
  KEPT.with(|kept| {
    if let Ok(mut kept) = kept.try_borrow_mut() {
      kept.bound = Some(bound);
    }
  });
  Carrier {
    _running: CarrierRunning,
  }
}

/// The carrier's future ([`carrier`]).
pub(crate) struct Carrier {
  /// Lets go of what is kept when the carrier is dropped.
  _running: CarrierRunning,
}

impl Future for Carrier {
  type Output = ();

  fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
    for target in flush_kept() {
      if asked_for_room(target) {
        flush_kept_for(target);
      } else {
        let_go_of(take_kept_for(target));
      }
    }
    // What is still kept waits for its target's drain, which wakes this task; the first message kept for another
    // target wakes it through this waker.
    wait_for_keep(cx.waker());
    Poll::Pending
  }
}

/// Leaves the carrier's waker for the next keep ([`keep`]).
fn wait_for_keep(waker: &Waker) {
  KEPT.with(|kept| {
    if let Ok(mut kept) = kept.try_borrow_mut() {
      kept.carrier = Some(waker.clone());
    }
  });
}

/// The carrier's hold on this shard's keeper ([`carrier`]): dropped with the carrier, it lets go of what is kept, each
/// reply guard in it standing down, and the shard keeps nothing more.
struct CarrierRunning;

impl Drop for CarrierRunning {
  fn drop(&mut self) {
    let kept_last: Vec<(Option<Control>, RoomWait)> = KEPT
      .try_with(|kept| {
        kept.try_borrow_mut().map_or_else(
          |_| Vec::new(),
          |mut kept| {
            kept.bound = None;
            kept.carrier = None;
            kept.held = 0;
            std::mem::take(&mut kept.queues)
              .into_values()
              .flatten()
              .map(|(message, wait)| (Some(message), wait))
              .collect()
          },
        )
      })
      .unwrap_or_default();
    let_go_of(kept_last);
  }
}

/// [`run_on`] for work whose loss would leave state behind on `shard` (a closed connection's byte states, A-192): sent
/// as a result carried home is ([`carry`]), kept while `shard`'s channel is full for as long as `shard` lives. Counted
/// under `refused` on this shard when the shard is gone, or the carrier could not keep it.
pub fn run_on_waiting(
  origin: u16,
  shard: u16,
  work: impl FnOnce(&mut ShardState) + Send + 'static,
  refused: &'static str,
) {
  if shard == origin {
    state::with_state_counted(work);
    return;
  }
  let task = SpawnRequest::new(
    Box::pin(async move {
      state::with_state_counted(work);
    }),
    None,
  );
  if carry(shard, Control::Spawn(Box::new(task))).is_err() {
    state::with_state_counted(|s| s.count(refused, 1));
  }
}

/// Sends `message` to `target`, waiting out a full channel in `target`'s own time (A-426): whether it was sent. A full
/// channel's shard is asked to tell this shard when it next has room ([`asked_for_room`], A-279's room wake) and the
/// send tried once more; then the task waits for its first wake, the drain's tell or the window's end, and tries again.
/// The first window is `budget_ns` of the wall; at a window's end with the channel still full the wait goes on while the
/// target is draining or starved ([`RoomJudge`]): it took a step in the window (a shard drains its channel at every
/// step), or it took none but waits for a CPU and has run less than `budget_ns` of CPU since the wait began. `false`
/// once a window ends with the target taking no step and waiting on something else (inside one poll that sleeps, or
/// blocked), or busy in one poll past its budget of CPU, or unreadable past the first window (a stand-in slot); at once
/// for a shard gone; or when no deadline can be armed (not a task's poll on a shard, where no wait can succeed; counted
/// `xshard.room_wait_refused`). A scatter's part waits this way (`crate::verbs::send_part`), and a batch of asks to a
/// green's owner ([`call_in_shard_time_given_room`]). Each window is a span of the shard's clock, not a count of tries:
/// until 2026-11-06 it was `budget / pace + 1` tries of one pause each, and on a starved shard every pause ran late (51
/// tries took 1.54 s against a 500 ms budget with the shard kept off its CPU 20 ms at a time;
/// `a_status_on_a_starved_shard_is_refused_overloaded_on_time` in `crates/server/tests/ack_release.rs`). Until
/// 2026-11-18 (A-296) it tried again every tenth of a coordinator period, a timer each time, whether the channel had
/// room or not; and until A-426 the first window was the whole wait, so a target alive and stepping, or starved, slow to
/// drain, had the part refused.
pub(crate) async fn given_room_in_shard_time(
  target: u16,
  mut message: Control,
  budget_ns: u64,
) -> bool {
  let mut judge = registry::holder_of(target).map(|holder| RoomJudge::begin(holder, budget_ns));
  let mut deadline = slates_rt::futures::now_ns().saturating_add(budget_ns);
  let mut waiting: Option<RoomWait> = None;
  loop {
    message = match tried(target, message) {
      Tried::Full(unsent) => unsent,
      done => return matches!(done, Tried::Sent),
    };
    waiting.get_or_insert_with(RoomWait::begin);
    let mut left = deadline.saturating_sub(slates_rt::futures::now_ns());
    if left == 0 {
      // The window ended with the channel still full: another while the target drains or starves, else given up.
      let Some(window_ns) = judge.as_mut().and_then(RoomJudge::next_window_ns) else {
        return false;
      };
      left = window_ns;
      deadline = slates_rt::futures::now_ns().saturating_add(window_ns);
    }
    if !asked_for_room(target) {
      return false;
    }
    message = match tried(target, message) {
      Tried::Full(unsent) => unsent,
      done => return matches!(done, Tried::Sent),
    };
    let woken = slates_rt::futures::within(left, slates_rt::futures::idle()).await;
    if woken.is_err() {
      state::with_state_counted(|s| s.count(ROOM_WAIT_REFUSED, 1));
      return false;
    }
  }
}

/// How a wait for room judges a window's end in its target's own time (A-426; A-65, A-228, A-318): the target's
/// registration, whose readings are taken, and the rule it is judged by ([`RoomRule`]).
#[derive(Clone, Copy, Debug)]
struct RoomJudge {
  holder: registry::SlotHolder,
  rule: RoomRule,
}

impl RoomJudge {
  /// The judge of a wait for room in `holder`'s channel begun now.
  fn begin(holder: registry::SlotHolder, budget_ns: u64) -> RoomJudge {
    RoomJudge {
      holder,
      rule: RoomRule {
        budget_ns,
        cpu_budget_ns: crate::observe::held_to_this_build(budget_ns),
        steps: room_steps(holder),
        cpu_began: registry::shard_cpu(holder).map(|reading| reading.spent_ns),
      },
    }
  }

  /// The next window's wall length at a window's end, from the target's readings now; `None` ends the wait.
  fn next_window_ns(&mut self) -> Option<u64> {
    let holder = self.holder;
    self.rule.judge(
      || room_steps(holder),
      || registry::shard_run_readings(&[holder]).pop().flatten(),
      || registry::shard_cpu(holder).map(|reading| reading.spent_ns),
    )
  }
}

/// The rule a wait for room is judged by at a window's end, apart from the shard it reads. A shard drains its control
/// channel at every step, so its step count is what says room will come, not its CPU clock: a shard inside one poll
/// runs on its CPU, or wakes now and then, and drains nothing until the poll ends. A target that stepped in the window
/// is draining (others keep its channel full, or it drains slowly) and is waited for another whole window; one that took
/// no step but waits for a CPU is starved, not stuck (A-228), and is waited for while it has run less than the budget of
/// CPU since the wait began (A-318's rule for one poll, the budget held to this build); one that took no step and waits
/// on nothing else, or ran its budget in one poll, is not draining. Its readings come through closures
/// ([`RoomRule::judge`]), so its tests run it over scripted readings with no thread under it.
#[derive(Clone, Copy, Debug)]
struct RoomRule {
  /// The window's wall length.
  budget_ns: u64,
  /// The CPU a target that takes no step may run before the wait ends: the budget held to this build
  /// ([`crate::observe::held_to_this_build`]).
  cpu_budget_ns: u64,
  /// The target's step count at the last window's end (first: at the wait's start).
  steps: Option<u64>,
  /// The target's CPU time when the wait began.
  cpu_began: Option<u64>,
}

impl RoomRule {
  /// The rule over the target's step count, what the scheduler says of its thread and its CPU time, read in this order:
  /// the steps; when they show none since the mark, the scheduler; then the steps again, so a target that stepped
  /// between the reads (released, it ran, drained and parked before the scheduler looked) is read as draining, as
  /// [`crate::observe::ShardTime`] reads its clock twice for the same reason. A step: a whole window more. No step: a
  /// window of the CPU budget the target has not yet run, while the scheduler has it waiting for a CPU. Otherwise, or
  /// with no reading, `None`.
  fn judge(
    &mut self,
    mut steps: impl FnMut() -> Option<u64>,
    scheduler: impl FnOnce() -> Option<slates_rt::RunReading>,
    spent_ns: impl FnOnce() -> Option<u64>,
  ) -> Option<u64> {
    if self.stepped(steps()?) {
      return Some(self.budget_ns);
    }
    let runnable = scheduler().is_some_and(|run| run.state == slates_rt::RunState::Runnable);
    if self.stepped(steps()?) {
      return Some(self.budget_ns);
    }
    if !runnable {
      return None;
    }
    let ran = spent_ns()?.checked_sub(self.cpu_began?)?;
    self
      .cpu_budget_ns
      .checked_sub(ran)
      .filter(|left| *left > 0)
      .map(|left| left.min(self.budget_ns))
  }

  /// Whether `now` is a step count past the mark, which it then becomes.
  fn stepped(&mut self, now: u64) -> bool {
    let stepped = self.steps.is_some_and(|mark| now > mark);
    if stepped {
      self.steps = Some(now);
    }
    stepped
  }
}

/// The step count of the shard `holder` names, while that registration holds its slot (a later one in the same slot
/// reads as none).
fn room_steps(holder: registry::SlotHolder) -> Option<u64> {
  (registry::holder_of(holder.shard()) == Some(holder))
    .then(|| registry::with_entry(holder.shard(), |entry| entry.pulse.steps()))
    .flatten()
}

/// One try of a send that waits for room ([`tried`]).
enum Tried {
  /// The channel took the message.
  Sent,
  /// The channel was full: the message back, for the next try.
  Full(Control),
  /// Refused otherwise (the target gone): the message dropped.
  Refused,
}

/// Tries to send `message` to `target` once ([`Tried`]).
fn tried(target: u16, message: Control) -> Tried {
  match registry::send_control_or_return(target, message) {
    Ok(()) => Tried::Sent,
    Err(registry::RefusedControl {
      error: RtError::ControlFull { .. },
      message: Some(unsent),
    }) => Tried::Full(unsent),
    Err(_) => Tried::Refused,
  }
}

/// Counter: a wait for room whose ask ([`asked_for_room`]) or deadline ([`given_room_in_shard_time`]) was refused for want of
/// a task's poll on a shard, which every caller is: a tripwire. Until 2026-11-18 (A-296) its pause was counted here as
/// `xshard.room_pause_refused`.
pub(crate) const ROOM_WAIT_REFUSED: &str = "xshard.room_wait_refused";

/// Format: the status counter of waits for room this shard began: messages its carrier kept ([`carry`]) and scatter
/// parts that met a full channel ([`given_room_in_shard_time`]).
pub(crate) const ROOM_WAITS_STARTED: &str = "xshard.room_waits_started";
/// Format: the status counter of waits for room this shard ended, sent or not: with [`ROOM_WAITS_STARTED`], the waits
/// it holds now.
pub(crate) const ROOM_WAITS_ENDED: &str = "xshard.room_waits_ended";
/// Format: the status counter of the most waits for room this shard has held at once.
pub(crate) const ROOM_WAITS_PEAK: &str = "xshard.room_waits_peak";
/// Format: the status counter of messages this shard's carrier refused to keep: none ran, or its bound was reached
/// ([`carry`]). Each is counted again as its sender's loss.
pub(crate) const KEEP_REFUSED: &str = "xshard.keep_refused";

/// This shard's waits for room ([`RoomWait`]): held now, the most held at once, and begun and ended in all.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RoomWaits {
  /// Held now.
  pub now: u64,
  /// The most held at once.
  pub peak: u64,
  /// Begun in all.
  pub started: u64,
  /// Ended in all, sent or not.
  pub ended: u64,
}

thread_local! {
  /// This shard thread's waits for room ([`RoomWait`]). Per thread, so each shard reports its own, and never through
  /// the shard's state, which a caller that keeps a reply may be borrowing (`hand_reply_home`'s callers).
  static ROOM_WAITS: Cell<RoomWaits> = const {
    Cell::new(RoomWaits {
      now: 0,
      peak: 0,
      started: 0,
      ended: 0,
    })
  };
}

/// This shard thread's waits for room so far (in the shard's status as `xshard.room_waits_started`, `_ended` and
/// `_peak`).
pub fn room_waits() -> RoomWaits {
  ROOM_WAITS.with(Cell::get)
}

/// The messages this shard thread's carrier refused to keep so far ([`KEEP_REFUSED`]).
pub fn keep_refused() -> u64 {
  KEPT.with(|kept| kept.try_borrow().map_or(0, |kept| kept.refused))
}

/// One wait for room in progress on this shard: a message its carrier keeps ([`carry`]) or a scatter part's
/// ([`given_room_in_shard_time`]). Counted when it begins and, dropped, when it ends, however it ends (sent, the target gone,
/// the carrier or the part's task ended).
struct RoomWait;

impl RoomWait {
  fn begin() -> RoomWait {
    ROOM_WAITS.with(|waits| {
      let mut counted = waits.get();
      counted.now = counted.now.saturating_add(1);
      counted.peak = counted.peak.max(counted.now);
      counted.started = counted.started.saturating_add(1);
      waits.set(counted);
    });
    RoomWait
  }
}

impl Drop for RoomWait {
  fn drop(&mut self) {
    // Through `try_with`: a wait still kept at the thread's end drops with the keeper, after which nothing reads this.
    let _ = ROOM_WAITS.try_with(|waits| {
      let mut counted = waits.get();
      counted.now = counted.now.saturating_sub(1);
      counted.ended = counted.ended.saturating_add(1);
      waits.set(counted);
    });
  }
}

/// Format: the status counter of results that could not be carried home: the shard they went to is gone ([`send_back`],
/// [`flush_kept`]), or this shard stopped while its carrier kept them.
pub(crate) const REPLY_DROPPED: &str = "xshard.reply_dropped";

/// Runs `work` on `shard` and returns its result on this shard (`origin`). The closure borrows
/// shard state only as needed; the NFS dispatcher may take several short borrows. On the same shard
/// the closure runs directly. The spawn is refused typed at the target's admission
/// bound; await the result through [`call_within`], which bounds the wait.
pub fn call_on<T: Send + 'static>(
  origin: u16,
  shard: u16,
  work: impl FnOnce() -> Option<T> + Send + 'static,
) -> Result<CrossShardCall<T>, RtError> {
  if shard == origin {
    return Ok(CrossShardCall {
      target: shard,
      id: None,
      ready: Some(work()),
      _thread: PhantomData,
    });
  }
  let id = register();
  let task = SpawnRequest::new(
    Box::pin(async move {
      let result = work();
      let back = SpawnRequest::new(
        Box::pin(async move {
          deliver(id, Box::new(result));
        }),
        None,
      );
      send_back(origin, back);
    }),
    None,
  );
  match registry::send_control(shard, Control::Spawn(Box::new(task))) {
    Ok(()) => Ok(CrossShardCall {
      target: shard,
      id: Some(id),
      ready: None,
      _thread: PhantomData,
    }),
    Err(error) => {
      forget(id);
      Err(error)
    }
  }
}

/// Runs `work` on `shard` and awaits its result for at most `deadline_ns` of wall time; `None` if the call could not
/// be sent, the target's state was unavailable, or the deadline passed (the entry is forgotten, so a late result is
/// dropped rather than delivered to a caller that moved on). For a wait bounded by the caller's own clock (a coordinator
/// period, a client's remaining deadline); a wait for the target's answer while it lives is
/// [`call_in_shard_time`].
pub async fn call_within<T: Send + 'static>(
  origin: u16,
  shard: u16,
  work: impl FnOnce(&mut ShardState) -> T + Send + 'static,
  deadline_ns: u64,
) -> Option<T> {
  let Ok(call) = call_on(origin, shard, move || state::with_state(work)) else {
    return None;
  };
  within(call, deadline_ns).await
}

/// [`call_in_shard_time`], waiting for room on the target's control channel the same way rather than failing at once
/// when it is full ([`given_room_in_shard_time`]): for a shard that many others ask at once (a green's owner, A-247),
/// where a refused call is asked again and a burst of them fills the channel for good. Both waits are judged in the
/// target's own time (A-426): until then each was a wall deadline, so an owner alive and working, slow to drain or to
/// answer, had its asks answered unanswered. `None` as [`call_in_shard_time`] answers, and when the call was never
/// sent.
pub async fn call_in_shard_time_given_room<T: Send + 'static>(
  origin: u16,
  shard: u16,
  work: impl FnOnce(&mut ShardState) -> T + Send + 'static,
  budget_ns: u64,
) -> Option<T> {
  if shard == origin {
    return state::with_state(work);
  }
  let id = register();
  let task = SpawnRequest::new(
    Box::pin(async move {
      let result = state::with_state(work);
      let back = SpawnRequest::new(
        Box::pin(async move {
          deliver(id, Box::new(result));
        }),
        None,
      );
      send_back(origin, back);
    }),
    None,
  );
  if !given_room_in_shard_time(shard, Control::Spawn(Box::new(task)), budget_ns).await {
    forget(id);
    return None;
  }
  // The target delivers what `state::with_state` answered, an `Option<T>`, which the call's future reads as such.
  let call: CrossShardCall<T> = CrossShardCall {
    target: shard,
    id: Some(id),
    ready: None,
    _thread: PhantomData,
  };
  within_shard_time(call, budget_ns).await
}

/// Runs `work` on `shard` and awaits its result while the target is working, up to `budget_ns` of the target's own
/// CPU time ([`within_shard_time`]); `None` as [`call_within`] answers, and when the target made no progress for a
/// window or ran its budget without answering.
pub async fn call_in_shard_time<T: Send + 'static>(
  origin: u16,
  shard: u16,
  work: impl FnOnce(&mut ShardState) -> T + Send + 'static,
  budget_ns: u64,
) -> Option<T> {
  let Ok(call) = call_on(origin, shard, move || state::with_state(work)) else {
    return None;
  };
  within_shard_time(call, budget_ns).await
}

/// The turns of one walk cut into slices over `shard`'s state and driven by a task of shard `origin` (CLAUDE.md
/// "Bounded work everywhere"; A-347): each [`Turns::call`] runs its slice in a turn of `shard` of its own, so the shard
/// serves its other tasks between the slices. A call to another shard is a task of that shard, a turn of its own
/// already. A call to the caller's own shard runs inline ([`call_on`]), so a walk that called again at once ran every
/// slice in the one poll of its task: until 2026-11-18 the sliced walks over the control shard's own volumes (the live
/// record period, a returned holder's walk, the seal walk, a takeover's envelope open), and every walk of a one-shard
/// daemon, were one turn however many slices they counted. A call to this shard therefore yields first. Two slices of
/// one walk that still ran in one poll of `shard` are counted [`TURNS_SHARED`], a bug signal the walks' tests hold at
/// zero.
pub(crate) struct Turns {
  /// The shard whose task drives the walk.
  origin: u16,
  /// The shard whose state the slices run on.
  shard: u16,
  /// The poll of `shard` the walk's last slice ran in (`slates_rt::futures::polls_so_far`); `None` before the first.
  last_poll: Option<u64>,
}

impl Turns {
  /// A walk over `shard`'s state driven from a task of shard `origin`.
  pub(crate) fn new(origin: u16, shard: u16) -> Turns {
    Turns {
      origin,
      shard,
      last_poll: None,
    }
  }

  /// Runs the walk's next slice, `work`, on its shard in a turn of its own and awaits its result for at most
  /// `deadline_ns` of wall time; `None` as [`call_within`] answers.
  pub(crate) async fn call<T: Send + 'static>(
    &mut self,
    work: impl FnOnce(&mut ShardState) -> T + Send + 'static,
    deadline_ns: u64,
  ) -> Option<T> {
    if self.shard == self.origin {
      slates_rt::futures::yield_now().await;
    }
    let (answer, poll) = call_within(
      self.origin,
      self.shard,
      move |s| (work(s), slates_rt::futures::polls_so_far()),
      deadline_ns,
    )
    .await?;
    if poll.is_some() && poll == self.last_poll {
      let _ = state::with_state_counted(|s| s.count(TURNS_SHARED, 1));
    }
    self.last_poll = poll;
    Some(answer)
  }
}

/// Counter: a slice of a walk driven through [`Turns`] that ran in the same poll of its shard as the walk's slice before
/// it, a turn not given back (a bug signal: zero by construction).
/// Format: a counter name in the daemon's status report.
pub(crate) const TURNS_SHARED: &str = "xshard.turns_shared";

/// Runs the future `start` makes as a task on `shard`, and awaits its result on this shard (`origin`) for at most
/// `deadline_ns` of wall time: the call for work that must yield on its shard as it goes (a write-back a copy slice a
/// turn, §4.3's bounded work, A-188), which [`call_within`]'s closure, run in one turn, cannot be. The future is made on
/// the target, so it may hold what is not `Send` across its turns; only its result crosses back. `None` as
/// [`call_within`] answers, and when the target's task arena refused the task. A late result is dropped, as
/// `call_within`'s is, while the task runs to its end on its shard. A call to this shard is the same task, spawned
/// here: it too runs to its end however long it takes, so dropping it never loses what the future holds mid-way
/// (§4.3). A wait for the target's answer while it lives is [`task_in_shard_time`].
/// The task is labelled with the line that called this (A-740, `slates_rt::futures::spawn_at`), so a shard found stuck
/// in it names the work, not this helper.
#[track_caller]
pub fn task_within<T, F>(
  origin: u16,
  shard: u16,
  start: impl FnOnce() -> F + Send + 'static,
  deadline_ns: u64,
) -> impl Future<Output = Option<T>>
where
  T: Send + 'static,
  F: Future<Output = T> + 'static,
{
  let call = task_on(origin, shard, std::panic::Location::caller(), start);
  async move { within(call?, deadline_ns).await }
}

/// Runs the future `start` makes as a task on `shard`, and awaits its result on this shard (`origin`) until the task
/// ends: for a task that bounds itself, its every wait judged by its own progress, so a wall deadline here would only cut
/// it short while it still progressed and drop its late result. A holder's forward is one (main's ruling on the lane,
/// 2026-11-21): its lane gives it up once none of its own bytes have moved for a stall budget (`forward_lane::Stall`),
/// and the replica's wait has its own bound (`work_home::hold_until_replica`); a fixed bound here refused a 320 MiB
/// submit still crossing, whose retry sent it all again. `None` when the target's task arena refused the task. Labelled
/// with the line that called this, as [`task_within`]'s is.
#[track_caller]
pub fn task_to_its_end<T, F>(
  origin: u16,
  shard: u16,
  start: impl FnOnce() -> F + Send + 'static,
) -> impl Future<Output = Option<T>>
where
  T: Send + 'static,
  F: Future<Output = T> + 'static,
{
  let call = task_on(origin, shard, std::panic::Location::caller(), start);
  async move { call?.await }
}

/// [`task_within`], awaited while the target is working, up to `budget_ns` of the target's own CPU time
/// ([`within_shard_time`]).
/// The task is labelled with the line that called this, as [`task_within`]'s is.
#[track_caller]
pub fn task_in_shard_time<T, F>(
  origin: u16,
  shard: u16,
  start: impl FnOnce() -> F + Send + 'static,
  budget_ns: u64,
) -> impl Future<Output = Option<T>>
where
  T: Send + 'static,
  F: Future<Output = T> + 'static,
{
  let call = task_on(origin, shard, std::panic::Location::caller(), start);
  async move { within_shard_time(call?, budget_ns).await }
}

/// Sends the task of a [`task_within`] to `shard` and returns the call its result arrives on; `None` when it could not
/// be sent or this shard's task arena refused it.
fn task_on<T, F>(
  origin: u16,
  shard: u16,
  site: &'static std::panic::Location<'static>,
  start: impl FnOnce() -> F + Send + 'static,
) -> Option<CrossShardCall<T>>
where
  T: Send + 'static,
  F: Future<Output = T> + 'static,
{
  let id = register();
  let call = CrossShardCall {
    target: shard,
    id: Some(id),
    ready: None,
    _thread: PhantomData,
  };
  if shard == origin {
    // A call to this shard is a task here, carrying its result home like any other: dropped at the deadline in place,
    // the future lost whatever it held mid-way (a live dispatch's borrowed sessions, which were never returned).
    // Dropping `call` forgets the registration.
    return spawn_carrying_home(origin, id, site, start).then_some(call);
  }
  let task = SpawnRequest::new(
    Box::pin(async move {
      if !spawn_carrying_home(origin, id, site, start) {
        let back = SpawnRequest::new(
          Box::pin(async move {
            deliver(id, Box::new(None::<T>));
          }),
          None,
        );
        send_back(origin, back);
      }
    }),
    None,
  );
  registry::send_control(shard, Control::Spawn(Box::new(task)))
    .is_ok()
    .then_some(call)
}

/// On the target of a [`task_within`]: spawns the future `start` makes as a task of this shard, which carries its result
/// home to `origin` as call `id` when it ends. Whether the shard's task arena took it. Kept out of the task that called
/// it, so that task holds nothing but `Send` values across its own await.
fn spawn_carrying_home<T, F>(
  origin: u16,
  id: u64,
  site: &'static std::panic::Location<'static>,
  start: impl FnOnce() -> F + 'static,
) -> bool
where
  T: Send + 'static,
  F: Future<Output = T> + 'static,
{
  let work = async move {
    let result = start().await;
    let back = SpawnRequest::new(
      Box::pin(async move {
        deliver(id, Box::new(Some(result)));
      }),
      None,
    );
    send_back(origin, back);
  };
  // Labelled with the line that asked for the work (A-740), not this one.
  slates_rt::futures::spawn_at(site, work)
    .and_then(slates_rt::futures::detach)
    .is_ok()
}

/// Awaits a registered call within the caller's remaining time budget (§4.3): its answer, or `None` when
/// the call failed, the deadline passed, or no deadline could be armed (off a shard — never read as time
/// passing, AUD-29-39). Dropping this future cancels its registration even when neither the call nor its
/// deadline has completed.
pub async fn within<T: 'static>(call: CrossShardCall<T>, deadline_ns: u64) -> Option<T> {
  slates_rt::futures::within(deadline_ns, call)
    .await
    .ok()
    .flatten()
    .flatten()
}

/// Awaits a registered call in its target shard's own time (§4.3, §4.14, A-65; the R3 debt of `LIVENESS_BUDGET_NS`,
/// class A): a wall window of `budget_ns` first, then, while the target made CPU progress in the window just ended,
/// another for the part of `budget_ns` of CPU it has not yet run ([`crate::observe::ShardTime`]). A starved target,
/// runnable but given little CPU, is waited for until it answers; a wedged one, which runs nothing, is given up at the
/// end of the first whole window it spends off the CPU; a busy one that never answers, once it has run `budget_ns` of
/// CPU, which an uncontended shard does at the wall clock's pace. A target whose clock cannot be read (no registry slot,
/// or Miri) is waited for the one wall window. `None` as [`within`] answers. Measured: a bootstrap from a client on
/// the second shard while the control shard ran one poll of 1.5 s on the CPU a fifth of the time was refused
/// `Overloaded` after 1.003 s on main (2026-11-06, `crates/server/tests/cross_shard_wait.rs`).
pub async fn within_shard_time<T: 'static>(
  mut call: CrossShardCall<T>,
  budget_ns: u64,
) -> Option<T> {
  let mut time = registry::holder_of(call.target)
    .map(|holder| crate::observe::ShardTime::new(holder, budget_ns));
  let mut window_ns = budget_ns;
  loop {
    match slates_rt::futures::within(window_ns, &mut call).await {
      Ok(Some(answer)) => return answer,
      // The window ended with no answer: another while the target is working, else given up (dropping the call
      // forgets its registration, so a late answer is dropped).
      Ok(None) => window_ns = time.as_mut()?.next_window_ns()?,
      Err(_) => return None,
    }
  }
}

/// Counter: remote shard and bulk-helper chunks dispatched by [`ComputeScatter`] /
/// [`scatter_compute`] (non-vacuity counter proving parallel compute actually ran off the origin
/// shard). Format: a counter name in the daemon's status report.
pub(crate) const COMPUTE_SCATTER_REMOTE_CHUNKS: &str = "xshard.compute_scatter_remote_chunks";

/// Counter: chunks dispatched to parked bulk-compute helpers by [`ComputeScatter`] /
/// [`scatter_compute`]. Format: a counter name in the daemon's status report.
pub(crate) const COMPUTE_SCATTER_BULK_CHUNKS: &str = "xshard.compute_scatter_bulk_chunks";

/// Derived: target fine-grained chunks per active compute worker for Credit-1 dynamic work-pulling.
/// Splitting each wave into `4 × workers` chunks bounds the worst-case straggler tail from a
/// slower or OS-preempted time-share helper holding its single in-flight chunk to `<= 1/(4×W)`
/// of wave work (~1.5% at 17 cores) while keeping per-chunk dispatch overhead under 1%.
pub(crate) const COMPUTE_CHUNKS_PER_WORKER: usize = 4;

/// Indexed compute slice moved across workers and reassembled in original order.
type IndexedChunk<T> = Vec<(usize, T)>;

/// One remote execution target for [`ComputeScatter`]: a spinning event-loop shard or a parked
/// bulk-compute helper thread ([`crate::bulk_pool`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RemoteTarget {
  Shard(u16),
  BulkHelper(usize),
}

/// Lifecycle state of one remote worker slot under Credit-1 dynamic work-pulling (at most one
/// chunk in flight per remote target at any instant).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SlotState {
  Idle,
  InFlight,
  Retired,
}

/// One remote worker entry tracked by [`ComputeScatter`].
#[derive(Clone, Copy, Debug)]
struct WorkerSlot {
  target: RemoteTarget,
  state: SlotState,
}

/// Reply delivered from a remote shard or bulk helper over the wave's shared completion channel.
enum WorkerReply<I, O> {
  /// The worker completed its chunk.
  Done { slot: usize, out: IndexedChunk<O> },
  /// The remote task or helper job was dropped before consuming its chunk (e.g. target task arena
  /// full at admission); the untouched chunk returns to the pending queue with zero lost work.
  Returned { slot: usize, chunk: IndexedChunk<I> },
  /// The worker aborted after consuming its chunk (e.g. target shard shut down mid-chunk).
  Aborted { slot: usize },
}

/// Outcome of a synchronous dispatch attempt to one remote worker.
enum DispatchError<I> {
  /// Temporary backpressure (`ControlFull`, full bounded helper queue, or sync cell capacity);
  /// chunk returned intact.
  Busy(IndexedChunk<I>),
  /// Target is permanently unavailable for this wave (`ShardGone`, disconnected helper); slot
  /// should retire and chunk returned intact.
  Gone(IndexedChunk<I>),
}

/// Cancel-safe RAII completion guard moved into each remote compute task or bulk job.
///
/// Guarantees that every dispatched chunk delivers exactly one [`WorkerReply`] to the wave's
/// shared completion channel (unless the scatter itself was cancelled/dropped, in which case
/// `try_send` returns `Closed` and drops the payload cleanly) so [`ComputeScatter::finish`]
/// can never hang on a refused admission, shard shutdown, or helper panic.
struct ChunkGuard<I, O> {
  slot: usize,
  sender: Option<slates_rt::sync::Sender<WorkerReply<I, O>>>,
  unstarted: Option<IndexedChunk<I>>,
}

impl<I, O> ChunkGuard<I, O> {
  fn new(
    slot: usize,
    sender: slates_rt::sync::Sender<WorkerReply<I, O>>,
    chunk: IndexedChunk<I>,
  ) -> Self {
    Self {
      slot,
      sender: Some(sender),
      unstarted: Some(chunk),
    }
  }

  /// Disarms the guard after a synchronous dispatch refusal and returns the untouched chunk.
  fn cancel_unsent(mut self) -> IndexedChunk<I> {
    self.sender = None;
    self.unstarted.take().unwrap_or_default()
  }

  /// Takes the chunk out to begin execution. If the worker subsequently aborts before calling
  /// [`Self::finish`], [`Drop`] sends [`WorkerReply::Aborted`].
  fn take_chunk(&mut self) -> Option<IndexedChunk<I>> {
    self.unstarted.take()
  }

  /// Delivers completed `out` and disarms [`Drop`].
  fn finish(mut self, out: IndexedChunk<O>) {
    if let Some(sender) = self.sender.take() {
      let _ = sender.try_send(WorkerReply::Done {
        slot: self.slot,
        out,
      });
    }
  }
}

impl<I, O> Drop for ChunkGuard<I, O> {
  fn drop(&mut self) {
    if let Some(sender) = self.sender.take() {
      let reply = match self.unstarted.take() {
        Some(chunk) => WorkerReply::Returned {
          slot: self.slot,
          chunk,
        },
        None => WorkerReply::Aborted { slot: self.slot },
      };
      let _ = sender.try_send(reply);
    }
  }
}

/// Wave-wide bounded MPSC completion channel shared across all remote workers of one
/// [`ComputeScatter`] (capacity = `workers.len()`, matching Credit-1 in-flight bound).
struct CompletionChannel<I, O> {
  tx: slates_rt::sync::Sender<WorkerReply<I, O>>,
  rx: slates_rt::sync::ChannelReceiver<WorkerReply<I, O>>,
}

/// Minimum pending chunks to reserve for `origin` before dispatching to remote shards or helpers.
#[derive(Clone, Copy)]
struct PendingReserve {
  for_shards: usize,
  for_helpers: usize,
}

impl PendingReserve {
  fn for_target(self, target: RemoteTarget) -> usize {
    match target {
      RemoteTarget::Shard(_) => self.for_shards,
      RemoteTarget::BulkHelper(_) => self.for_helpers,
    }
  }
}

/// A bounded, cancel-safe, lock-free multi-worker compute scatter using Credit-1 dynamic
/// work-pulling (R2: zero `Arc`/locks, R3: derived fine-grained chunking, R8: single code path
/// degenerating locally at one shard with zero bulk helpers).
///
/// Items are sorted by descending caller-supplied byte weight (LPT tail protection) and packed
/// into fine-grained chunks in a local `VecDeque`. Each remote worker (`Super` shards first, then
/// parked [`crate::bulk_pool`] helpers so small batches `<= active_shards` never wake parked
/// helpers) holds at most **1** chunk in flight at a time and pulls its next chunk immediately
/// upon completion, eliminating static-bucket stragglers across heterogeneous cores or OS load.
pub(crate) struct ComputeScatter<I, O, F> {
  /// Reassembled outputs indexed by original item position.
  slots: Vec<Option<O>>,
  /// Remaining unstarted chunks in descending-weight order (Credit-1 dynamic pull queue).
  pending: VecDeque<IndexedChunk<I>>,
  /// Ordered remote worker slots (`Super` shards first, then parked `BulkHelper`s).
  workers: Vec<WorkerSlot>,
  /// Number of remote chunks currently in flight across `workers`.
  in_flight: usize,
  /// Wave-wide completion channel (`None` when purely local).
  channel: Option<CompletionChannel<I, O>>,
  /// Set if a remote worker aborted after consuming its chunk.
  aborted: bool,
  /// Pure stateless work function run on each item.
  work: F,
  /// Cooperative pacing interval derived from the shard's step quantum.
  quantum_ns: u64,
}

impl<I, O, F> ComputeScatter<I, O, F>
where
  I: Send + 'static,
  O: Send + 'static,
  F: Fn(I) -> O + Copy + Send + 'static,
{
  /// Holds all `items` locally on the origin shard without dispatching to remote shards or parked
  /// bulk helpers (used for tiny batches below one content window where dispatch overhead would
  /// exceed compute time).
  pub(crate) fn launch_local(items: Vec<I>, work: F, quantum_ns: u64) -> Self {
    let total = items.len();
    let mut pending = VecDeque::new();
    if total > 0 {
      pending.push_back(items.into_iter().enumerate().collect());
    }
    Self::local_from_pending(total, pending, work, quantum_ns)
  }

  /// Splits `items` into fine-grained descending-weight chunks across `shards` and parked bulk
  /// helpers with Credit-1 dynamic work-pulling, seeding spinning remote shards before parked
  /// helpers and reserving local work for `origin` in [`ComputeScatter::finish`].
  ///
  /// When no remote shard or bulk helper exists, or `items.len() <= 1`, no cross-thread message is
  /// sent (R8).
  pub(crate) fn launch(
    origin: u16,
    shards: &[u16],
    items: Vec<I>,
    weight: impl Fn(&I) -> u64,
    work: F,
    quantum_ns: u64,
  ) -> Self {
    Self::launch_with(origin, shards, true, items, weight, work, quantum_ns)
  }

  /// Like [`ComputeScatter::launch`], but seeds 100% of initial credit-1 slots onto remote shards
  /// and parked bulk helpers so `origin` can pipeline its own work (such as pack inflation) while
  /// [`Self::pump`] keeps remote workers dynamically fed until [`ComputeScatter::finish`].
  /// Degenerates locally when no remote worker exists (R8).
  pub(crate) fn launch_remote(
    origin: u16,
    shards: &[u16],
    items: Vec<I>,
    weight: impl Fn(&I) -> u64,
    work: F,
    quantum_ns: u64,
  ) -> Self {
    Self::launch_with(origin, shards, false, items, weight, work, quantum_ns)
  }

  /// Non-blockingly drains completed remote worker chunks and immediately dispatches the next
  /// pending chunk to each newly freed worker (`Super` shards prioritized before helpers).
  ///
  /// Pipelined callers (such as `git_push::ReceivePack::input_pipelined` using `launch_remote`)
  /// call this periodically while inflating the next batch so remote workers stay 100% fed across
  /// fine-grained chunks with ~1 atomic load cost when no reply is ready.
  pub(crate) fn pump(&mut self) {
    let (dispatched, bulk_dispatched) = self.drain_ready_and_refill(PendingReserve {
      for_shards: 0,
      for_helpers: 0,
    });
    record_scatter_counts(dispatched, bulk_dispatched);
  }

  /// Like [`Self::pump`], for callers that already hold `&mut ShardState` inside an owner-shard
  /// turn (such as `git_push::ReceivePack::resolve_deferred_loop`), recording dispatch counters
  /// directly on `state` without re-borrowing thread-local `ShardState`.
  pub(crate) fn pump_on_shard(&mut self, state: &mut ShardState) {
    let (dispatched, bulk_dispatched) = self.drain_ready_and_refill(PendingReserve {
      for_shards: 0,
      for_helpers: 0,
    });
    record_scatter_counts_on(state, dispatched, bulk_dispatched);
  }

  /// Runs remaining chunks cooperatively on `origin` while dynamically refilling completed remote
  /// workers, awaits all in-flight remote chunks, and returns outputs in exact original item
  /// order. Returns `None` if a remote worker aborted mid-chunk.
  pub(crate) async fn finish(mut self) -> Option<Vec<O>> {
    let between_local = PendingReserve {
      for_shards: 1,
      for_helpers: 1,
    };
    let (dispatched, bulk_dispatched) = self.drain_ready_and_refill(between_local);
    record_scatter_counts(dispatched, bulk_dispatched);
    while !self.aborted {
      if let Some(chunk) = self.pending.pop_front() {
        let done = self.run_local_chunk_paced(chunk).await;
        place_compute_outputs(&mut self.slots, done);
        let (d, b) = self.drain_ready_and_refill(between_local);
        record_scatter_counts(d, b);
        continue;
      }
      if self.in_flight == 0 {
        break;
      }
      if !self.wait_one_reply(between_local).await {
        return None;
      }
      let (d, b) = self.drain_ready_and_refill(between_local);
      record_scatter_counts(d, b);
    }
    if self.aborted {
      return None;
    }
    self.slots.into_iter().collect()
  }

  /// Constructs a purely local [`ComputeScatter`] over pre-packed `pending` chunks.
  fn local_from_pending(
    total: usize,
    pending: VecDeque<IndexedChunk<I>>,
    work: F,
    quantum_ns: u64,
  ) -> Self {
    let mut slots = Vec::with_capacity(total);
    slots.resize_with(total, || None);
    Self {
      slots,
      pending,
      workers: Vec::new(),
      in_flight: 0,
      channel: None,
      aborted: false,
      work,
      quantum_ns,
    }
  }

  /// Shared launcher parameterized by whether `origin` reserves local work during initial seeding.
  fn launch_with(
    origin: u16,
    shards: &[u16],
    include_origin: bool,
    items: Vec<I>,
    weight: impl Fn(&I) -> u64,
    work: F,
    quantum_ns: u64,
  ) -> Self {
    let total = items.len();
    let helpers = crate::bulk_pool::worker_count();
    let targets = remote_scatter_targets(origin, shards, helpers);
    if total == 0 || targets.is_empty() || (include_origin && total == 1) {
      return Self::launch_local(items, work, quantum_ns);
    }
    let active_workers = targets
      .len()
      .saturating_add(usize::from(include_origin))
      .max(1);
    let pending = pack_dynamic_chunks(items, active_workers, weight);
    let Ok((tx, rx)) = slates_rt::sync::channel::<WorkerReply<I, O>>(targets.len()) else {
      return Self::local_from_pending(total, pending, work, quantum_ns);
    };
    let mut slots = Vec::with_capacity(total);
    slots.resize_with(total, || None);
    let workers = targets
      .into_iter()
      .map(|target| WorkerSlot {
        target,
        state: SlotState::Idle,
      })
      .collect();
    let mut scatter = Self {
      slots,
      pending,
      workers,
      in_flight: 0,
      channel: Some(CompletionChannel { tx, rx }),
      aborted: false,
      work,
      quantum_ns,
    };
    scatter.seed_initial(usize::from(include_origin));
    scatter
  }

  /// Seeds at most 1 in-flight chunk per remote worker in priority order (`Super` shards first,
  /// then parked `BulkHelper`s), stopping once `pending.len() <= reserve` so `origin` retains
  /// local work and small batches `<= active_shards` never wake parked helpers.
  fn seed_initial(&mut self, reserve: usize) {
    let mut dispatched: u64 = 0;
    let mut bulk_dispatched: u64 = 0;
    for slot in 0..self.workers.len() {
      if self.pending.len() <= reserve {
        break;
      }
      if let Some(target) = self.try_dispatch_next(slot) {
        dispatched = dispatched.saturating_add(1);
        if matches!(target, RemoteTarget::BulkHelper(_)) {
          bulk_dispatched = bulk_dispatched.saturating_add(1);
        }
      }
    }
    record_scatter_counts(dispatched, bulk_dispatched);
  }

  /// Non-blockingly drains all currently ready worker replies and immediately refills freed
  /// workers in priority order (`Super` shards first, then parked `BulkHelper`s), returning
  /// `(dispatched, bulk_dispatched)` counts for the caller to record on `ShardState`.
  fn drain_ready_and_refill(&mut self, reserve: PendingReserve) -> (u64, u64) {
    if self.in_flight == 0 || self.aborted {
      return (0, 0);
    }
    let Some(first) = self.try_recv_reply() else {
      return (0, 0);
    };
    let mut freed = Vec::with_capacity(self.workers.len());
    let mut returned = false;
    self.apply_reply(first, &mut freed, &mut returned);
    while let Some(reply) = self.try_recv_reply() {
      self.apply_reply(reply, &mut freed, &mut returned);
    }
    self.refill_after_replies(&mut freed, returned, reserve)
  }

  /// Refills freed (and, after an unstarted return, any idle) workers, returning
  /// `(dispatched, bulk_dispatched)` counts.
  fn refill_after_replies(
    &mut self,
    freed: &mut [usize],
    returned: bool,
    reserve: PendingReserve,
  ) -> (u64, u64) {
    if self.aborted || self.pending.is_empty() {
      return (0, 0);
    }
    let (mut dispatched, mut bulk_dispatched) = self.refill_slots(freed, reserve);
    if returned {
      let (extra_d, extra_b) = self.refill_idle_after_return(reserve);
      dispatched = dispatched.saturating_add(extra_d);
      bulk_dispatched = bulk_dispatched.saturating_add(extra_b);
    }
    (dispatched, bulk_dispatched)
  }

  /// Polls the completion channel once without blocking; marks `aborted` if unexpectedly closed.
  fn try_recv_reply(&mut self) -> Option<WorkerReply<I, O>> {
    let channel = self.channel.as_mut()?;
    match channel.rx.try_recv() {
      Ok(Some(reply)) => Some(reply),
      Ok(None) => None,
      Err(_) => {
        self.aborted = true;
        None
      }
    }
  }

  /// Applies one received [`WorkerReply`] to `self.slots`, `self.workers`, and `self.pending`.
  fn apply_reply(&mut self, reply: WorkerReply<I, O>, freed: &mut Vec<usize>, returned: &mut bool) {
    match reply {
      WorkerReply::Done { slot, out } => {
        place_compute_outputs(&mut self.slots, out);
        self.in_flight = self.in_flight.saturating_sub(1);
        if let Some(worker) = self.workers.get_mut(slot) {
          worker.state = SlotState::Idle;
          freed.push(slot);
        }
      }
      WorkerReply::Returned { slot, chunk } => {
        self.in_flight = self.in_flight.saturating_sub(1);
        if let Some(worker) = self.workers.get_mut(slot) {
          worker.state = SlotState::Retired;
        }
        self.pending.push_front(chunk);
        *returned = true;
      }
      WorkerReply::Aborted { slot } => {
        self.in_flight = self.in_flight.saturating_sub(1);
        if let Some(worker) = self.workers.get_mut(slot) {
          worker.state = SlotState::Retired;
        }
        self.aborted = true;
      }
    }
  }

  /// Refills each newly freed slot in ascending slot index order (`Super` shards precede
  /// `BulkHelper`s by construction of `self.workers`), returning `(dispatched, bulk_dispatched)`.
  fn refill_slots(&mut self, freed: &mut [usize], reserve: PendingReserve) -> (u64, u64) {
    if freed.is_empty() {
      return (0, 0);
    }
    freed.sort_unstable();
    let mut dispatched: u64 = 0;
    let mut bulk_dispatched: u64 = 0;
    for &slot in freed.iter() {
      let Some(worker) = self.workers.get(slot).copied() else {
        continue;
      };
      if worker.state != SlotState::Idle || self.pending.len() <= reserve.for_target(worker.target)
      {
        continue;
      }
      if let Some(target) = self.try_dispatch_next(slot) {
        dispatched = dispatched.saturating_add(1);
        if matches!(target, RemoteTarget::BulkHelper(_)) {
          bulk_dispatched = bulk_dispatched.saturating_add(1);
        }
      }
    }
    (dispatched, bulk_dispatched)
  }

  /// Re-dispatches a chunk returned unstarted onto any currently idle remote worker so work never
  /// stalls on a retired target, returning `(dispatched, bulk_dispatched)`.
  fn refill_idle_after_return(&mut self, reserve: PendingReserve) -> (u64, u64) {
    let mut idle: Vec<usize> = self
      .workers
      .iter()
      .enumerate()
      .filter_map(|(slot, worker)| (worker.state == SlotState::Idle).then_some(slot))
      .collect();
    self.refill_slots(&mut idle, reserve)
  }

  /// Pops the front pending chunk and attempts to dispatch it to `slot`. On refusal, puts the
  /// chunk back at the front of `self.pending` without losing work and retires `slot` if gone.
  fn try_dispatch_next(&mut self, slot: usize) -> Option<RemoteTarget> {
    let target = self.workers.get(slot)?.target;
    let done_tx = self.channel.as_ref()?.tx.clone();
    let chunk = self.pending.pop_front()?;
    let guard = ChunkGuard::new(slot, done_tx, chunk);
    let dispatched = match target {
      RemoteTarget::Shard(shard) => {
        dispatch_compute_chunk(shard, guard, self.work, self.quantum_ns)
      }
      RemoteTarget::BulkHelper(helper) => dispatch_bulk_chunk(helper, guard, self.work),
    };
    match dispatched {
      Ok(()) => {
        if let Some(worker) = self.workers.get_mut(slot) {
          worker.state = SlotState::InFlight;
        }
        self.in_flight = self.in_flight.saturating_add(1);
        Some(target)
      }
      Err(DispatchError::Busy(returned)) => {
        self.pending.push_front(returned);
        None
      }
      Err(DispatchError::Gone(returned)) => {
        if let Some(worker) = self.workers.get_mut(slot) {
          worker.state = SlotState::Retired;
        }
        self.pending.push_front(returned);
        None
      }
    }
  }

  /// Awaits one remote worker completion when `pending` is empty and `in_flight > 0`.
  async fn wait_one_reply(&mut self, reserve: PendingReserve) -> bool {
    let reply = {
      let Some(channel) = self.channel.as_mut() else {
        return false;
      };
      match channel.rx.recv().await {
        Ok(reply) => reply,
        Err(_) => {
          self.aborted = true;
          return false;
        }
      }
    };
    let mut freed = Vec::with_capacity(1);
    let mut returned = false;
    self.apply_reply(reply, &mut freed, &mut returned);
    let (dispatched, bulk_dispatched) = self.refill_after_replies(&mut freed, returned, reserve);
    record_scatter_counts(dispatched, bulk_dispatched);
    !self.aborted
  }

  /// Executes `chunk` cooperatively on the origin shard while pumping ready remote completions
  /// between items so fast shards and helpers pull their next chunk immediately without waiting
  /// for a multi-item local chunk to finish.
  async fn run_local_chunk_paced(&mut self, chunk: IndexedChunk<I>) -> IndexedChunk<O> {
    let mut out = Vec::with_capacity(chunk.len());
    let mut pacer = LocalPacer::start(self.quantum_ns);
    let mid_local = PendingReserve {
      for_shards: 0,
      for_helpers: 1,
    };
    for (index, item) in chunk {
      out.push((index, (self.work)(item)));
      if self.in_flight > 0 {
        let (dispatched, bulk_dispatched) = self.drain_ready_and_refill(mid_local);
        record_scatter_counts(dispatched, bulk_dispatched);
        if self.aborted {
          break;
        }
      }
      pacer.maybe_yield().await;
    }
    out
  }
}

/// Convenience wrapper for synchronous multi-worker scatter-gather: launches [`ComputeScatter`]
/// and awaits [`ComputeScatter::finish`].
pub(crate) async fn scatter_compute<I, O, F>(
  origin: u16,
  shards: &[u16],
  items: Vec<I>,
  weight: impl Fn(&I) -> u64,
  work: F,
  quantum_ns: u64,
) -> Option<Vec<O>>
where
  I: Send + 'static,
  O: Send + 'static,
  F: Fn(I) -> O + Copy + Send + 'static,
{
  ComputeScatter::launch(origin, shards, items, weight, work, quantum_ns)
    .finish()
    .await
}

/// Ordered deduplicated remote targets: spinning remote shards first (already awake, lowest
/// wakeup latency, Mach-RT `Super` cores), followed by parked [`crate::bulk_pool`] helpers so
/// small batches stay on spinning shards while bulk waves dynamically fan out across all idle
/// non-Efficiency cores.
fn remote_scatter_targets(origin: u16, shards: &[u16], helpers: usize) -> Vec<RemoteTarget> {
  let mut targets = Vec::with_capacity(shards.len().saturating_add(helpers));
  for &shard in shards {
    let candidate = RemoteTarget::Shard(shard);
    if shard != origin && !targets.contains(&candidate) {
      targets.push(candidate);
    }
  }
  for helper in 0..helpers {
    targets.push(RemoteTarget::BulkHelper(helper));
  }
  targets
}

/// Records shard-side dispatch counters directly onto an already-borrowed [`ShardState`].
fn record_scatter_counts_on(state: &mut ShardState, dispatched: u64, bulk_dispatched: u64) {
  if dispatched > 0 {
    state.count(COMPUTE_SCATTER_REMOTE_CHUNKS, dispatched);
  }
  if bulk_dispatched > 0 {
    state.count(COMPUTE_SCATTER_BULK_CHUNKS, bulk_dispatched);
  }
}

/// Records shard-side dispatch counters for [`ComputeScatter`].
fn record_scatter_counts(dispatched: u64, bulk_dispatched: u64) {
  if dispatched == 0 && bulk_dispatched == 0 {
    return;
  }
  state::with_state_counted(|s| record_scatter_counts_on(s, dispatched, bulk_dispatched));
}

/// Packs `items` into fine-grained descending-weight chunks for Credit-1 dynamic work-pulling:
/// heavy items go first (LPT tail protection) and `<= workers * COMPUTE_CHUNKS_PER_WORKER` chunks
/// are formed using a dynamic remaining-weight target so a single huge outlier isolates into its
/// own chunk while the remaining items still split evenly across all workers.
fn pack_dynamic_chunks<I>(
  items: Vec<I>,
  workers: usize,
  weight: impl Fn(&I) -> u64,
) -> VecDeque<IndexedChunk<I>> {
  let target_chunks = workers.saturating_mul(COMPUTE_CHUNKS_PER_WORKER).max(1);
  let mut weighted: Vec<(u64, usize, I)> = items
    .into_iter()
    .enumerate()
    .map(|(index, item)| (weight(&item).max(1), index, item))
    .collect();
  weighted.sort_unstable_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
  if weighted.len() <= target_chunks {
    return weighted
      .into_iter()
      .map(|(_, index, item)| vec![(index, item)])
      .collect();
  }
  let mut remaining_weight = weighted
    .iter()
    .fold(0u64, |acc, (cost, _, _)| acc.saturating_add(*cost));
  let mut chunks = VecDeque::with_capacity(target_chunks);
  let mut current: IndexedChunk<I> = Vec::new();
  let mut current_weight: u64 = 0;
  let mut chunk_target = dynamic_chunk_target(remaining_weight, target_chunks);
  for (cost, index, item) in weighted {
    current.push((index, item));
    current_weight = current_weight.saturating_add(cost);
    remaining_weight = remaining_weight.saturating_sub(cost);
    if current_weight >= chunk_target {
      chunks.push_back(core::mem::take(&mut current));
      current_weight = 0;
      let slots_left = target_chunks.saturating_sub(chunks.len()).max(1);
      chunk_target = dynamic_chunk_target(remaining_weight, slots_left);
    }
  }
  if !current.is_empty() {
    chunks.push_back(current);
  }
  chunks
}

/// Target byte weight for the next dynamic chunk given `remaining_weight` across `slots_left`.
fn dynamic_chunk_target(remaining_weight: u64, slots_left: usize) -> u64 {
  let divisor = u64::try_from(slots_left).unwrap_or(1).max(1);
  remaining_weight.div_ceil(divisor).max(1)
}

/// Dispatches `guard` (holding its unstarted chunk and wave completion sender) to remote shard
/// `target` via `Control::Spawn` and a bounded 1-slot handoff channel so any refusal returns the
/// untouched chunk immediately.
fn dispatch_compute_chunk<I, O, F>(
  target: u16,
  guard: ChunkGuard<I, O>,
  work: F,
  quantum_ns: u64,
) -> Result<(), DispatchError<I>>
where
  I: Send + 'static,
  O: Send + 'static,
  F: Fn(I) -> O + Copy + Send + 'static,
{
  let Ok((in_sender, mut in_receiver)) = slates_rt::sync::channel::<ChunkGuard<I, O>>(1) else {
    return Err(DispatchError::Busy(guard.cancel_unsent()));
  };
  let task = SpawnRequest::new(
    Box::pin(async move {
      let Ok(mut received_guard) = in_receiver.recv().await else {
        return;
      };
      let Some(chunk) = received_guard.take_chunk() else {
        return;
      };
      let out = run_compute_chunk_paced(chunk, work, quantum_ns).await;
      received_guard.finish(out);
    }),
    None,
  );
  if let Err(error) = registry::send_control(target, Control::Spawn(Box::new(task))) {
    let chunk = guard.cancel_unsent();
    return Err(match error {
      RtError::ShardGone { .. } => DispatchError::Gone(chunk),
      _ => DispatchError::Busy(chunk),
    });
  }
  if let Err(unsent) = in_sender.try_send(guard) {
    return Err(match unsent {
      slates_rt::sync::SyncError::Closed(returned) => DispatchError::Gone(returned.cancel_unsent()),
      slates_rt::sync::SyncError::Full(returned)
      | slates_rt::sync::SyncError::NotOnShardThread(returned) => {
        DispatchError::Busy(returned.cancel_unsent())
      }
    });
  }
  Ok(())
}

/// Dispatches `guard` to parked bulk helper `helper` using a 1-slot `std::sync::mpsc::sync_channel`
/// for input handoff and the wave's shared `slates_rt::sync::Sender` for lock-free shard wakeup on
/// completion. Refusal returns the untouched chunk immediately (zero `Arc`, zero locks, zero
/// `unsafe`, 100% cancel-safe).
fn dispatch_bulk_chunk<I, O, F>(
  helper: usize,
  guard: ChunkGuard<I, O>,
  work: F,
) -> Result<(), DispatchError<I>>
where
  I: Send + 'static,
  O: Send + 'static,
  F: Fn(I) -> O + Copy + Send + 'static,
{
  let (in_sender, in_receiver) = std::sync::mpsc::sync_channel::<ChunkGuard<I, O>>(1);
  let job = crate::bulk_pool::BulkJob::new(move |meter| {
    let Ok(mut received_guard) = in_receiver.recv() else {
      return;
    };
    let Some(chunk) = received_guard.take_chunk() else {
      return;
    };
    let count = u64::try_from(chunk.len()).unwrap_or(u64::MAX);
    let out: IndexedChunk<O> = chunk
      .into_iter()
      .map(|(index, item)| (index, work(item)))
      .collect();
    meter.record_items(count);
    received_guard.finish(out);
  });
  if let Err(refused) = crate::bulk_pool::try_dispatch(helper, job) {
    let chunk = guard.cancel_unsent();
    return Err(match refused {
      crate::bulk_pool::DispatchRefused::Full => DispatchError::Busy(chunk),
      crate::bulk_pool::DispatchRefused::Disconnected => DispatchError::Gone(chunk),
    });
  }
  match in_sender.try_send(guard) {
    Ok(()) => Ok(()),
    Err(std::sync::mpsc::TrySendError::Full(returned)) => {
      Err(DispatchError::Busy(returned.cancel_unsent()))
    }
    Err(std::sync::mpsc::TrySendError::Disconnected(returned)) => {
      Err(DispatchError::Gone(returned.cancel_unsent()))
    }
  }
}

/// Cooperative turn pacer shared by local and remote shard compute loops: yields at the shard's
/// step ceiling or whenever another task/client waits past the derived pacing quantum.
struct LocalPacer {
  ceiling_ns: u64,
  ask_ns: u64,
  turn_began: u64,
  next_ask: u64,
}

impl LocalPacer {
  fn start(quantum_ns: u64) -> Self {
    let ceiling_ns = slates_rt::futures::step_ceiling_ns().unwrap_or(quantum_ns);
    let ask_ns = slates_rt::futures::wake_cost_ns()
      .unwrap_or(quantum_ns)
      .max(quantum_ns);
    let turn_began = slates_rt::futures::now_ns();
    Self {
      ceiling_ns,
      ask_ns,
      turn_began,
      next_ask: turn_began.saturating_add(ask_ns),
    }
  }

  async fn maybe_yield(&mut self) {
    if self.ceiling_ns == 0 {
      return;
    }
    let now = slates_rt::futures::now_ns();
    if self.should_yield(now) {
      slates_rt::futures::yield_now().await;
      self.turn_began = slates_rt::futures::now_ns();
      self.next_ask = self.turn_began.saturating_add(self.ask_ns);
    }
  }

  fn should_yield(&mut self, now: u64) -> bool {
    if now.saturating_sub(self.turn_began) >= self.ceiling_ns {
      return true;
    }
    if now < self.next_ask {
      return false;
    }
    let waiting = slates_rt::futures::others_waiting();
    let after_ask = slates_rt::futures::now_ns();
    let ask_cost = after_ask.saturating_sub(now);
    self.next_ask = after_ask.saturating_add(self.ask_ns.max(ask_cost));
    waiting
  }
}

/// Executes `chunk` cooperatively on a remote shard, yielding at the shard's step ceiling or
/// whenever another task/client waits past the derived pacing quantum.
async fn run_compute_chunk_paced<I, O, F>(
  chunk: IndexedChunk<I>,
  work: F,
  quantum_ns: u64,
) -> IndexedChunk<O>
where
  F: Fn(I) -> O,
{
  let mut out = Vec::with_capacity(chunk.len());
  let mut pacer = LocalPacer::start(quantum_ns);
  for (index, item) in chunk {
    out.push((index, work(item)));
    pacer.maybe_yield().await;
  }
  out
}

/// Places `(index, output)` results back into their original positions in `slots`.
fn place_compute_outputs<O>(slots: &mut [Option<O>], outputs: Vec<(usize, O)>) {
  for (index, value) in outputs {
    if let Some(slot) = slots.get_mut(index) {
      *slot = Some(value);
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// Shape: the bounded wait the starved-shard test gives a scatter part's room: one coordinator period.
  const REPLY_ROOM_NS: u64 = crate::daemon::HEARTBEAT_NS;

  /// Shape: how often the test thread looks at a flag a shard's task sets: a tenth of a coordinator period, the
  /// collection loops' cadence (`crate::fleet::POLL_PER_PERIOD`).
  const LOOK_EVERY_NS: u64 = crate::daemon::HEARTBEAT_NS / crate::fleet::POLL_PER_PERIOD;

  /// A result carried home waits for room (2026-10-07). Do: on a shard, register a stand-in slot whose control channel
  /// holds one message, fill it, and send a result home to it with `send_back`; from the test thread, take the filler
  /// off the channel and tell the shards waiting for room, as a drain does. Expect: the result's message arrives after
  /// the filler. Before, the full channel dropped it at once; until 2026-11-18 it waited a coordinator period and was
  /// dropped after.
  #[test]
  // The test thread stands for the origin shard draining later: it must wait off-shard while the reply retries.
  #[allow(clippy::disallowed_methods)]
  fn a_result_sent_home_to_a_full_channel_waits_for_room() {
    let daemon = crate::daemon::audit_daemon();
    let (registration, receiver) = crate::daemon::observe_first(&daemon, |_state| {
      let (registration, receiver) = registry::register(
        4,
        1,
        registry::RegisterKick::Kick(slates_rt::driver::Kick::none()),
      )
      .unwrap();
      let home = registration.shard();
      let filler = SpawnRequest::new(Box::pin(async {}), None);
      registry::send_control(home, Control::Spawn(Box::new(filler))).unwrap();
      let back = SpawnRequest::new(Box::pin(async {}), None);
      send_back(home, back);
      (registration, receiver)
    });
    // The filler occupies the one slot, so the reply behind it can only land once this takes it. Both waits take the
    // daemon's budget for a slow shard: two pacing intervals were not enough on a loaded shared runner, which failed
    // this with the daemon behaving correctly (CI run 39073360651, macOS lane), and a reply that is lost never comes.
    assert!(take(&receiver, &registration).is_ok(), "the filler");
    let carried = take(&receiver, &registration);
    assert!(
      carried.is_ok(),
      "the result's message arrived once there was room"
    );
    drop(registration);
    daemon.stop();
  }

  /// A reply handed home by a caller that cannot await waits for room too (§4.3 "backpressure, never a drop";
  /// [`hand_reply_home`], [`AnswerUnstarted`]). Do: on a shard, register a stand-in slot whose control channel holds one
  /// message, fill it, and hand a reply home to it with `hand_reply_home`, from the shard's state as its callers do; from
  /// the test thread, take the filler off the channel and tell the shards waiting for room, as a drain does. Expect: the
  /// hand-off reported no refusal, and the reply's message arrives after the filler. Handed to the channel once, as
  /// until 2026-11-07, or dropped on a full channel, nothing arrives.
  #[test]
  // The test thread stands for the client's shard draining later: it must wait off-shard while the reply waits.
  #[allow(clippy::disallowed_methods)]
  fn a_reply_handed_home_to_a_full_channel_waits_for_room() {
    let daemon = crate::daemon::audit_daemon();
    let (registration, receiver, handed) = crate::daemon::observe_first(&daemon, |_state| {
      let (registration, receiver) = registry::register(
        4,
        1,
        registry::RegisterKick::Kick(slates_rt::driver::Kick::none()),
      )
      .unwrap();
      let home = registration.shard();
      let filler = SpawnRequest::new(Box::pin(async {}), None);
      registry::send_control(home, Control::Spawn(Box::new(filler))).unwrap();
      let handed = hand_reply_home(home, || {});
      (registration, receiver, handed)
    });
    assert!(handed.is_ok(), "the hand-off was refused: {handed:?}");
    assert!(take(&receiver, &registration).is_ok(), "the filler");
    assert!(
      take(&receiver, &registration).is_ok(),
      "the reply's message arrived once there was room"
    );
    drop(registration);
    daemon.stop();
  }

  /// Test support: fills this shard's task arena with tasks that park by yielding until `released` is set (no timer
  /// slot held, as `Daemon::fill_task_arena` parks its own), stopping at the first refusal or at `cap` tasks. Returns
  /// how many it spawned and whether the arena refused one, which is the fill's point.
  fn fill_this_arena(
    released: &'static std::sync::atomic::AtomicBool,
    cap: usize,
  ) -> (usize, bool) {
    for spawned in 0..cap {
      let filler = slates_rt::futures::spawn(async move {
        while !released.load(std::sync::atomic::Ordering::Acquire) {
          slates_rt::futures::yield_now().await;
        }
      });
      if filler.and_then(slates_rt::futures::detach).is_err() {
        return (spawned, true);
      }
    }
    (cap, false)
  }

  /// Shape: how long the test thread waits for a message on a stand-in slot's channel: the daemon's own budget for a
  /// slow shard's answer (`OBSERVE_BUDGET_NS`). A shard whose arena is full of fillers that yield polls each of them a
  /// step, so its steps run long; a message that is lost never comes, so no shorter bound is needed to tell it apart.
  const MESSAGE_WAIT: std::time::Duration =
    std::time::Duration::from_nanos(crate::daemon::OBSERVE_BUDGET_NS);

  /// Test support: takes the next message off a stand-in slot's channel within [`MESSAGE_WAIT`] and then tells the
  /// shards waiting for room in it, as a shard's drain that took a message tells them (`Registration::tell_room`,
  /// A-279). The test thread stands for the slot's shard draining, and a carrier waiting on it is moved by that word
  /// alone: it has no timer.
  fn take(
    receiver: &std::sync::mpsc::Receiver<Control>,
    registration: &registry::Registration,
  ) -> Result<Control, std::sync::mpsc::RecvTimeoutError> {
    let taken = receiver.recv_timeout(MESSAGE_WAIT);
    if taken.is_ok() {
      registration.tell_room();
    }
    taken
  }

  /// A-800 (goal 86b's lost replies: the counters that place a lost one). Do: from one shard, carry a reply home to
  /// another with `send_reply_home`, its end setting a flag. Expect: the end runs, the sender counts it handed
  /// (`xshard.reply_home_handed`) and the client's shard counts it run (`xshard.reply_home_ran`), so a reply handed and
  /// never run shows as the difference between the two at a 100,000-client run.
  #[test]
  // The test thread waits off-shard for the other shard to run the reply.
  #[allow(clippy::disallowed_methods)]
  fn a_reply_carried_home_is_counted_handed_where_sent_and_run_where_it_ran() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static RAN: AtomicBool = AtomicBool::new(false);
    RAN.store(false, Ordering::Release);
    let daemon = crate::daemon::audit_daemon_of(2);
    let (handed_before, home) = crate::daemon::observe_first(&daemon, |state| {
      let before = reply_home_counts().handed;
      let home = state.shards.get(1).copied().unwrap_or(state.shard);
      send_reply_home(home, || RAN.store(true, Ordering::Release));
      (before, home)
    });
    let deadline = std::time::Instant::now() + MESSAGE_WAIT;
    while !RAN.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
      std::thread::sleep(std::time::Duration::from_nanos(LOOK_EVERY_NS));
    }
    let handed = crate::daemon::observe_first(&daemon, |_| reply_home_counts().handed);
    let ran = crate::daemon::observe_at(&daemon, 1, |_| reply_home_counts().ran);
    daemon.stop();
    assert!(
      RAN.load(Ordering::Acquire),
      "the reply's end ran on shard {home}"
    );
    assert_eq!(
      (handed - handed_before, ran >= 1),
      (1, true),
      "handed {handed}, ran {ran}"
    );
  }

  /// A-800 (goal 86b's lost replies; §4.3 "backpressure, never a drop", CLAUDE.md §2 item 9). Do: on a shard, while
  /// its state is borrowed, drop unrun a reply task carried home to that shard (the drop runs the reply's end there, as
  /// an admission refusal's drop does), whose end sets a flag. Expect: the reply's end runs on its shard once the
  /// borrow is let go, resent home rather than lost, and the resend is counted (`xshard.reply_resent_borrowed`). Before,
  /// the drop found the state borrowed and returned, so the reply was lost with nothing counted: at 100,000 clients the
  /// client node answered 9,116,579 forwards on its control shard and delivered 9,113,196 home.
  #[test]
  // The test thread waits off-shard for the shard to run the resent reply.
  #[allow(clippy::disallowed_methods)]
  fn a_reply_dropped_unrun_while_its_shards_state_is_borrowed_is_resent_not_lost() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static RAN: AtomicBool = AtomicBool::new(false);
    RAN.store(false, Ordering::Release);
    let daemon = crate::daemon::audit_daemon();
    crate::daemon::observe_first(&daemon, |state| {
      let at = state.shard;
      drop(reply_task(at, || RAN.store(true, Ordering::Release)));
    });
    let deadline = std::time::Instant::now() + MESSAGE_WAIT;
    while !RAN.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
      std::thread::sleep(std::time::Duration::from_nanos(LOOK_EVERY_NS));
    }
    let counted = crate::daemon::observe_first(&daemon, |_| reply_home_counts());
    daemon.stop();
    assert!(
      RAN.load(Ordering::Acquire),
      "the reply's end ran on its shard"
    );
    assert_eq!(
      counted.resent_borrowed, 1,
      "the resend was counted: {counted:?}"
    );
  }

  /// A reply handed home waits for room even while this shard's task arena is full (goal 238; §4.3, banned items 8 and
  /// 9). Do: on a shard, register a stand-in slot whose control channel holds one message and fill it; fill this
  /// shard's task arena with tasks that park by yielding; and hand a reply home to the stand-in with `hand_reply_home`,
  /// from the shard's state as its callers do. Expect: the hand-off reported no refusal, and once the filler is taken
  /// off the channel (the shards waiting for room told, as a drain tells them) the reply's message arrives. Until
  /// 2026-11-18 the wait for room was a task spawned on this shard, which the full arena refused: the reply was lost,
  /// counted by its caller.
  #[test]
  // The test thread stands for the client's shard draining later: it must wait off-shard while the reply waits.
  #[allow(clippy::disallowed_methods)]
  fn a_reply_handed_home_while_this_shards_arena_is_full_waits_for_room() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static RELEASED: AtomicBool = AtomicBool::new(false);
    RELEASED.store(false, Ordering::Release);
    let daemon = crate::daemon::audit_daemon();
    let (registration, receiver, filled, handed) = crate::daemon::observe_first(&daemon, |state| {
      let cap = state.config.runtime.tasks_per_shard.saturating_mul(2);
      let (registration, receiver) = registry::register(
        4,
        1,
        registry::RegisterKick::Kick(slates_rt::driver::Kick::none()),
      )
      .unwrap();
      let home = registration.shard();
      let filler = SpawnRequest::new(Box::pin(async {}), None);
      registry::send_control(home, Control::Spawn(Box::new(filler))).unwrap();
      let filled = fill_this_arena(&RELEASED, cap);
      let handed = hand_reply_home(home, || {});
      (registration, receiver, filled, handed)
    });
    let (fillers, refused) = filled;
    assert!(
      refused,
      "the arena refused a filler (the precondition): {fillers} spawned"
    );
    assert!(handed.is_ok(), "the hand-off was refused: {handed:?}");
    assert!(take(&receiver, &registration).is_ok(), "the filler");
    let carried = take(&receiver, &registration);
    RELEASED.store(true, Ordering::Release);
    assert!(
      carried.is_ok(),
      "the reply's message arrived once there was room, {fillers} fillers holding the arena"
    );
    drop(registration);
    daemon.stop();
  }

  /// A task refused at admission answers its client through a full channel (goal 238; §4.3, §4.9). Do: on a shard,
  /// register a stand-in slot for the client's shard whose control channel holds one message and fill it; then, from a
  /// task of this shard, fill its task arena with tasks that park by yielding, top it up after a turn, and send this
  /// shard's own control channel a task owing the client its answer ([`AnswerUnstarted`]). The shard refuses that task
  /// at admission and drops it inside the admission, as it drops every refused task, where nothing can be spawned. Once
  /// the dropped task's guard has met the full channel, take the filler off it and tell the shards waiting for room, as a
  /// drain does. Expect: the owing task never ran, and the answer's message arrives. Until 2026-11-18 the answer waited on a task spawned there, which the full arena and the
  /// admission itself refused: lost, counted `xshard.unstarted_unanswered`, and its client waited while the daemon lived
  /// (A-232).
  #[test]
  // The test thread stands for the client's shard draining later: it must wait off-shard while the answer waits.
  #[allow(clippy::disallowed_methods)]
  fn a_task_refused_at_admission_answers_its_client_through_a_full_channel() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static RELEASED: AtomicBool = AtomicBool::new(false);
    static ADMITTED: AtomicBool = AtomicBool::new(false);
    static FILLED: AtomicBool = AtomicBool::new(false);
    static DROPPED: AtomicBool = AtomicBool::new(false);
    /// The owing task's captures. Fields drop in their order: the guard answers (or stands down, if the task ran),
    /// then the flag says it has, so the test takes the filler only after the answer met the full channel.
    struct Owing {
      guard: AnswerUnstarted,
      _then: Dropped,
    }
    struct Dropped;
    impl Drop for Dropped {
      fn drop(&mut self) {
        DROPPED.store(true, Ordering::Release);
      }
    }
    RELEASED.store(false, Ordering::Release);
    ADMITTED.store(false, Ordering::Release);
    FILLED.store(false, Ordering::Release);
    DROPPED.store(false, Ordering::Release);
    let daemon = crate::daemon::audit_daemon();
    let (registration, receiver) = crate::daemon::observe_first(&daemon, |state| {
      let cap = state.config.runtime.tasks_per_shard.saturating_mul(2);
      let at = state.shard;
      let (registration, receiver) = registry::register(
        4,
        1,
        registry::RegisterKick::Kick(slates_rt::driver::Kick::none()),
      )
      .unwrap();
      let home = registration.shard();
      let filler = SpawnRequest::new(Box::pin(async {}), None);
      registry::send_control(home, Control::Spawn(Box::new(filler))).unwrap();
      let maker = slates_rt::futures::spawn(async move {
        let (_, refused) = fill_this_arena(&RELEASED, cap);
        // A turn lets a task that ended before the fill (this observation's) give its slot back; the top-up takes it.
        slates_rt::futures::yield_now().await;
        let (_, topped) = fill_this_arena(&RELEASED, cap);
        FILLED.store(refused && topped, Ordering::Release);
        let owing = Owing {
          guard: AnswerUnstarted::new(
            home,
            at,
            0,
            0,
            slates_ipc::protocol::ReplyBody::Refused {
              refusal: slates_ipc::protocol::Refusal::Overloaded { shard: at },
            },
          ),
          _then: Dropped,
        };
        let task = SpawnRequest::new(
          Box::pin(async move {
            // The whole struct moves in, never its guard alone, so a drop unrun drops both fields in their order.
            let mut owing = owing;
            owing.guard.started();
            ADMITTED.store(true, Ordering::Release);
          }),
          None,
        );
        registry::send_control(at, Control::Spawn(Box::new(task))).unwrap();
        // This task keeps its own slot until released, so the arena is still full when the shard drains its channel.
        while !RELEASED.load(Ordering::Acquire) {
          slates_rt::futures::yield_now().await;
        }
      });
      maker.and_then(slates_rt::futures::detach).unwrap();
      (registration, receiver)
    });
    let began = std::time::Instant::now();
    while !DROPPED.load(Ordering::Acquire) {
      assert!(
        began.elapsed() < MESSAGE_WAIT,
        "the owing task was dropped within {MESSAGE_WAIT:?}"
      );
      std::thread::sleep(std::time::Duration::from_nanos(LOOK_EVERY_NS));
    }
    assert!(take(&receiver, &registration).is_ok(), "the filler");
    let answered = take(&receiver, &registration);
    RELEASED.store(true, Ordering::Release);
    assert!(
      FILLED.load(Ordering::Acquire),
      "the arena refused a filler, before and after the turn (the precondition)"
    );
    assert!(
      !ADMITTED.load(Ordering::Acquire),
      "the owing task was refused at admission (the precondition), not run"
    );
    assert!(
      answered.is_ok(),
      "the answer's message arrived once there was room"
    );
    drop(registration);
    daemon.stop();
  }

  /// The carrier keeps at most its bound, sends what it keeps in order, and refuses one past the bound to its sender,
  /// counted (§4.3; CLAUDE.md §2 item 8; goal 238). Do: start a one-shard daemon with one client a shard, so its
  /// derived bound (`DaemonConfig::kept_bound`) is about one task arena; on its shard, register a stand-in slot whose
  /// control channel holds half the bound and fill it; hand `bound` numbered replies home to the stand-in, from the
  /// shard's state as `hand_reply_home`'s callers do, then one more. Expect: each of the `bound` hand-offs was taken,
  /// and the one past them was refused to its sender and never ran; the shard's report counts one
  /// `xshard.keep_refused`, and its waits for room `bound` begun, all held at once. Then take every message off the
  /// channel, running each and telling the shards waiting for room after each, as a drain does: the fillers arrive,
  /// then the `bound` replies in the order they were handed home, and nothing else; every wait has ended. The channel
  /// holds half of what is kept, so every send of what is kept meets it full part-way. Kept past its bound, the last
  /// hand-off is taken; a send refused part-way and put back behind the rest rather than in front, the numbers arrive
  /// out of order; a carrier that does not ask its target for room is never woken again, and no reply arrives.
  #[test]
  // The test thread stands for the client's shard draining later: it must wait off-shard while the replies wait.
  #[allow(clippy::disallowed_methods)]
  fn the_carrier_keeps_its_bound_in_order_and_refuses_one_past_it() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    static OUT_OF_ORDER: AtomicUsize = AtomicUsize::new(0);
    static PAST_RAN: AtomicBool = AtomicBool::new(false);
    NEXT.store(0, Ordering::Release);
    OUT_OF_ORDER.store(0, Ordering::Release);
    PAST_RAN.store(false, Ordering::Release);
    let daemon = crate::daemon::audit_daemon_configured(|config| config.clients_per_shard = 1);
    let (registration, receiver, bound, room, taken, past) =
      crate::daemon::observe_first(&daemon, |state| {
        let bound = state.config.kept_bound().get();
        let room = (bound / 2).max(1);
        let (registration, receiver) = registry::register(
          4,
          room,
          registry::RegisterKick::Kick(slates_rt::driver::Kick::none()),
        )
        .unwrap();
        let home = registration.shard();
        for _ in 0..room {
          let filler = SpawnRequest::new(Box::pin(async {}), None);
          registry::send_control(home, Control::Spawn(Box::new(filler))).unwrap();
        }
        let taken = (0..bound)
          .filter(|&number| {
            hand_reply_home(home, move || {
              if NEXT.fetch_add(1, Ordering::AcqRel) != number {
                OUT_OF_ORDER.fetch_add(1, Ordering::AcqRel);
              }
            })
            .is_ok()
          })
          .count();
        let past = hand_reply_home(home, || PAST_RAN.store(true, Ordering::Release));
        (registration, receiver, bound, room, taken, past)
      });
    println!("the carrier's bound: {bound} replies, the stand-in channel {room}");
    assert_eq!(taken, bound, "every hand-off up to the bound was taken");
    assert!(
      past.is_err(),
      "the hand-off past the bound was refused to its sender: {past:?}"
    );
    let (refused, held) = crate::daemon::observe_first(&daemon, |state| {
      let report = crate::verbs::shard_report(state, false);
      let refused: u64 = report
        .refusals
        .iter()
        .filter(|counted| counted.kind == KEEP_REFUSED)
        .map(|counted| counted.count)
        .sum();
      (refused, room_waits())
    });
    assert_eq!(refused, 1, "the shard's report counts the one refused keep");
    let bound_waits = u64::try_from(bound).unwrap();
    assert_eq!(
      (held.started, held.peak),
      (bound_waits, bound_waits),
      "every kept reply is a wait for room, all held at once"
    );
    let ran = run_until_every_reply_arrived(&receiver, &registration, (&NEXT, bound));
    let after = crate::daemon::observe_first(&daemon, |_| room_waits());
    assert_eq!(
      ran,
      room + bound,
      "the fillers, then the replies, and nothing else"
    );
    assert!(receiver.try_recv().is_err(), "no message was sent twice");
    assert_eq!(
      OUT_OF_ORDER.load(Ordering::Acquire),
      0,
      "the replies arrived in the order they were handed home"
    );
    assert!(
      !PAST_RAN.load(Ordering::Acquire),
      "the refused reply never ran"
    );
    assert_eq!(
      (after.ended, after.now),
      (after.started, 0),
      "every wait for room ended once its reply was sent"
    );
    drop(registration);
    daemon.stop();
  }

  /// The drain of `the_carrier_keeps_its_bound_in_order_and_refuses_one_past_it`: take every message off the stand-in's
  /// channel and run it, as the client's shard would, until `next` counts all `bound` replies. Expect each a task that
  /// runs to its end at once, and a message within the wait each time. Returns the messages run.
  fn run_until_every_reply_arrived(
    receiver: &std::sync::mpsc::Receiver<Control>,
    registration: &registry::Registration,
    (next, bound): (&std::sync::atomic::AtomicUsize, usize),
  ) -> usize {
    use std::sync::atomic::Ordering;
    let mut ran = 0_usize;
    while next.load(Ordering::Acquire) < bound {
      match take(receiver, registration) {
        Ok(Control::Spawn(mut request)) => {
          let mut context = Context::from_waker(Waker::noop());
          assert!(
            request.future.as_mut().poll(&mut context).is_ready(),
            "a message's task runs to its end at once"
          );
        }
        Ok(_) => panic!("only tasks were sent"),
        Err(error) => panic!(
          "{} of {bound} replies arrived, then none within {MESSAGE_WAIT:?}: {error:?}",
          next.load(Ordering::Acquire)
        ),
      }
      ran += 1;
    }
    ran
  }

  /// A-740's labels through the cross-shard task helpers (w-forming, 2026-11-20; found by use: a 2,933 ms poll on a
  /// fleet member's shard was named `xshard.rs` and `fleet.rs` lines inside these helpers, not the work). Do: on a shard,
  /// from a task there, make a `task_within` and a `task_in_shard_time` call to that same shard whose future reads the
  /// task the shard's pulse says it is polling. Expect each named by the line of this test that made the call. Before,
  /// both were named by the line in `spawn_carrying_home` that spawned them, whatever work they carried.
  #[test]
  // The test thread waits off-shard for what the shard's tasks report.
  #[allow(clippy::disallowed_methods)]
  fn a_cross_shard_tasks_label_names_the_line_that_asked_for_it() {
    /// Shape: the calls' deadline and budget: a coordinator period, far past a future that answers at once.
    const DEADLINE_NS: u64 = crate::daemon::HEARTBEAT_NS;
    /// Shape: how long the test thread waits for each report.
    const REPORT_WAIT: std::time::Duration = std::time::Duration::from_secs(10);
    let daemon = crate::daemon::audit_daemon();
    let (seen, labels) = std::sync::mpsc::sync_channel::<(u32, Option<u32>)>(2);
    crate::daemon::observe_first(&daemon, move |state| {
      let home = state.shard;
      let caller = slates_rt::futures::spawn(async move {
        let polled = move || {
          slates_rt::registry::with_entry(home, |entry| entry.pulse.polling().label)
            .flatten()
            .and_then(|label| match label {
              slates_rt::label::TaskLabel::Site(site) if site.file().ends_with("xshard.rs") => {
                Some(site.line())
              }
              _ => None,
            })
        };
        let within_line = line!() + 1;
        let within = task_within(home, home, move || async move { polled() }, DEADLINE_NS).await;
        let _ = seen.try_send((within_line, within.flatten()));
        // The call's line: the one below this binding's, as rustfmt lays it out.
        let shard_time_line = line!() + 2;
        let shard_time =
          task_in_shard_time(home, home, move || async move { polled() }, DEADLINE_NS).await;
        let _ = seen.try_send((shard_time_line, shard_time.flatten()));
      })
      .unwrap();
      slates_rt::futures::detach(caller).unwrap();
    });
    for helper in ["task_within", "task_in_shard_time"] {
      let (asked_at, named) = labels.recv_timeout(REPORT_WAIT).unwrap();
      assert_eq!(
        named,
        Some(asked_at),
        "a {helper} task is named by the line that asked for it"
      );
    }
    daemon.stop();
  }

  /// §4.3 cancellation safety, the same on every shard (R8). Do: on a shard, from a task there, make a `task_within`
  /// call to that same shard whose future parks past the call's deadline and then reports that it ended. Expect the
  /// call answered `None` at its deadline and the future run to its end anyway, as a call to another shard runs. Until
  /// 2026-11-06 a call to its own shard dropped the future at the deadline: a live dispatch on the control shard
  /// (`live_ship::send_from_control`) was dropped mid-exchange, the fleet sessions it had borrowed were never returned
  /// nor their links dropped, and an owner sent to no candidate again (`crates/cli/tests/live_chaos.rs`, the rolling
  /// partition: both of the owner's sessions `lent=true` for good, a write never answered).
  #[test]
  // The test thread waits off-shard for what the shard's task reports.
  #[allow(clippy::disallowed_methods)]
  fn a_call_to_its_own_shard_runs_its_future_to_the_end_past_the_deadline() {
    /// Shape: the call's deadline, a few timer ticks.
    const DEADLINE_NS: u64 = 5_000_000;
    /// Shape: how long the future parks: well past the deadline.
    const PARKED_NS: u64 = 50_000_000;
    /// Shape: how long the test thread waits for each report.
    const REPORT_WAIT: std::time::Duration = std::time::Duration::from_secs(10);
    let daemon = crate::daemon::audit_daemon();
    let (ended, ended_seen) = std::sync::mpsc::sync_channel::<()>(1);
    let (answered, answer_seen) = std::sync::mpsc::sync_channel::<bool>(1);
    crate::daemon::observe_first(&daemon, move |state| {
      let home = state.shard;
      let caller = slates_rt::futures::spawn(async move {
        let answer = task_within(
          home,
          home,
          move || async move {
            let _ = slates_rt::futures::sleep(PARKED_NS).await;
            let _ = ended.try_send(());
          },
          DEADLINE_NS,
        )
        .await;
        let _ = answered.try_send(answer.is_some());
      })
      .unwrap();
      slates_rt::futures::detach(caller).unwrap();
    });
    assert_eq!(
      answer_seen.recv_timeout(REPORT_WAIT),
      Ok(false),
      "the call answered None at its deadline"
    );
    assert!(
      ended_seen.recv_timeout(REPORT_WAIT).is_ok(),
      "the future ran to its end past the call's deadline"
    );
    daemon.stop();
  }

  /// A wait for room's window (`given_room_in_shard_time`, a scatter part's) is a span of time on a busy shard too
  /// (2026-11-06). Do: on a shard, fill a stand-in slot's one-message channel and never drain it (the stand-in has no
  /// thread whose clock it records, so it is waited the one window, A-426); keep the shard busy 20 ms at a time back to
  /// back with a task that spins and yields; and wait for room there with one coordinator period as the window. Expect:
  /// the wait gives up about one coordinator period after it began, not much more. Before 2026-11-06 it was a count of
  /// tries of one pause each, and each try lasted a pause plus the shard's busy poll; since 2026-11-18 (A-296) it asks
  /// for room and waits for the drain's word, which never comes here, so only the window's end ends it.
  #[test]
  // The test thread waits for the result off the shard.
  #[allow(clippy::disallowed_methods)]
  fn a_bounded_wait_for_room_waits_its_period_in_time_on_a_starved_shard() {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    /// Shape: how long the starver keeps the shard busy at a time: a fifth of the room wait's budget (20 ms), so the
    /// deadline falls inside a busy poll.
    const STARVED_FOR_NS: u64 = REPLY_ROOM_NS / 5;
    static DONE: AtomicBool = AtomicBool::new(false);
    static WAITED_NS: AtomicU64 = AtomicU64::new(0);
    static SENT: AtomicBool = AtomicBool::new(true);
    static LONGEST_POLL_NS: AtomicU64 = AtomicU64::new(0);
    DONE.store(false, Ordering::Release);
    LONGEST_POLL_NS.store(0, Ordering::Release);
    let daemon = crate::daemon::audit_daemon();
    let (registration, receiver) = crate::daemon::observe_first(&daemon, |_state| {
      let (registration, receiver) = registry::register(
        4,
        1,
        registry::RegisterKick::Kick(slates_rt::driver::Kick::none()),
      )
      .unwrap();
      let home = registration.shard();
      let filler = SpawnRequest::new(Box::pin(async {}), None);
      registry::send_control(home, Control::Spawn(Box::new(filler))).unwrap();
      let starver = slates_rt::futures::spawn(async {
        while !DONE.load(Ordering::Acquire) {
          // A busy poll of a fixed length: a spin, since a short sleep on macOS under a launchd job's timer policy
          // comes back several times late (CLAUDE.md, the loop-responsiveness gotcha).
          let began = std::time::Instant::now();
          while began.elapsed() < std::time::Duration::from_nanos(STARVED_FOR_NS) {
            std::hint::spin_loop();
          }
          // How long the poll really held the shard, preemption by the host included: the wait's overshoot past its
          // deadline is at most the poll under way then, so the bound is measured, not assumed.
          let held = u64::try_from(began.elapsed().as_nanos()).unwrap_or(u64::MAX);
          LONGEST_POLL_NS.fetch_max(held, Ordering::AcqRel);
          slates_rt::futures::yield_now().await;
        }
      })
      .unwrap();
      slates_rt::futures::detach(starver).unwrap();
      let waiter = slates_rt::futures::spawn(async move {
        let began = slates_rt::futures::now_ns();
        let sent = given_room_in_shard_time(
          home,
          Control::Spawn(Box::new(SpawnRequest::new(Box::pin(async {}), None))),
          REPLY_ROOM_NS,
        )
        .await;
        WAITED_NS.store(
          slates_rt::futures::now_ns().saturating_sub(began),
          Ordering::Release,
        );
        SENT.store(sent, Ordering::Release);
        DONE.store(true, Ordering::Release);
      })
      .unwrap();
      slates_rt::futures::detach(waiter).unwrap();
      (registration, receiver)
    });
    let started = std::time::Instant::now();
    while !DONE.load(Ordering::Acquire) {
      assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "the wait ended"
      );
      std::thread::sleep(std::time::Duration::from_nanos(LOOK_EVERY_NS));
    }
    let waited = WAITED_NS.load(Ordering::Acquire);
    let longest = LONGEST_POLL_NS.load(Ordering::Acquire);
    // The budget, then at most the busy poll under way at the deadline and the waiter's own next turn behind another,
    // and a tenth of a period for the deadline's timer tick and wake: a deadline overshoots by that, where a count of
    // tries overshoots by a poll for every try.
    let bound = REPLY_ROOM_NS + 2 * longest + LOOK_EVERY_NS;
    println!(
      "a result's wait for room on a busy shard: {waited} ns (longest busy poll {longest} ns, bound {bound} ns)"
    );
    assert!(!SENT.load(Ordering::Acquire), "the channel never had room");
    assert!(
      waited < bound,
      "the wait for room took {waited} ns on a busy shard, against a {REPLY_ROOM_NS} ns budget and a {longest} ns \
       longest poll"
    );
    drop(receiver);
    drop(registration);
    daemon.stop();
  }

  /// R3's class A (A-426): a part waits for room while its target steps. Do: from a thread of its own, register a
  /// stand-in shard whose control channel holds one message and step it once each look's span ([`LOOK_EVERY_NS`]),
  /// asleep between (a shard stepping slowly, whose channel others keep full); fill its channel; on a shard, send it a
  /// part with the wait a scatter's part takes; from the test thread, take the filler off the channel (the waiting
  /// shards told, as a drain tells them) only once the wait's first window and a quarter of another have passed. Expect:
  /// the part sent, and its message the next on the channel. Before, the first window was the whole wait, on the wall,
  /// and the part was refused with its target alive and stepping.
  #[test]
  // The test thread stands for the target's drain: it must wait off-shard.
  #[allow(clippy::disallowed_methods)]
  fn a_part_waits_for_room_while_its_target_steps() {
    use std::sync::atomic::{AtomicBool, Ordering};
    static STEPPING: AtomicBool = AtomicBool::new(true);
    STEPPING.store(true, Ordering::Release);
    let (made, stand_in) = std::sync::mpsc::sync_channel(1);
    let target_thread = std::thread::spawn(move || {
      let (registration, receiver) = registry::register(
        4,
        1,
        registry::RegisterKick::Kick(slates_rt::driver::Kick::none()),
      )
      .unwrap();
      let shard = registration.shard();
      made.send((registration, receiver)).unwrap();
      let mut steps = 0u64;
      while STEPPING.load(Ordering::Acquire) {
        steps += 1;
        registry::with_entry(shard, |entry| entry.pulse.record(steps, 0, 0, 0, 0));
        std::thread::sleep(std::time::Duration::from_nanos(LOOK_EVERY_NS));
      }
    });
    let (registration, receiver) = stand_in.recv().unwrap();
    let target = registration.shard();
    let filler = SpawnRequest::new(Box::pin(async {}), None);
    registry::send_control(target, Control::Spawn(Box::new(filler))).unwrap();
    let daemon = crate::daemon::audit_daemon();
    let (sent, given) = std::sync::mpsc::sync_channel(1);
    crate::daemon::observe_first(&daemon, move |_state| {
      let part = Control::Spawn(Box::new(SpawnRequest::new(Box::pin(async {}), None)));
      let waiter = slates_rt::futures::spawn(async move {
        let given = given_room_in_shard_time(target, part, crate::verbs::PART_ROOM_BUDGET_NS).await;
        let _ = sent.send(given);
      })
      .unwrap();
      slates_rt::futures::detach(waiter).unwrap();
    });
    std::thread::sleep(std::time::Duration::from_nanos(
      crate::verbs::PART_ROOM_BUDGET_NS + crate::verbs::PART_ROOM_BUDGET_NS / 4,
    ));
    assert!(take(&receiver, &registration).is_ok(), "the filler");
    let part_sent = given.recv_timeout(MESSAGE_WAIT);
    STEPPING.store(false, Ordering::Release);
    target_thread.join().unwrap();
    assert_eq!(
      part_sent,
      Ok(true),
      "the part was sent once its stepping target made room"
    );
    assert!(
      receiver.recv_timeout(MESSAGE_WAIT).is_ok(),
      "the part's message is on the channel"
    );
    drop(receiver);
    drop(registration);
    daemon.stop();
  }

  /// A-426's rule, over scripted readings. Do: judge a window's end for a target that stepped; one that took no step and
  /// waits for a CPU, with CPU left and with its budget run; one that took no step and is blocked; one blocked at the
  /// scheduler's look whose second step read shows a step; and one whose steps cannot be read. Expect: a whole window
  /// for the steps; the CPU left (at most a window) for the starved one with some, nothing past its budget; nothing for
  /// the blocked one; a whole window for the one that stepped between the reads; nothing unread.
  #[test]
  fn a_room_wait_goes_on_while_its_target_steps_or_starves_and_ends_when_it_does_neither() {
    let budget = crate::verbs::PART_ROOM_BUDGET_NS;
    let rule = || RoomRule {
      budget_ns: budget,
      cpu_budget_ns: budget,
      steps: Some(10),
      cpu_began: Some(1_000),
    };
    let run = |state| {
      Some(slates_rt::RunReading {
        state,
        waited_ns: None,
        uninterruptible: None,
      })
    };
    let runnable = slates_rt::RunState::Runnable;
    let blocked = slates_rt::RunState::Blocked;
    assert_eq!(
      rule().judge(|| Some(11), || run(blocked), || Some(1_000)),
      Some(budget),
      "a target that stepped is draining"
    );
    assert_eq!(
      rule().judge(|| Some(10), || run(runnable), || Some(1_000 + budget / 4)),
      Some(budget - budget / 4),
      "a starved target is waited for the CPU it has not yet run"
    );
    assert_eq!(
      rule().judge(|| Some(10), || run(runnable), || Some(1_000 + budget)),
      None,
      "a target busy in one poll past its budget is not draining"
    );
    assert_eq!(
      rule().judge(|| Some(10), || run(blocked), || Some(1_000)),
      None,
      "a target that took no step and waits on something else is not draining"
    );
    let mut reads = [Some(10), Some(12)].into_iter();
    assert_eq!(
      rule().judge(|| reads.next().flatten(), || run(blocked), || Some(1_000)),
      Some(budget),
      "a target that stepped between the reads is draining"
    );
    assert_eq!(
      rule().judge(|| None, || run(runnable), || Some(1_000)),
      None,
      "a target whose steps cannot be read is given up"
    );
    let mut stepped = rule();
    assert_eq!(
      stepped.judge(|| Some(11), || run(blocked), || Some(1_000)),
      Some(budget)
    );
    assert_eq!(
      stepped.judge(|| Some(11), || run(blocked), || Some(1_000)),
      None,
      "the mark moved with the step: the same count again is no step"
    );
  }

  struct Released(std::sync::mpsc::SyncSender<()>);

  impl Drop for Released {
    fn drop(&mut self) {
      let _ = self.0.try_send(());
    }
  }

  /// T-0.3, §4.3 cancellation; AUD-17: drop a pending call before or after its reply arrives.
  /// Expect the reply's owned resource to be released, including when a late delivery races cancellation.
  #[test]
  fn cancelling_a_call_releases_its_reply_before_or_after_delivery() {
    for delivered_first in [false, true] {
      let id = register();
      let call = CrossShardCall::<Released> {
        target: 0,
        id: Some(id),
        ready: None,
        _thread: PhantomData,
      };
      let (sent, received) = std::sync::mpsc::sync_channel(1);
      let reply = Box::new(Some(Released(sent)));
      if delivered_first {
        deliver(id, reply);
        drop(call);
      } else {
        drop(call);
        deliver(id, reply);
      }
      assert_eq!(
        received.try_recv(),
        Ok(()),
        "cancelled call retained the reply; delivered first: {delivered_first}"
      );
    }
  }

  /// R2 / R8: multi-shard `scatter_compute` preserves exact item order on skewed weights, proves
  /// remote shards ran via `COMPUTE_SCATTER_REMOTE_CHUNKS`, degenerates cleanly at 1 shard, and
  /// tolerates mid-flight cancellation without leaking state.
  #[test]
  fn scatter_compute_balances_across_shards_preserves_order_and_cancels_cleanly() {
    let daemon = crate::daemon::audit_daemon();
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    crate::daemon::observe_first(&daemon, move |state| {
      let origin = state.shard;
      let shards = state.shards.clone();
      let quantum = state.config.step_quantum_ns();
      let task = slates_rt::futures::spawn(async move {
        let items: Vec<(usize, Vec<u8>)> = (0..64)
          .map(|idx| {
            let len = if idx % 11 == 0 { 4096 } else { 37 + idx * 13 };
            (idx, vec![u8::try_from(idx).unwrap_or(0); len])
          })
          .collect();
        let expected: Vec<(usize, [u8; 32])> = items
          .iter()
          .map(|(idx, bytes)| (*idx, *blake3::hash(bytes).as_bytes()))
          .collect();

        // Single-shard degenerate (R8): zero remote chunks, identical outputs.
        let one = scatter_compute(
          origin,
          &[origin],
          items.clone(),
          |(_, bytes)| u64::try_from(bytes.len()).unwrap_or(u64::MAX),
          |(idx, bytes)| (idx, *blake3::hash(&bytes).as_bytes()),
          quantum,
        )
        .await
        .expect("single-shard scatter");
        assert_eq!(one, expected);

        // Multi-shard scatter across all daemon shards.
        let before = state::with_state(|s| {
          s.refusals
            .get(COMPUTE_SCATTER_REMOTE_CHUNKS)
            .copied()
            .unwrap_or(0)
        })
        .unwrap_or(0);
        let many = scatter_compute(
          origin,
          &shards,
          items.clone(),
          |(_, bytes)| u64::try_from(bytes.len()).unwrap_or(u64::MAX),
          |(idx, bytes)| (idx, *blake3::hash(&bytes).as_bytes()),
          quantum,
        )
        .await
        .expect("multi-shard scatter");
        assert_eq!(many, expected);
        let after = state::with_state(|s| {
          s.refusals
            .get(COMPUTE_SCATTER_REMOTE_CHUNKS)
            .copied()
            .unwrap_or(0)
        })
        .unwrap_or(0);
        if shards.len() > 1 {
          assert!(
            after > before,
            "expected remote shards to run chunks: before={before} after={after}"
          );
        }

        // Cancellation safety: dropping a launched scatter mid-flight leaves subsequent scatters healthy.
        let dropped = ComputeScatter::launch(
          origin,
          &shards,
          items.clone(),
          |(_, bytes)| u64::try_from(bytes.len()).unwrap_or(u64::MAX),
          |(idx, bytes)| (idx, *blake3::hash(&bytes).as_bytes()),
          quantum,
        );
        drop(dropped);
        let after_cancel = scatter_compute(
          origin,
          &shards,
          items,
          |(_, bytes)| u64::try_from(bytes.len()).unwrap_or(u64::MAX),
          |(idx, bytes)| (idx, *blake3::hash(&bytes).as_bytes()),
          quantum,
        )
        .await
        .expect("scatter after cancel");
        assert_eq!(after_cancel, expected);
        let _ = tx.send(());
      })
      .expect("spawn scatter test");
      let _ = slates_rt::futures::detach(task);
    });
    rx.recv_timeout(std::time::Duration::from_secs(15))
      .expect("scatter test completed");
    daemon.stop();
  }

  /// R2 / R3 / R8 / R9: `ComputeScatter` fans out across both remote shards and parked
  /// `BulkPool` helpers, preserves exact item order against a serial oracle, proves helper
  /// execution via `bulk_pool::completed_chunks` / `completed_items` and
  /// `COMPUTE_SCATTER_BULK_CHUNKS`, keeps `launch_local` strictly local, and joins cleanly.
  #[test]
  fn compute_scatter_fans_out_to_bulk_helpers_matches_oracle_and_moves_counters() {
    let daemon = crate::daemon::audit_daemon_of(2);
    let mut pool = crate::bulk_pool::BulkPool::start(4, 2).expect("4-worker bulk pool starts");
    let pool_end = pool.end();
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    crate::daemon::observe_first(&daemon, move |state| {
      crate::bulk_pool::install(Some(pool_end));
      let origin = state.shard;
      let shards = state.shards.clone();
      let quantum = state.config.step_quantum_ns();
      let task = slates_rt::futures::spawn(async move {
        let items: Vec<(usize, Vec<u8>)> = (0..64)
          .map(|idx| {
            let len = if idx % 7 == 0 { 8192 } else { 41 + idx * 17 };
            (idx, vec![u8::try_from(idx).unwrap_or(0); len])
          })
          .collect();
        let expected: Vec<(usize, [u8; 32])> = items
          .iter()
          .map(|(idx, bytes)| (*idx, *blake3::hash(bytes).as_bytes()))
          .collect();

        // `launch_local` executes strictly on the origin shard thread with zero remote or helper
        // dispatch (verified via both per-shard counter isolation and observed thread IDs).
        let origin_tid = std::thread::current().id();
        let local_bulk_before = state::with_state(|s| {
          s.refusals
            .get(COMPUTE_SCATTER_BULK_CHUNKS)
            .copied()
            .unwrap_or(0)
        })
        .unwrap_or(0);
        let local_out = ComputeScatter::launch_local(
          items.clone(),
          |(idx, bytes)| {
            (
              idx,
              *blake3::hash(&bytes).as_bytes(),
              std::thread::current().id(),
            )
          },
          quantum,
        )
        .finish()
        .await
        .expect("local scatter");
        let local_hashes: Vec<(usize, [u8; 32])> = local_out
          .iter()
          .map(|(idx, hash, tid)| {
            assert_eq!(*tid, origin_tid, "launch_local must run on origin shard");
            (*idx, *hash)
          })
          .collect();
        assert_eq!(local_hashes, expected);
        let local_bulk_after = state::with_state(|s| {
          s.refusals
            .get(COMPUTE_SCATTER_BULK_CHUNKS)
            .copied()
            .unwrap_or(0)
        })
        .unwrap_or(0);
        assert_eq!(
          local_bulk_after, local_bulk_before,
          "launch_local must not dispatch to bulk helpers"
        );

        // `scatter_compute` fans out across origin + remote shard + 4 bulk helpers.
        let chunks_before = crate::bulk_pool::completed_chunks();
        let items_before = crate::bulk_pool::completed_items();
        let bulk_before = state::with_state(|s| {
          s.refusals
            .get(COMPUTE_SCATTER_BULK_CHUNKS)
            .copied()
            .unwrap_or(0)
        })
        .unwrap_or(0);

        let scattered = scatter_compute(
          origin,
          &shards,
          items.clone(),
          |(_, bytes)| u64::try_from(bytes.len()).unwrap_or(u64::MAX),
          |(idx, bytes)| (idx, *blake3::hash(&bytes).as_bytes()),
          quantum,
        )
        .await
        .expect("scatter across shards and bulk helpers");
        assert_eq!(scattered, expected);

        let chunks_after = crate::bulk_pool::completed_chunks();
        let items_after = crate::bulk_pool::completed_items();
        let bulk_after = state::with_state(|s| {
          s.refusals
            .get(COMPUTE_SCATTER_BULK_CHUNKS)
            .copied()
            .unwrap_or(0)
        })
        .unwrap_or(0);
        assert!(
          chunks_after > chunks_before,
          "expected bulk helpers to execute chunks: before={chunks_before} after={chunks_after}"
        );
        assert!(
          items_after > items_before,
          "expected bulk helpers to execute items: before={items_before} after={items_after}"
        );
        assert!(
          bulk_after > bulk_before,
          "expected COMPUTE_SCATTER_BULK_CHUNKS to advance: before={bulk_before} after={bulk_after}"
        );

        // `launch_remote` dispatches 100% of items off origin onto remote shard + bulk helpers.
        let remote_chunks_before = crate::bulk_pool::completed_chunks();
        let remote_out = ComputeScatter::launch_remote(
          origin,
          &shards,
          items,
          |(_, bytes)| u64::try_from(bytes.len()).unwrap_or(u64::MAX),
          |(idx, bytes)| (idx, *blake3::hash(&bytes).as_bytes()),
          quantum,
        )
        .finish()
        .await
        .expect("remote scatter across shard and bulk helpers");
        assert_eq!(remote_out, expected);
        assert!(
          crate::bulk_pool::completed_chunks() > remote_chunks_before,
          "launch_remote must engage bulk helpers"
        );

        crate::bulk_pool::install(None);
        let _ = tx.send(());
      })
      .expect("spawn bulk helper scatter test");
      let _ = slates_rt::futures::detach(task);
    });
    rx.recv_timeout(std::time::Duration::from_secs(15))
      .expect("bulk helper scatter test completed");
    pool.stop();
    daemon.stop();
  }

  /// Banned #8 / Robustness: when a parked bulk helper's bounded queue is completely full,
  /// `ComputeScatter` falls back seamlessly to local execution without blocking or losing any item.
  #[test]
  fn compute_scatter_falls_back_locally_on_full_bulk_helper_queue_with_zero_loss() {
    let daemon = crate::daemon::audit_daemon();
    let mut pool = crate::bulk_pool::BulkPool::start(1, 1).expect("1-worker bulk pool starts");
    let (started_tx, started_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let (filler_done_tx, filler_done_rx) = std::sync::mpsc::sync_channel::<()>(1);

    // Occupy the lone helper thread and fill its 1-slot bounded queue from the test thread
    // before launching `ComputeScatter` on the shard.
    crate::bulk_pool::install(Some(pool.end()));
    assert!(
      crate::bulk_pool::try_dispatch(
        0,
        crate::bulk_pool::BulkJob::new(move |meter| {
          let _ = started_tx.send(());
          let _ = release_rx.recv();
          meter.record_items(1);
        })
      )
      .is_ok()
    );
    started_rx
      .recv_timeout(std::time::Duration::from_secs(5))
      .expect("blocker entered helper");
    assert!(
      crate::bulk_pool::try_dispatch(
        0,
        crate::bulk_pool::BulkJob::new(move |meter| {
          meter.record_items(1);
          let _ = filler_done_tx.send(());
        })
      )
      .is_ok()
    );
    crate::bulk_pool::install(None);

    let pool_end = pool.end();
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    crate::daemon::observe_first(&daemon, move |state| {
      crate::bulk_pool::install(Some(pool_end));
      let origin = state.shard;
      let quantum = state.config.step_quantum_ns();
      let task = slates_rt::futures::spawn(async move {
        let items: Vec<(usize, Vec<u8>)> = (0..32)
          .map(|idx| (idx, vec![u8::try_from(idx).unwrap_or(0); 64 + idx * 19]))
          .collect();
        let expected: Vec<(usize, [u8; 32])> = items
          .iter()
          .map(|(idx, bytes)| (*idx, *blake3::hash(bytes).as_bytes()))
          .collect();
        let out = scatter_compute(
          origin,
          &[origin],
          items,
          |(_, bytes)| u64::try_from(bytes.len()).unwrap_or(u64::MAX),
          |(idx, bytes)| (idx, *blake3::hash(&bytes).as_bytes()),
          quantum,
        )
        .await
        .expect("fallback scatter completes without losing items");
        assert_eq!(out, expected);
        crate::bulk_pool::install(None);
        let _ = tx.send(());
      })
      .expect("spawn backpressure test");
      let _ = slates_rt::futures::detach(task);
    });

    rx.recv_timeout(std::time::Duration::from_secs(15))
      .expect("fallback scatter completed while helper queue stayed full");
    release_tx.send(()).expect("release helper blocker");
    filler_done_rx
      .recv_timeout(std::time::Duration::from_secs(5))
      .expect("queued filler job drained after release");
    pool.stop();
    daemon.stop();
  }

  /// Cancellation safety: dropping a launched `ComputeScatter` mid-flight while bulk helpers are
  /// executing drops their outputs cleanly on the closed receiver without leaking or wedging
  /// subsequent scatters or pool shutdown.
  #[test]
  fn compute_scatter_cancelling_bulk_helpers_mid_flight_leaks_nothing() {
    let daemon = crate::daemon::audit_daemon();
    let mut pool = crate::bulk_pool::BulkPool::start(2, 1).expect("2-worker bulk pool starts");
    let pool_end = pool.end();
    let (gate_tx, gate_rx) = std::sync::mpsc::sync_channel::<()>(2);
    let (tx, rx) = std::sync::mpsc::sync_channel(1);

    crate::daemon::observe_first(&daemon, move |state| {
      crate::bulk_pool::install(Some(pool_end));
      let origin = state.shard;
      let quantum = state.config.step_quantum_ns();
      let task = slates_rt::futures::spawn(async move {
        let items: Vec<(usize, Vec<u8>)> = (0..32)
          .map(|idx| (idx, vec![u8::try_from(idx).unwrap_or(0); 128 + idx * 11]))
          .collect();
        let expected: Vec<(usize, [u8; 32])> = items
          .iter()
          .map(|(idx, bytes)| (*idx, *blake3::hash(bytes).as_bytes()))
          .collect();

        // Launch 100% onto the 2 bulk helpers and immediately cancel by dropping the handle.
        let cancelled = ComputeScatter::launch_remote(
          origin,
          &[origin],
          items.clone(),
          |(_, bytes)| u64::try_from(bytes.len()).unwrap_or(u64::MAX),
          |(idx, bytes)| (idx, *blake3::hash(&bytes).as_bytes()),
          quantum,
        );
        drop(cancelled);

        // Immediately run another scatter on the same pool; must complete with exact oracle match.
        let follow_up = scatter_compute(
          origin,
          &[origin],
          items,
          |(_, bytes)| u64::try_from(bytes.len()).unwrap_or(u64::MAX),
          |(idx, bytes)| (idx, *blake3::hash(&bytes).as_bytes()),
          quantum,
        )
        .await
        .expect("follow-up scatter after mid-flight cancellation");
        assert_eq!(follow_up, expected);

        let _ = gate_tx.send(());
        crate::bulk_pool::install(None);
        let _ = tx.send(());
      })
      .expect("spawn cancellation test");
      let _ = slates_rt::futures::detach(task);
    });

    rx.recv_timeout(std::time::Duration::from_secs(15))
      .expect("cancellation test completed");
    gate_rx
      .recv_timeout(std::time::Duration::from_secs(5))
      .expect("shard cleared TLS");
    pool.stop();
    daemon.stop();
  }

  /// Helper for straggler tests: parks bulk helper `0` inside a deterministic channel gate and
  /// returns its OS `ThreadId` plus the release sender.
  fn park_bulk_helper_zero(
    pool: &crate::bulk_pool::BulkPool,
  ) -> (std::thread::ThreadId, std::sync::mpsc::SyncSender<()>) {
    let (started_tx, started_rx) = std::sync::mpsc::sync_channel::<std::thread::ThreadId>(1);
    let (release_tx, release_rx) = std::sync::mpsc::sync_channel::<()>(1);
    crate::bulk_pool::install(Some(pool.end()));
    assert_eq!(
      crate::bulk_pool::try_dispatch(
        0,
        crate::bulk_pool::BulkJob::new(move |meter| {
          let _ = started_tx.send(std::thread::current().id());
          let _ = release_rx.recv();
          meter.record_items(0);
        }),
      ),
      Ok(())
    );
    crate::bulk_pool::install(None);
    let helper0_tid = started_rx
      .recv_timeout(std::time::Duration::from_secs(5))
      .expect("helper 0 entered channel gate");
    (helper0_tid, release_tx)
  }

  /// One progress-reporting test item carried through `ComputeScatter` straggler tests.
  type ProgressItem = (usize, Vec<u8>, std::sync::mpsc::SyncSender<usize>);
  /// Serial oracle digest list matching [`ProgressItem`].
  type HashOracle = Vec<(usize, [u8; 32])>;

  /// Helper for straggler tests: builds `count` uniform-weight work items with progress reporting
  /// and their independent serial BLAKE3 oracle.
  fn progress_hash_items(
    count: usize,
  ) -> (
    Vec<ProgressItem>,
    HashOracle,
    std::sync::mpsc::Receiver<usize>,
  ) {
    let (progress_tx, progress_rx) = std::sync::mpsc::sync_channel::<usize>(count);
    let items: Vec<ProgressItem> = (0..count)
      .map(|idx| {
        let byte = u8::try_from(idx % 251).unwrap_or(0);
        (idx, vec![byte; 512], progress_tx.clone())
      })
      .collect();
    let expected: HashOracle = items
      .iter()
      .map(|(idx, bytes, _)| (*idx, *blake3::hash(bytes).as_bytes()))
      .collect();
    (items, expected, progress_rx)
  }

  /// Stateless worker function for straggler tests: hashes the item, signals progress, and tags the
  /// executing OS `ThreadId`.
  fn hash_and_report_progress(
    (idx, bytes, progress): ProgressItem,
  ) -> (usize, [u8; 32], std::thread::ThreadId) {
    let digest = *blake3::hash(&bytes).as_bytes();
    let _ = progress.send(idx);
    (idx, digest, std::thread::current().id())
  }

  /// Credit-1 dynamic work-pulling straggler immunity (R2, R3, R8):
  /// Do: park bulk helper 0 behind a deterministic channel gate while launching a 64-chunk batch
  /// across 2 shards + 14 bulk helpers (16 total workers -> 64 fine-grained 1-item chunks).
  /// Expect: before releasing helper 0's gate, the fast workers + origin dynamically absorb 63 of
  /// 64 chunks (98.4% > 90%) while helper 0 only ever held 1 chunk; after releasing the gate, the
  /// final chunk completes, outputs match the serial oracle byte-for-byte, and helper 0 executed
  /// exactly 1 item.
  #[test]
  fn compute_scatter_credit_one_dynamic_pulling_isolates_blocked_straggler_helper() {
    let daemon = crate::daemon::audit_daemon_of(2);
    let mut pool = crate::bulk_pool::BulkPool::start(14, 2).expect("14-worker bulk pool starts");
    let (helper0_tid, release_tx) = park_bulk_helper_zero(&pool);

    let (items, expected, progress_rx) = progress_hash_items(64);
    let pool_end = pool.end();
    let (done_tx, done_rx) =
      std::sync::mpsc::sync_channel::<Vec<(usize, [u8; 32], std::thread::ThreadId)>>(1);

    crate::daemon::observe_first(&daemon, move |state| {
      crate::bulk_pool::install(Some(pool_end));
      let origin = state.shard;
      let shards = state.shards.clone();
      let quantum = state.config.step_quantum_ns();
      let task = slates_rt::futures::spawn(async move {
        let out = scatter_compute(
          origin,
          &shards,
          items,
          |(_, bytes, _)| u64::try_from(bytes.len()).unwrap_or(u64::MAX),
          hash_and_report_progress,
          quantum,
        )
        .await
        .expect("dynamic scatter completed");
        crate::bulk_pool::install(None);
        let _ = done_tx.send(out);
      })
      .expect("spawn straggler test");
      let _ = slates_rt::futures::detach(task);
    });

    // While helper 0 remains blocked on the channel gate, fast workers + origin must absorb 63/64
    // (> 90%) of the batch deterministically.
    for completed in 0..63 {
      progress_rx
        .recv_timeout(std::time::Duration::from_secs(15))
        .unwrap_or_else(|err| {
          panic!("fast workers stalled after {completed}/63 chunks with helper 0 blocked: {err:?}")
        });
    }
    assert!(
      progress_rx.try_recv().is_err(),
      "helper 0's single held chunk must not finish before its gate opens"
    );

    release_tx.send(()).expect("release helper 0 gate");
    progress_rx
      .recv_timeout(std::time::Duration::from_secs(5))
      .expect("helper 0's single held chunk finished after gate release");

    let out = done_rx
      .recv_timeout(std::time::Duration::from_secs(15))
      .expect("scatter returned reassembled results");
    let helper0_count = out.iter().filter(|(_, _, tid)| *tid == helper0_tid).count();
    assert_eq!(
      helper0_count, 1,
      "blocked helper 0 must only ever hold 1 chunk under Credit-1 pulling, ran {helper0_count}"
    );
    let hashes: Vec<(usize, [u8; 32])> = out
      .into_iter()
      .map(|(idx, digest, _)| (idx, digest))
      .collect();
    assert_eq!(hashes, expected);

    pool.stop();
    daemon.stop();
  }

  /// R9 / wakeup discipline: a small batch with `<= active_shards` items stays strictly on the
  /// spinning shards and NEVER wakes any parked `BulkPool` helper.
  #[test]
  fn compute_scatter_small_batch_stays_on_spinning_shards_without_waking_helpers() {
    let daemon = crate::daemon::audit_daemon_of(2);
    let mut pool = crate::bulk_pool::BulkPool::start(4, 2).expect("4-worker bulk pool starts");
    let pool_end = pool.end();
    let (done_tx, done_rx) = std::sync::mpsc::sync_channel::<()>(1);

    crate::daemon::observe_first(&daemon, move |state| {
      crate::bulk_pool::install(Some(pool_end));
      let origin = state.shard;
      let shards = state.shards.clone();
      let quantum = state.config.step_quantum_ns();
      let task = slates_rt::futures::spawn(async move {
        let items: Vec<(usize, Vec<u8>)> = (0..shards.len())
          .map(|idx| (idx, vec![u8::try_from(idx).unwrap_or(0); 256]))
          .collect();
        let expected: Vec<(usize, [u8; 32])> = items
          .iter()
          .map(|(idx, bytes)| (*idx, *blake3::hash(bytes).as_bytes()))
          .collect();
        let bulk_before = state::with_state(|s| {
          s.refusals
            .get(COMPUTE_SCATTER_BULK_CHUNKS)
            .copied()
            .unwrap_or(0)
        })
        .unwrap_or(0);
        let out = scatter_compute(
          origin,
          &shards,
          items,
          |(_, bytes)| u64::try_from(bytes.len()).unwrap_or(u64::MAX),
          |(idx, bytes)| (idx, *blake3::hash(&bytes).as_bytes()),
          quantum,
        )
        .await
        .expect("small batch scatter");
        let bulk_after = state::with_state(|s| {
          s.refusals
            .get(COMPUTE_SCATTER_BULK_CHUNKS)
            .copied()
            .unwrap_or(0)
        })
        .unwrap_or(0);
        assert_eq!(out, expected);
        assert_eq!(
          bulk_after, bulk_before,
          "small batch <= active_shards must not wake parked bulk helpers"
        );
        crate::bulk_pool::install(None);
        let _ = done_tx.send(());
      })
      .expect("spawn small-batch test");
      let _ = slates_rt::futures::detach(task);
    });

    done_rx
      .recv_timeout(std::time::Duration::from_secs(15))
      .expect("small-batch test completed");
    pool.stop();
    daemon.stop();
  }

  /// Pipelined `launch_remote` + `pump()` test:
  /// Do: park helper 0 behind a channel gate, call `ComputeScatter::launch_remote` with 64 items
  /// across 1 remote shard + 15 bulk helpers (16 remote targets -> 64 1-item chunks), and drive
  /// `scatter.pump()` BEFORE calling `scatter.finish()`.
  /// Expect: `pump()` dynamically refills fast remote workers until 63/64 chunks finish while
  /// helper 0 stays blocked on its single held chunk; releasing helper 0 and calling `finish()`
  /// produces exact serial-oracle output with helper 0 executing exactly 1 chunk.
  #[test]
  fn compute_scatter_launch_remote_pump_drains_dynamic_chunks_before_finish() {
    let daemon = crate::daemon::audit_daemon_of(2);
    let mut pool = crate::bulk_pool::BulkPool::start(15, 2).expect("15-worker bulk pool starts");
    let (helper0_tid, release_tx) = park_bulk_helper_zero(&pool);

    let (items, expected, progress_rx) = progress_hash_items(64);
    let (pumped_tx, pumped_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let (done_tx, done_rx) =
      std::sync::mpsc::sync_channel::<Vec<(usize, [u8; 32], std::thread::ThreadId)>>(1);
    let pool_end = pool.end();

    let finish_gate_tx = crate::daemon::observe_first(&daemon, move |state| {
      crate::bulk_pool::install(Some(pool_end));
      let origin = state.shard;
      let shards = state.shards.clone();
      let quantum = state.config.step_quantum_ns();
      let (finish_gate_tx, finish_gate_rx) = std::sync::mpsc::sync_channel::<()>(1);
      let task = slates_rt::futures::spawn(async move {
        let mut scatter = ComputeScatter::launch_remote(
          origin,
          &shards,
          items,
          |(_, bytes, _)| u64::try_from(bytes.len()).unwrap_or(u64::MAX),
          hash_and_report_progress,
          quantum,
        );
        // Pump non-blockingly while the test thread confirms 63/64 chunks complete before `finish()`.
        while finish_gate_rx.try_recv().is_err() {
          scatter.pump();
          slates_rt::futures::yield_now().await;
        }
        let _ = pumped_tx.send(());
        let out = scatter.finish().await.expect("remote scatter finished");
        crate::bulk_pool::install(None);
        let _ = done_tx.send(out);
      })
      .expect("spawn pump test");
      let _ = slates_rt::futures::detach(task);
      finish_gate_tx
    });

    for completed in 0..63 {
      progress_rx
        .recv_timeout(std::time::Duration::from_secs(15))
        .unwrap_or_else(|err| {
          panic!("pump() stalled after {completed}/63 chunks before finish(): {err:?}")
        });
    }
    assert!(
      progress_rx.try_recv().is_err(),
      "helper 0's single held chunk must not finish before release"
    );

    finish_gate_tx.send(()).expect("allow finish()");
    pumped_rx
      .recv_timeout(std::time::Duration::from_secs(5))
      .expect("task exited pump loop");
    release_tx.send(()).expect("release helper 0 gate");

    let out = done_rx
      .recv_timeout(std::time::Duration::from_secs(15))
      .expect("launch_remote finished");
    let helper0_count = out.iter().filter(|(_, _, tid)| *tid == helper0_tid).count();
    assert_eq!(helper0_count, 1, "helper 0 held exactly 1 chunk");
    let hashes: Vec<(usize, [u8; 32])> = out
      .into_iter()
      .map(|(idx, digest, _)| (idx, digest))
      .collect();
    assert_eq!(hashes, expected);

    pool.stop();
    daemon.stop();
  }

  /// Pipelined `launch_remote` + `pump_on_shard(state)` test (mirrors `resolve_deferred_loop`):
  /// Do: park helper 0 behind a channel gate, call `ComputeScatter::launch_remote` with 64 items
  /// across 1 remote shard + 15 bulk helpers, and pump exclusively via
  /// `state::with_state(|s| scatter.pump_on_shard(s))` inside an active `&mut ShardState` borrow
  /// BEFORE calling `scatter.finish()`.
  /// Expect: 63/64 chunks complete before `finish()`, `state::lost_steps().borrowed == 0` (no
  /// re-entrant TLS borrow), both `COMPUTE_SCATTER_REMOTE_CHUNKS` and `COMPUTE_SCATTER_BULK_CHUNKS`
  /// advance by >= 48 refilled chunks, and `finish()` returns exact serial-oracle output.
  #[test]
  fn compute_scatter_pump_on_shard_drains_inside_active_borrow_without_lost_steps() {
    let daemon = crate::daemon::audit_daemon_of(2);
    let mut pool = crate::bulk_pool::BulkPool::start(15, 2).expect("15-worker bulk pool starts");
    let (helper0_tid, release_tx) = park_bulk_helper_zero(&pool);

    let (items, expected, progress_rx) = progress_hash_items(64);
    let (pumped_tx, pumped_rx) = std::sync::mpsc::sync_channel::<(u64, u64, u64)>(1);
    let (done_tx, done_rx) =
      std::sync::mpsc::sync_channel::<Vec<(usize, [u8; 32], std::thread::ThreadId)>>(1);
    let pool_end = pool.end();

    let finish_gate_tx = crate::daemon::observe_first(&daemon, move |state| {
      crate::bulk_pool::install(Some(pool_end));
      let origin = state.shard;
      let shards = state.shards.clone();
      let quantum = state.config.step_quantum_ns();
      let (finish_gate_tx, finish_gate_rx) = std::sync::mpsc::sync_channel::<()>(1);
      let task = slates_rt::futures::spawn(async move {
        let lost_before = state::lost_steps().borrowed;
        let (remote_before, bulk_before) = state::with_state(|s| {
          (
            s.refusals
              .get(COMPUTE_SCATTER_REMOTE_CHUNKS)
              .copied()
              .unwrap_or(0),
            s.refusals
              .get(COMPUTE_SCATTER_BULK_CHUNKS)
              .copied()
              .unwrap_or(0),
          )
        })
        .unwrap_or((0, 0));
        let mut scatter = ComputeScatter::launch_remote(
          origin,
          &shards,
          items,
          |(_, bytes, _)| u64::try_from(bytes.len()).unwrap_or(u64::MAX),
          hash_and_report_progress,
          quantum,
        );
        while finish_gate_rx.try_recv().is_err() {
          let _ = state::with_state(|s| scatter.pump_on_shard(s));
          slates_rt::futures::yield_now().await;
        }
        let lost_delta = state::lost_steps().borrowed.saturating_sub(lost_before);
        let (remote_delta, bulk_delta) = state::with_state(|s| {
          (
            s.refusals
              .get(COMPUTE_SCATTER_REMOTE_CHUNKS)
              .copied()
              .unwrap_or(0)
              .saturating_sub(remote_before),
            s.refusals
              .get(COMPUTE_SCATTER_BULK_CHUNKS)
              .copied()
              .unwrap_or(0)
              .saturating_sub(bulk_before),
          )
        })
        .unwrap_or((0, 0));
        let _ = pumped_tx.send((lost_delta, remote_delta, bulk_delta));
        let out = scatter.finish().await.expect("remote scatter finished");
        crate::bulk_pool::install(None);
        let _ = done_tx.send(out);
      })
      .expect("spawn pump_on_shard test");
      let _ = slates_rt::futures::detach(task);
      finish_gate_tx
    });

    for completed in 0..63 {
      progress_rx
        .recv_timeout(std::time::Duration::from_secs(15))
        .unwrap_or_else(|err| {
          panic!("pump_on_shard() stalled after {completed}/63 chunks before finish(): {err:?}")
        });
    }
    finish_gate_tx.send(()).expect("allow finish()");
    let (lost_delta, remote_delta, bulk_delta) = pumped_rx
      .recv_timeout(std::time::Duration::from_secs(5))
      .expect("task exited pump_on_shard loop");
    assert_eq!(
      lost_delta, 0,
      "pump_on_shard must record counters directly on state without re-entrant TLS borrow"
    );
    assert!(
      remote_delta >= 64,
      "all 64 chunks must have been dispatched via seed + pump_on_shard: got {remote_delta}"
    );
    assert!(
      bulk_delta > 0,
      "bulk helper chunks must be counted during pump_on_shard: got {bulk_delta}"
    );
    release_tx.send(()).expect("release helper 0 gate");

    let out = done_rx
      .recv_timeout(std::time::Duration::from_secs(15))
      .expect("launch_remote finished");
    assert_eq!(
      out.iter().filter(|(_, _, tid)| *tid == helper0_tid).count(),
      1,
      "helper 0 held exactly 1 chunk"
    );
    let hashes: Vec<(usize, [u8; 32])> = out
      .into_iter()
      .map(|(idx, digest, _)| (idx, digest))
      .collect();
    assert_eq!(hashes, expected);

    pool.stop();
    daemon.stop();
  }
}

/// A guard moved into a task that owes a client its reply: dropped before the task's first poll, it answers the client
/// with `reply` instead (§4.9: a forwarded verb is waited for while the daemon lives, so a task lost before it ran left
/// its client waiting for ever). A shard refuses a spawn whose arena is full at admission, and then drops the task's
/// future unrun with only its own `tasks_refused` count to show for it; `registry::send_control` reports only that the
/// channel took the message. Found by fixtures' 1,000-client replica-kill rung (2026-11-07): the client node's control
/// shard counted `tasks_refused` 117, and 87 forwards handed to it never started, their clients stalled for good
/// (`fleet.forward.client.to_control` 85,750 against `control_started` 85,663, every later hop balanced).
///
/// `at` is the shard the task runs on and `home` the client's shard. Dropped on `at` unstarted, it delivers `reply`
/// at once when `at` is `home`, else sends it home on a task carrying its own guard, so a reply refused at the client's
/// shard is delivered there directly. Dropped anywhere else, its sender's refused send answers the client already, and
/// it does nothing. `reply` is one the client may retry under its own id (`Overloaded`): the verb never ran here.
pub(crate) struct AnswerUnstarted {
  home: u16,
  at: u16,
  client_index: u32,
  request: u64,
  reply: Option<slates_ipc::protocol::ReplyBody>,
}

impl AnswerUnstarted {
  /// A guard for a task on shard `at` owing client `client_index`'s `request` on shard `home`.
  pub(crate) fn new(
    home: u16,
    at: u16,
    client_index: u32,
    request: u64,
    reply: slates_ipc::protocol::ReplyBody,
  ) -> Self {
    Self {
      home,
      at,
      client_index,
      request,
      reply: Some(reply),
    }
  }

  /// The task started, and answers its client itself.
  pub(crate) fn started(&mut self) {
    self.reply = None;
  }
}

impl Drop for AnswerUnstarted {
  fn drop(&mut self) {
    // A send its sender saw refused: the sender answers the client on its own refusal path. A flag already gone (the
    // thread ending) reads as standing down.
    if DISCARDING_UNSENT.try_with(Cell::get).unwrap_or(true) {
      return;
    }
    let Some(reply) = self.reply.take() else {
      return;
    };
    if state::with_state(|s| s.shard) != Some(self.at) {
      return;
    }
    state::with_state_counted(|s| s.count(UNSTARTED_ANSWERED, 1));
    let (home, client_index, request) = (self.home, self.client_index, self.request);
    if home == self.at {
      // The completion is the executing owner's, or nobody's: the refusal is never recorded here.
      state::deliver(client_index, request, reply, true);
      return;
    }
    // This shard's arena refused the task the guard was in, and the guard drops inside the runtime's admission, where
    // no task can be spawned: the answer is carried home as any reply is ([`hand_reply_home`]), kept by the carrier
    // while the client's shard's channel is full, which needs neither.
    if hand_reply_home(home, move || {
      state::deliver(client_index, request, reply, true);
    })
    .is_err()
    {
      state::with_state_counted(|s| s.count(UNSTARTED_UNANSWERED, 1));
    }
  }
}

thread_local! {
  /// Set while [`send_owing`] drops a task its target's channel refused, so the task's [`AnswerUnstarted`] stands
  /// down: the sender answers that client itself (a client on the control shard forwarding through it would otherwise
  /// be answered twice).
  static DISCARDING_UNSENT: Cell<bool> = const { Cell::new(false) };
}

/// Sends `task`, which carries an [`AnswerUnstarted`], to `target`'s control channel: the channel's refusal is returned
/// for the sender to answer its client, and the task is dropped without its guard answering too. Once accepted, a task
/// dropped unrun (refused at admission) is answered by its guard.
pub(crate) fn send_owing(target: u16, task: SpawnRequest) -> Result<(), RtError> {
  match registry::send_control_or_return(target, Control::Spawn(Box::new(task))) {
    Ok(()) => Ok(()),
    Err(refused) => discarding_unsent(|| {
      drop(refused.message);
      Err(refused.error)
    }),
  }
}

/// Counter: a task owing a client its reply that was dropped before it ran (its spawn refused at admission, its shard
/// shutting down), its client answered instead ([`AnswerUnstarted`]).
pub(crate) const UNSTARTED_ANSWERED: &str = "xshard.unstarted_answered";
/// Counter: such a task whose answer could not be carried home either: the client's shard gone, or this shard's
/// carrier refusing to keep it ([`hand_reply_home`]).
pub(crate) const UNSTARTED_UNANSWERED: &str = "xshard.unstarted_unanswered";

/// The synchronous end of a reply carried home ([`send_reply_home`]): run on the client's shard by its task, or, when
/// that shard drops the task unrun (its arena full at admission), run there by the drop. Dropped anywhere else (the
/// client's shard gone, or the sending shard stopping while its carrier kept it; counted `xshard.reply_dropped`), it
/// does nothing.
struct RunUnstarted {
  at: u16,
  body: Option<Box<dyn FnOnce() + Send>>,
}

impl RunUnstarted {
  /// Runs the body now (the task started), once.
  fn run(&mut self) {
    if let Some(body) = self.body.take() {
      body();
    }
  }
}

impl Drop for RunUnstarted {
  fn drop(&mut self) {
    if DISCARDING_UNSENT.try_with(Cell::get).unwrap_or(true) || self.body.is_none() {
      return;
    }
    match state::try_with_state(|s| s.shard) {
      Ok(shard) if shard == self.at => {
        state::with_state_counted(|s| s.count(REPLY_RUN_UNSTARTED, 1));
        self.run();
      }
      // Its own shard, borrowed here (A-800): sent home again, to run once the borrow is let go. Before, the reply was
      // lost with nothing counted.
      Err(state::StateAccess::Borrowed) => {
        let Some(body) = self.body.take() else {
          return;
        };
        bump_reply_home(|counts| counts.resent_borrowed = counts.resent_borrowed.saturating_add(1));
        if carry(
          self.at,
          Control::Spawn(Box::new(boxed_reply_task(self.at, body))),
        )
        .is_err()
        {
          bump_reply_home(|counts| counts.orphaned = counts.orphaned.saturating_add(1));
        }
      }
      // Another shard's thread, a thread with no state, or a fenced shard: no shard can run it here.
      _ => bump_reply_home(|counts| counts.orphaned = counts.orphaned.saturating_add(1)),
    }
  }
}

/// Adds to this thread's [`ReplyHome`] counts.
fn bump_reply_home(change: impl FnOnce(&mut ReplyHome)) {
  REPLY_HOME.with(|cell| {
    let mut counts = cell.get();
    change(&mut counts);
    cell.set(counts);
  });
}

/// Carries a reply home to `origin`, the client's shard, as [`send_back`] carries a result: `body` is the reply's
/// synchronous end there (writing it into the client's ring, with what goes with it). It runs on `origin` whether its
/// arena admits the task or refuses it at admission, so a reply that reached the client's shard is never lost to a full
/// arena there. The sibling of [`AnswerUnstarted`] the supervisor ordered fixed with it (2026-11-07). A reply that
/// could not be carried (its client's shard gone) is counted `xshard.reply_dropped`.
pub fn send_reply_home(origin: u16, body: impl FnOnce() + Send + 'static) {
  bump_reply_home(|counts| counts.handed = counts.handed.saturating_add(1));
  send_back(origin, reply_task(origin, body));
}

/// The task that runs `body`, a reply's synchronous end, on `origin`, or runs it there as it is dropped unrun
/// ([`RunUnstarted`]).
fn reply_task(origin: u16, body: impl FnOnce() + Send + 'static) -> SpawnRequest {
  boxed_reply_task(origin, Box::new(body))
}

/// [`reply_task`] of a body already boxed (a resend, [`RunUnstarted`]'s drop).
fn boxed_reply_task(origin: u16, body: Box<dyn FnOnce() + Send>) -> SpawnRequest {
  let mut guard = RunUnstarted {
    at: origin,
    body: Some(body),
  };
  SpawnRequest::new(
    Box::pin(async move {
      bump_reply_home(|counts| counts.ran = counts.ran.saturating_add(1));
      guard.run();
    }),
    None,
  )
}

/// Format: the status counters of [`ReplyHome`] (A-800): replies handed home, run there, resent because their shard's
/// state was borrowed at their drop, and orphaned (dropped where no shard could run them).
pub(crate) const REPLY_HOME_HANDED: &str = "xshard.reply_home_handed";
/// See [`REPLY_HOME_HANDED`].
pub(crate) const REPLY_HOME_RAN: &str = "xshard.reply_home_ran";
/// See [`REPLY_HOME_HANDED`].
pub(crate) const REPLY_RESENT_BORROWED: &str = "xshard.reply_resent_borrowed";
/// See [`REPLY_HOME_HANDED`].
pub(crate) const REPLY_ORPHANED: &str = "xshard.reply_orphaned";

std::thread_local! {
  /// The replies carried home on this shard thread, by what became of them (A-800, [`reply_home_counts`]). Per thread,
  /// so each shard reports its own, and never through the shard's state, which the sites that count here cannot borrow.
  static REPLY_HOME: Cell<ReplyHome> = const { Cell::new(ReplyHome { handed: 0, ran: 0, resent_borrowed: 0, orphaned: 0 }) };
}

/// The replies carried home on this shard thread, by what became of them (A-800): the counts the lost-reply hunt
/// compares, so a reply that never ran is placed between the hand-off on the sending shard and the run on the client's.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReplyHome {
  /// Handed to the client's shard (sent at once or kept for room), counted on the sending shard.
  pub handed: u64,
  /// Run by their task on the client's shard.
  pub ran: u64,
  /// Dropped unrun on the client's shard while its state was borrowed, and resent home.
  pub resent_borrowed: u64,
  /// Dropped unrun where no shard could run them (another shard's thread, no state, a fenced shard): lost, counted.
  pub orphaned: u64,
}

/// [`ReplyHome`] on this shard thread so far.
pub fn reply_home_counts() -> ReplyHome {
  REPLY_HOME.with(Cell::get)
}

/// Counter: a reply carried home whose task the client's shard refused at admission, run there by its drop instead
/// ([`send_reply_home`]).
pub(crate) const REPLY_RUN_UNSTARTED: &str = "xshard.reply_run_unstarted";

/// [`send_reply_home`] for a caller that holds its shard's state, or a guard dropped inside the runtime's admission
/// ([`AnswerUnstarted`]): carried the same way ([`carry`]), with the refusal (the client's shard gone, or the carrier
/// refusing to keep it) returned for the caller to count, the reply dropped and its guard standing down. Until
/// 2026-11-09 `body` was handed to `target`'s channel once, so a reply that met a full channel was lost (CLAUDE.md §2
/// items 8 and 9); until 2026-11-18 one that met a full channel waited in a task spawned here, which a full arena, or
/// the admission a guard drops in, refused.
pub(crate) fn hand_reply_home(
  target: u16,
  body: impl FnOnce() + Send + 'static,
) -> Result<(), RtError> {
  carry(target, Control::Spawn(Box::new(reply_task(target, body))))
}

/// Runs `drop_or_hand`, during which a reply guard dropped stands down ([`DISCARDING_UNSENT`]): the caller reports
/// the refusal.
fn discarding_unsent<T>(drop_or_hand: impl FnOnce() -> T) -> T {
  // The flag as it was, restored after: a stand-down inside another keeps the outer one standing down.
  // Through `try_with`: in the thread's local storage teardown the flag is gone with the guards that read it
  // (`AnswerUnstarted`, `RunUnstarted`, which then stand down as discarding).
  let before = DISCARDING_UNSENT
    .try_with(|discarding| discarding.replace(true))
    .unwrap_or(true);
  let result = drop_or_hand();
  let _ = DISCARDING_UNSENT.try_with(|discarding| discarding.set(before));
  result
}
