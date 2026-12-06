//! A-783's harvest period (`ShardContext::harvest_period_ns`) and `needs_harvest()` guards:
//! - Compute-only shards with zero socket interests execute zero `driver.wait(Some(0))` polls across
//!   paced asks, idle spins, and idle slices.
//! - Shards with active socket interests harvest no sooner than the calculus-derived Pareto optimum
//!   `P = max(o, c, min(L, isqrt(c * L)))`, measured from the *end* of the last harvest so consecutive
//!   asks within `< P` never trigger back-to-back polls.
//! - Skipping `harvest_io` when `interests.is_empty()` preserves A-798 wake safety: kicks remain armed
//!   on the driver and wake `park()` immediately with zero lost wakeups.

// Test harness code: an unwrap here is a failed test, which is what it should be.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::futures;
use crate::registry;
use crate::runtime::{LocalRuntime, Runtime, RuntimeConfig};
use crate::shard::{Counters, TaskId};
use crate::tcp::{Ipv4Addr, SocketAddrV4, TcpListener};

/// One-shard configuration with the given step budget and idle spin window.
fn config(step_budget_ns: u64, spin_ns: u64) -> RuntimeConfig {
  RuntimeConfig {
    shards: 1,
    tasks_per_shard: 16,
    timers_per_shard: 16,
    ring_entries: 16,
    step_budget_ns,
    timer_tick_ns: 100_000,
    batch: 8,
    pin: false,
    cores: Vec::new(),
    page_bytes: 4096,
    spin_ns,
    wake_tracking: None,
  }
}

/// A one-shard local runtime for a test's own task.
fn runtime() -> LocalRuntime {
  LocalRuntime::new(&config(1_000_000, 0)).unwrap()
}

/// Current shard's counters.
fn current_counters() -> Counters {
  registry::with_current(|ctx| ctx.counters()).unwrap()
}

/// Spawns a listener task that registers a live read interest on this shard and yields once so the
/// interest is installed before returning its task handle for teardown.
async fn arm_listener_interest() -> TaskId {
  let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0), 1).unwrap();
  let accept = futures::spawn(async move {
    let _ = listener.accept().await;
  })
  .unwrap();
  futures::yield_now().await;
  accept
}

/// Cancels and detaches the helper listener task cleanly so no descriptor interest lingers.
async fn disarm_listener_interest(accept: TaskId) {
  let _ = futures::cancel(accept);
  let _ = futures::detach(accept);
  futures::yield_now().await;
}

/// Independent reference calculation of the Pareto-optimal harvest period `max(o, c, min(L, isqrt(c * L)))`.
fn expected_period_ns(cost_ns: u64, overrun_ns: u64, ceiling_ns: u64) -> u64 {
  let optimal = u64::try_from((u128::from(cost_ns) * u128::from(ceiling_ns)).isqrt())
    .unwrap()
    .min(ceiling_ns);
  overrun_ns.max(cost_ns).max(optimal)
}

/// Waits until `done()` holds or `deadline` expires, yielding between checks.
fn wait_until(deadline: Duration, done: impl Fn() -> bool) -> bool {
  let started = Instant::now();
  while started.elapsed() < deadline {
    if done() {
      return true;
    }
    std::thread::yield_now();
  }
  done()
}

/// Shape: the scheduler overrun the loaded-host test holds: a loaded host's, far past what a harvest costs here.
const HELD_OVERRUN_NS: u64 = 200_000;
/// Shape: how many held overruns the loaded-host test asks through: enough that a harvest every ask would be many times
/// the harvests its period allows.
const OVERRUNS_ASKED: u64 = 20;

/// Main 01a20182's sample of 2026-11-25 (the encoding behind git/git's push spent 39 % of its time in the `kevent` of
/// every ask's harvest). Do: on a shard holding a live socket interest, hold its scheduler overrun at
/// [`HELD_OVERRUN_NS`] and ask whether anyone waits as fast as a loop can for [`OVERRUNS_ASKED`] overruns, keeping
/// the least harvest period met. Expect: no one waiting; at least one harvest ran (non-vacuity); the asks many more
/// than the harvests; and the harvests no more than the time asked over the least period, plus one.
#[test]
#[cfg_attr(miri, ignore)] // a shard's runtime polls the OS driver (kqueue, epoll), which Miri cannot call
fn a_loaded_shards_asks_harvest_io_once_its_overrun() {
  let runtime = runtime();
  let (sent, got) = std::sync::mpsc::channel();
  runtime
    .spawn(async move {
      let accept = arm_listener_interest().await;
      registry::with_current(|ctx| ctx.hold_scheduler_overrun_ns(HELD_OVERRUN_NS)).unwrap();
      let before = current_counters();
      let began = futures::now_ns();
      let mut least = u64::MAX;
      let mut seen = false;
      while futures::now_ns().saturating_sub(began) < OVERRUNS_ASKED * HELD_OVERRUN_NS {
        least = least.min(futures::harvest_period_ns().unwrap());
        seen |= futures::others_waiting();
      }
      let elapsed = futures::now_ns().saturating_sub(began);
      let after = current_counters();
      disarm_listener_interest(accept).await;
      let _ = sent.send((
        seen,
        after.waiting_asked - before.waiting_asked,
        after.paced_harvests - before.paced_harvests,
        elapsed,
        least,
      ));
    })
    .unwrap();
  runtime.run_until_idle();
  let (seen, asks, harvests, elapsed, least) = got.recv().unwrap();
  assert!(!seen, "no one waited on a shard alone");
  assert!(
    harvests > 0,
    "non-vacuity: active socket interest must harvest at least once"
  );
  assert!(
    harvests <= elapsed / HELD_OVERRUN_NS + 1,
    "{harvests} harvests of {asks} asks over {elapsed} ns at an overrun of {HELD_OVERRUN_NS} ns"
  );
  assert!(asks > harvests, "{asks} asks, {harvests} harvests");
  assert!(
    least >= HELD_OVERRUN_NS && harvests <= elapsed / least + 1,
    "the period held to the overrun: {least} ns"
  );
}

/// Shape: how many asks the quiet-host test makes.
const QUIET_ASKS: u64 = 64;

/// A-783 (quiet end with an active socket interest): Do: hold overrun at zero, arm a live listener
/// interest, and ask [`QUIET_ASKS`] times spaced one `harvest_period_ns()` after each previous ask
/// returned. Expect: every ask harvests, and the derived period matches `isqrt(c * L)` clamped to `L`.
#[test]
#[cfg_attr(miri, ignore)] // a shard's runtime polls the OS driver (kqueue, epoll), which Miri cannot call
fn a_quiet_shards_asks_a_harvests_cost_apart_each_harvest() {
  let runtime = runtime();
  let (sent, got) = std::sync::mpsc::channel();
  runtime
    .spawn(async move {
      let accept = arm_listener_interest().await;
      registry::with_current(|ctx| ctx.hold_scheduler_overrun_ns(0)).unwrap();
      let before = current_counters();
      let mut returned = futures::now_ns();
      let mut observed = (0u64, 0u64, 0u64);
      for _ in 0..QUIET_ASKS {
        let period = futures::harvest_period_ns().unwrap();
        while futures::now_ns().saturating_sub(returned) < period {
          std::hint::spin_loop();
        }
        let _ = futures::others_waiting();
        returned = futures::now_ns();
        observed = registry::with_current(|ctx| {
          (
            ctx.harvest_cost_estimate_ns(),
            ctx.step_ceiling_ns(),
            ctx.harvest_period_ns(),
          )
        })
        .unwrap();
      }
      let after = current_counters();
      disarm_listener_interest(accept).await;
      let _ = sent.send((
        after.waiting_asked - before.waiting_asked,
        after.paced_harvests - before.paced_harvests,
        after.io_harvests - before.io_harvests,
        observed,
      ));
    })
    .unwrap();
  runtime.run_until_idle();
  let (asks, harvests, io_harvests, (cost, ceiling, period)) = got.recv().unwrap();
  assert_eq!((asks, harvests), (QUIET_ASKS, QUIET_ASKS));
  assert!(io_harvests >= QUIET_ASKS, "io_harvests={io_harvests}");
  assert_eq!(
    period,
    expected_period_ns(cost, 0, ceiling),
    "period={period} must equal Pareto optimum isqrt({cost} * {ceiling})"
  );
}

/// Shape: compute-only asks issued while no socket interest is registered.
const COMPUTE_ASKS: u64 = 128;
/// Shape: bounded idle-work slices run on the compute-only shard.
const IDLE_WORK_SLICES: u64 = 16;
/// Shape: short idle spin window for the compute-only zero-harvest test (1 ms).
const COMPUTE_SPIN_NS: u64 = 1_000_000;
/// Shape: generous hang-guard timeout for cross-thread synchronization in tests.
const TEST_BACKSTOP: Duration = Duration::from_secs(5);

/// Non-vacuity proof for `ShardContext::needs_harvest()`: Do: on a compute-only shard with zero
/// socket interests, execute paced `others_waiting()` asks, an idle spin (`note_activity`), and
/// bounded idle work slices. Expect: **zero** `driver.wait(Some(0))` calls (`io_harvests == 0`,
/// `paced_harvests == 0`) while non-vacuity counters prove all three guarded paths ran and skipped.
#[test]
#[cfg_attr(miri, ignore)] // a shard's runtime polls the OS driver (kqueue, epoll), which Miri cannot call
fn a_compute_only_shard_without_interests_runs_zero_io_harvests() {
  static SLICES: AtomicU64 = AtomicU64::new(0);
  SLICES.store(0, Ordering::Release);

  let rt = Runtime::start(&config(1_000_000, COMPUTE_SPIN_NS)).unwrap();
  let shard = rt.shard_ids()[0];
  let (done_tx, done_rx) = std::sync::mpsc::channel();
  rt.spawn_on(shard, async move {
    registry::with_current(|ctx| {
      ctx.hold_scheduler_overrun_ns(0);
      ctx
        .set_idle_work(Box::new(|| {
          let prev = SLICES.load(Ordering::Acquire);
          if prev >= IDLE_WORK_SLICES {
            return false;
          }
          SLICES.store(prev + 1, Ordering::Release);
          true
        }))
        .unwrap();
    })
    .unwrap();
    for _ in 0..COMPUTE_ASKS {
      let _ = futures::others_waiting();
    }
    registry::with_current(|ctx| ctx.note_activity()).unwrap();
    let _ = done_tx.send(());
  })
  .unwrap();
  done_rx.recv_timeout(TEST_BACKSTOP).unwrap();

  let finished = wait_until(TEST_BACKSTOP, || {
    SLICES.load(Ordering::Acquire) >= IDLE_WORK_SLICES
  });
  assert!(finished, "idle work slices completed");

  let (cnt_tx, cnt_rx) = std::sync::mpsc::channel();
  rt.spawn_on(shard, async move {
    let _ = cnt_tx.send(current_counters());
  })
  .unwrap();
  let counters = cnt_rx.recv_timeout(TEST_BACKSTOP).unwrap();
  let _ = rt.shutdown();

  assert_eq!(
    counters.io_harvests, 0,
    "compute-only shard with zero interests must run 0 driver.wait(Some(0)) polls: {counters:?}"
  );
  assert_eq!(
    counters.paced_harvests, 0,
    "compute-only shard must run 0 paced harvests: {counters:?}"
  );
  assert!(
    counters.waiting_asked >= COMPUTE_ASKS,
    "non-vacuity: paced asks ran ({})",
    counters.waiting_asked
  );
  assert!(
    counters.harvests_skipped >= COMPUTE_ASKS,
    "non-vacuity: needs_harvest() guard fired ({})",
    counters.harvests_skipped
  );
  assert!(
    counters.spin_misses >= 1,
    "non-vacuity: idle spin ran without interests ({})",
    counters.spin_misses
  );
}

/// Shape: ceiling (10 ms) used to verify the Pareto optimum `isqrt(c * L)` cleanly exceeds `c`.
const PARETO_CEILING_NS: u64 = 10_000_000;
/// Shape: cap on rapid back-to-back asks inside one harvest period.
const RAPID_ASK_CAP: u64 = 64;
/// Shape: trials for the tight `P == c` post-wait timestamp check so a single OS preemption never flakes.
const STAMP_TRIALS: usize = 8;

/// Verifies that `period` equals the Pareto optimum `isqrt(cost * ceiling)` and lies strictly
/// between `cost` and `ceiling` whenever `cost < ceiling`.
fn assert_pareto_period(cost: u64, ceiling: u64, period: u64) {
  assert!(cost > 0, "first harvest measured nonzero cost: {cost}");
  assert_eq!(
    period,
    expected_period_ns(cost, 0, ceiling),
    "period={period} against cost={cost}, ceiling={ceiling}"
  );
  if cost < ceiling {
    assert!(
      period > cost && period <= ceiling,
      "Pareto period {period} must strictly exceed raw cost {cost} and not exceed ceiling {ceiling}"
    );
  }
}

/// Post-wait timestamp & Pareto period proof. Do: on a shard with an active socket interest and
/// `L = 10 ms`, harvest once to measure `c` and then issue rapid `others_waiting()` calls within
/// `< P / 2`. Expect: `P == isqrt(c * L)` (`P > c`, `P <= L`) and rapid asks within `< P` execute
/// zero additional `driver.wait(Some(0))` polls.
#[test]
#[cfg_attr(miri, ignore)] // a shard's runtime polls the OS driver (kqueue, epoll), which Miri cannot call
fn harvest_io_stamps_post_wait_so_rapid_asks_within_period_never_poll_back_to_back() {
  let rt = runtime();
  let (tx, rx) = std::sync::mpsc::channel();
  rt.spawn(async move {
    let accept = arm_listener_interest().await;
    registry::with_current(|ctx| {
      ctx.hold_scheduler_overrun_ns(0);
      ctx.set_step_ceiling_ns(PARETO_CEILING_NS);
    })
    .unwrap();
    let before = current_counters();
    let _ = futures::others_waiting();
    let returned = futures::now_ns();
    let (cost, period) =
      registry::with_current(|ctx| (ctx.harvest_cost_estimate_ns(), ctx.harvest_period_ns()))
        .unwrap();
    let mut rapid = 0u64;
    while rapid < RAPID_ASK_CAP && futures::now_ns().saturating_sub(returned) < period / 2 {
      let _ = futures::others_waiting();
      rapid += 1;
    }
    let after = current_counters();
    disarm_listener_interest(accept).await;
    let _ = tx.send((
      cost,
      period,
      rapid,
      after.paced_harvests - before.paced_harvests,
      after.io_harvests - before.io_harvests,
    ));
  })
  .unwrap();
  rt.run_until_idle();
  let (cost, period, rapid, paced_harvests, io_harvests) = rx.recv().unwrap();
  assert_pareto_period(cost, PARETO_CEILING_NS, period);
  assert!(rapid > 0, "non-vacuity: issued rapid asks within < P / 2");
  assert_eq!(
    (paced_harvests, io_harvests),
    (1, 1),
    "rapid asks within < P must not trigger back-to-back harvests"
  );
}

/// Direct pre-wait vs post-wait stamp proof: with `step_budget_ns = 1`, `L = quantum_ns = 1` forces
/// `P == c`. Stamping `harvested_at_ns` before `driver.wait(Some(0))` let the wait's own duration
/// satisfy `now - before >= c`, polling back-to-back on the immediate follow-up ask. Post-wait
/// stamping measures from the wait's return (`now - after < c`), so the immediate follow-up ask
/// executes zero extra polls.
#[test]
#[cfg_attr(miri, ignore)] // a shard's runtime polls the OS driver (kqueue, epoll), which Miri cannot call
fn harvest_io_post_wait_stamp_prevents_back_to_back_polls_when_period_equals_cost() {
  let tight = LocalRuntime::new(&config(1, 0)).unwrap();
  let (tx, rx) = std::sync::mpsc::channel();
  tight
    .spawn(async move {
      let accept = arm_listener_interest().await;
      registry::with_current(|ctx| ctx.hold_scheduler_overrun_ns(0)).unwrap();
      let mut clean_trials = 0usize;
      let mut extra_polls = 0u64;
      for _ in 0..STAMP_TRIALS {
        let wait_period = futures::harvest_period_ns().unwrap();
        let start = futures::now_ns();
        while futures::now_ns().saturating_sub(start) < wait_period {
          std::hint::spin_loop();
        }
        let _ = futures::others_waiting();
        let after_first = futures::now_ns();
        let period = futures::harvest_period_ns().unwrap();
        let h1 = current_counters().io_harvests;
        let _ = futures::others_waiting();
        let gap = futures::now_ns().saturating_sub(after_first);
        let h2 = current_counters().io_harvests;
        if period > 0 && gap < period {
          clean_trials += 1;
          extra_polls += h2.saturating_sub(h1);
        }
      }
      disarm_listener_interest(accept).await;
      let _ = tx.send((clean_trials, extra_polls));
    })
    .unwrap();
  tight.run_until_idle();
  let (clean_trials, extra_polls) = rx.recv().unwrap();
  assert!(
    clean_trials > 0,
    "non-vacuity: at least one trial completed the second ask within < P"
  );
  assert_eq!(
    extra_polls, 0,
    "post-wait timestamp must prevent back-to-back polls when consecutive asks are spaced < P"
  );
}

/// Shape: idle spin window for the A-798 empty-interests wake test (50 ms).
const WAKE_SPIN_NS: u64 = 50_000_000;

/// A-798 wake safety when `interests.is_empty()`. Do: on a 1-shard runtime with zero socket
/// interests and an open idle spin window, let a poller inject a published message + concurrent
/// `entry.kick.kick()` right after its own look and hold the turn past the spin window end so the
/// shard exits `spin_for_work` into `park()`. Expect: zero `io_harvests` ran during the spin,
/// `harvests_skipped > 0` (non-vacuity), and the armed driver kick wakes `park()` immediately so the
/// published message is served with zero lost wakeups.
#[test]
#[cfg_attr(miri, ignore)] // a shard's runtime polls the OS driver (kqueue, epoll), which Miri cannot call
fn a_kick_while_interests_are_empty_still_wakes_park_without_lost_wakeups() {
  static RUNG: AtomicBool = AtomicBool::new(false);
  static ASKED: AtomicU64 = AtomicU64::new(0);
  static INJECT_AT: AtomicU64 = AtomicU64::new(0);
  static INJECTED: AtomicBool = AtomicBool::new(false);
  static SERVED: AtomicU64 = AtomicU64::new(0);
  static WINDOW_END_NS: AtomicU64 = AtomicU64::new(u64::MAX);

  fn poll_ring() -> bool {
    let n = ASKED.fetch_add(1, Ordering::AcqRel) + 1;
    let rung = RUNG.swap(false, Ordering::AcqRel);
    if n == INJECT_AT.load(Ordering::Acquire) {
      let shard = registry::current_shard().unwrap();
      std::thread::spawn(move || {
        RUNG.store(true, Ordering::Release);
        registry::with_entry(shard, |entry| entry.kick.kick()).unwrap();
      })
      .join()
      .unwrap();
      INJECTED.store(true, Ordering::Release);
      let held = Instant::now();
      while slates_machine::clock::monotonic_ns() <= WINDOW_END_NS.load(Ordering::Acquire)
        && held.elapsed() < TEST_BACKSTOP
      {
        std::hint::spin_loop();
      }
    }
    rung
  }

  RUNG.store(false, Ordering::Release);
  ASKED.store(0, Ordering::Release);
  INJECT_AT.store(0, Ordering::Release);
  INJECTED.store(false, Ordering::Release);
  SERVED.store(0, Ordering::Release);
  WINDOW_END_NS.store(u64::MAX, Ordering::Release);

  let rt = Runtime::start(&config(1_000_000, WAKE_SPIN_NS)).unwrap();
  let shard = rt.shard_ids()[0];
  rt.spawn_on(shard, async {
    if let Some(task) = futures::current_task() {
      registry::with_current(|ctx| ctx.register_poller(task, Box::new(poll_ring)))
        .unwrap()
        .unwrap();
    }
    loop {
      SERVED.fetch_add(1, Ordering::AcqRel);
      futures::idle().await;
    }
  })
  .unwrap();
  assert!(
    wait_until(TEST_BACKSTOP, || SERVED.load(Ordering::Acquire) >= 1),
    "serving task ran and went idle"
  );

  rt.spawn_on(shard, async {
    registry::with_current(|ctx| {
      ctx.note_activity();
      WINDOW_END_NS.store(
        slates_machine::clock::monotonic_ns().saturating_add(ctx.idle_window_ns()),
        Ordering::Release,
      );
    });
    INJECT_AT.store(ASKED.load(Ordering::Acquire) + 3, Ordering::Release);
  })
  .unwrap();

  assert!(
    wait_until(TEST_BACKSTOP, || INJECTED.load(Ordering::Acquire)),
    "poller injected message + kick inside idle spin"
  );
  let served = wait_until(TEST_BACKSTOP, || SERVED.load(Ordering::Acquire) >= 2);
  let counters = rt.shutdown().unwrap();
  let c = counters[0];
  assert!(
    served,
    "kick while interests were empty must wake park() without lost wakeup: {c:?}"
  );
  assert_eq!(
    c.io_harvests, 0,
    "spin with zero interests must execute 0 driver.wait(Some(0)) polls: {c:?}"
  );
  assert!(
    c.harvests_skipped > 0,
    "non-vacuity: needs_harvest() guard fired during spin: {c:?}"
  );
}
