//! The owner's spin-before-park decision ([`Gaps`], [`Wake`]) held to its module docs' rule, rent or buy: spin, at most
//! a park's wake, only where the next ask is predicted within it (main's ruling of 2026-11-25 on the 57k split at
//! 7a9cb385e). The decision is pure, so it is held here over fixed histories; `tests/owner.rs` holds the owner itself to
//! it where the machine's timing allows (reads 20 ms apart park at once).

use super::{Gaps, Wake};

/// Shape: an asker's gap back to back, as a shard's task asks again after taking an answer: 20 us.
const BACK_TO_BACK_NS: u64 = 20_000;
/// Shape: the gap and the wake main's 57k split measured at 7a9cb385e: asks 12.7 ms apart, a park's wake 1.36 ms.
const SPLIT_GAP_NS: u64 = 12_700_000;
/// Shape: that split's wake.
const SPLIT_WAKE_NS: u64 = 1_360_000;
/// Shape: the profile's idle wake the daemon seeds with (`slates profile --quick` on the MacBook at load 27).
const PROFILE_WAKE_NS: u64 = 9_385;
/// Shape: the gaps a test learns before it judges, past the smoothing's settling (gain 1/8).
const SETTLED: usize = 64;

/// `gap_ns` learned `count` times.
fn gaps_of(gap_ns: u64, count: usize) -> Gaps {
  let mut gaps = Gaps::default();
  for _ in 0..count {
    gaps.learn(gap_ns);
  }
  gaps
}

/// Do: decide with no gap learned yet. Expect: park at once, however long the wake: a spin needs a prediction.
#[test]
fn nothing_learned_parks_at_once() {
  assert_eq!(Gaps::default().window(&Wake::seeded(SPLIT_WAKE_NS)), 0);
}

/// Do: learn back-to-back gaps, against a wake longer than them (the split's). Expect: spin, for the wake's length, at
/// most: a park would cost more than the gap.
#[test]
fn a_gap_predicted_within_the_wake_is_spun_for_at_most_the_wake() {
  let gaps = gaps_of(BACK_TO_BACK_NS, SETTLED);
  assert_eq!(gaps.window(&Wake::seeded(SPLIT_WAKE_NS)), SPLIT_WAKE_NS);
}

/// Do: learn the split's gaps against its wake. Expect: park at once, no spin. Red before: the spin was the predicted gap
/// capped (at the wake here), so every wait spun 1.36 ms and missed.
#[test]
fn a_gap_predicted_past_the_wake_parks_at_once() {
  let gaps = gaps_of(SPLIT_GAP_NS, SETTLED);
  assert_eq!(gaps.window(&Wake::seeded(SPLIT_WAKE_NS)), 0);
}

/// Do: learn back-to-back gaps against the profile's idle wake, shorter than them. Expect: park at once: a park costs
/// less than the gap, so a spin would only burn the owner's core.
#[test]
fn a_wake_cheaper_than_the_gap_parks_at_once() {
  let gaps = gaps_of(BACK_TO_BACK_NS, SETTLED);
  assert_eq!(gaps.window(&Wake::seeded(PROFILE_WAKE_NS)), 0);
}

/// Do: seed the wake at the profile's, then learn the split's wake [`SETTLED`] times, as its parks teach it. Expect: the
/// learned wake within an eighth of the split's (the seed displaced), so back-to-back gaps are then spun through.
#[test]
fn the_wake_learned_from_parks_displaces_the_seed() {
  let mut wake = Wake::seeded(PROFILE_WAKE_NS);
  for _ in 0..SETTLED {
    wake.learn(SPLIT_WAKE_NS);
  }
  assert!(
    wake.mean_ns.abs_diff(SPLIT_WAKE_NS) <= SPLIT_WAKE_NS / 8,
    "learned {} ns, the split's {SPLIT_WAKE_NS} ns",
    wake.mean_ns
  );
  assert!(gaps_of(BACK_TO_BACK_NS, SETTLED).window(&wake) > 0);
}

/// Do: learn one idle gap of the split's length, then back-to-back gaps, against the split's wake. Expect: parked while
/// the idle gap weighs on the prediction, then spun again within [`SETTLED`] gaps of the burst: an idle moment never
/// keeps a burst parked for good.
#[test]
fn a_burst_after_an_idle_gap_is_spun_through_again() {
  let mut gaps = gaps_of(SPLIT_GAP_NS, 1);
  let wake = Wake::seeded(SPLIT_WAKE_NS);
  assert_eq!(gaps.window(&wake), 0, "parked right after the idle gap");
  let spun_again = (1..=SETTLED).find(|_| {
    gaps.learn(BACK_TO_BACK_NS);
    gaps.window(&wake) > 0
  });
  assert!(spun_again.is_some(), "spun again within {SETTLED} gaps");
}

#[cfg(unix)]
mod reply_pool {
  use std::future::Future;
  use std::path::{Path, PathBuf};
  use std::pin::pin;
  use std::task::{Context, Poll};

  use slates_land::store_root::{StoreGrant, StoreRoot};
  use slates_rt::runtime::{LocalRuntime, RuntimeConfig};

  use super::super::{OwnerError, StoreOwner, reply_pool_hits, reply_pool_len, take_read_waits};
  use crate::log::{Header, SectionKind, Tool};
  use crate::store::Sizing;

  /// Scratch directory beside the test binary, removed on drop (never `/tmp`, R1).
  struct ScratchDir(PathBuf);

  impl ScratchDir {
    #[allow(clippy::disallowed_methods)] // test code: scratch store directory beside test binary
    fn new(name: &str) -> Self {
      static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
      let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
      let dir = std::env::current_exe()
        .unwrap()
        .parent()
        .unwrap()
        .join(format!("owner-pool-{name}-{}-{seq}", std::process::id()));
      let _ = std::fs::remove_dir_all(&dir);
      std::fs::create_dir_all(&dir).unwrap();
      Self(dir.canonicalize().unwrap())
    }

    fn path(&self) -> &Path {
      &self.0
    }
  }

  impl Drop for ScratchDir {
    #[allow(clippy::disallowed_methods)] // test code: clean up scratch store directory
    fn drop(&mut self) {
      let _ = std::fs::remove_dir_all(&self.0);
    }
  }

  fn start_owner(dir: &Path, waiting: usize) -> StoreOwner {
    let grant = StoreGrant {
      repository: 1,
      target: StoreRoot::identify(dir).unwrap(),
      issued_ns: 0,
    };
    let sizing = Sizing {
      memory: 512 << 10,
      disk: 1 << 30,
      extent_bytes: 64 << 10,
      fanout: 8,
    };
    StoreOwner::start(StoreRoot::open(dir, &grant).unwrap(), sizing, (waiting, 0)).unwrap()
  }

  fn one_shard_runtime() -> LocalRuntime {
    LocalRuntime::new(&RuntimeConfig {
      shards: 1,
      tasks_per_shard: 8,
      timers_per_shard: 8,
      ring_entries: 64,
      step_budget_ns: 1_000_000,
      timer_tick_ns: 100_000,
      batch: 8,
      pin: false,
      cores: Vec::new(),
      page_bytes: 4096,
      spin_ns: 0,
      wake_tracking: None,
    })
    .unwrap()
  }

  fn test_header(sequence: u64) -> Header {
    Header {
      tool: Tool::Mercurial,
      repository: 19,
      sequence,
      judged_over: sequence.saturating_sub(1),
      grant: 1,
      work: sequence,
      time_ns: sequence,
      sections: 0,
    }
  }

  /// Polls `future` once inside the current shard task context, returning `true` if it already
  /// completed and `false` if it yielded `Pending` (so dropping `future` cancels it mid-flight).
  struct PollOnce<F>(Option<F>);

  impl<F: Future + Unpin> Future for PollOnce<F> {
    type Output = bool;

    fn poll(mut self: std::pin::Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<bool> {
      let Some(fut) = self.0.as_mut() else {
        return Poll::Ready(true);
      };
      match std::pin::Pin::new(fut).poll(cx) {
        Poll::Ready(_) => {
          self.0 = None;
          Poll::Ready(true)
        }
        Poll::Pending => {
          self.0 = None;
          Poll::Ready(false)
        }
      }
    }
  }

  /// W11-C (pooled reply channel non-vacuity & Quiet vs Read timing): Do: send a landing, several
  /// quiet requests (`piece`, `changesets`), and fetch read requests (`places`, `texts_by_tool`)
  /// sequentially from one shard thread.
  ///
  /// Expect: `reply_pool_hits()` increases on every subsequent request, `reply_pool_len()` stays
  /// bounded (`1..=waiting`), quiet requests do not increment `take_read_waits().asks`, and fetch
  /// read requests do increment `take_read_waits().asks`.
  #[test]
  fn reply_channel_pool_reuses_channels_and_separates_quiet_from_read_timings() {
    let dir = ScratchDir::new("reuse");
    let owner = start_owner(dir.path(), 4);
    let handle = owner.handle();
    let rt = one_shard_runtime();
    let payload = b"pooled-reply-channel-payload".to_vec();
    let payload_id = *blake3::hash(&payload).as_bytes();
    let payload_len = u64::try_from(payload.len()).unwrap();

    rt.block_on(async move {
      let _ = take_read_waits();
      let hits_before = reply_pool_hits();
      let _ = handle
        .land(
          test_header(1),
          vec![(SectionKind::Payload, payload.clone())],
        )
        .await
        .unwrap();
      for _ in 0..8 {
        let got = handle.piece(payload_id, payload_len, 0).await.unwrap();
        assert_eq!(got.as_deref(), Some(payload.as_slice()));
      }
      let quiet_waits = take_read_waits();
      assert_eq!(
        quiet_waits.asks, 0,
        "quiet requests (land/piece) must not tally into fetch read waits"
      );

      let chunks = handle
        .places(vec![crate::texts::Place {
          payload: payload_id,
          offset: 0,
          len: payload_len,
        }])
        .await
        .unwrap();
      assert_eq!(chunks, vec![payload]);
      let rows = handle
        .texts_by_tool(19, vec![(b"a.py".to_vec(), vec![b"node".to_vec()])])
        .await
        .unwrap();
      assert_eq!(rows, vec![vec![None]]);

      let read_waits = take_read_waits();
      assert_eq!(
        read_waits.asks, 2,
        "fetch read requests (places + texts_by_tool) must tally into read waits"
      );
      let hits_after = reply_pool_hits();
      assert!(
        hits_after.saturating_sub(hits_before) >= 10,
        "expected >=10 pooled reply channel reuses, got {}",
        hits_after.saturating_sub(hits_before)
      );
      let idle = reply_pool_len();
      assert!(
        (1..=4).contains(&idle),
        "idle reply pool must stay within cap 4 (got {idle})"
      );
    })
    .unwrap();
    owner.stop().unwrap();
  }

  /// W11-C (cancellation safety of pooled reply channels): Do: open a sliced landing so incoming
  /// `land` asks are held in `landings.held`, poll a `land` future once (enqueueing it) and then
  /// drop it mid-flight; also cancel a normal request mid-flight; then commit the sliced landing
  /// and issue fresh requests on the same shard.
  ///
  /// Expect: dropping in-flight futures never poisons the pool, never crosses replies between
  /// requests, and subsequent requests return their exact answers.
  #[test]
  fn cancelling_in_flight_requests_never_poisons_pooled_channels_or_crosses_replies() {
    let dir = ScratchDir::new("cancel");
    let owner = start_owner(dir.path(), 4);
    let handle = owner.handle();
    let rt = one_shard_runtime();

    rt.block_on(async move {
      let mut sliced = handle
        .begin(Header {
          sections: 1,
          ..test_header(1)
        })
        .await
        .unwrap();
      sliced.section(SectionKind::Record, 4).await.unwrap();
      let _ = sliced.part(b"seq1".to_vec()).await.unwrap();

      // Queue a `land` request while `sliced` is open (so the owner holds it), poll once to send,
      // then cancel (drop) before the owner ever answers it.
      {
        let pending = Box::pin(handle.land(
          test_header(2),
          vec![(SectionKind::Record, b"seq2".to_vec())],
        ));
        let done = PollOnce(Some(pending)).await;
        assert!(!done, "held landing must yield Pending before cancellation");
      }

      let _ = sliced.commit().await.unwrap();
      // Subsequent requests on the same shard must observe clean, uncrossed answers.
      let listed = handle.changesets(19, 0, 10).await.unwrap();
      assert_eq!(listed.len(), 2);
      assert_eq!(listed.first().map(|row| row.sequence), Some(1));
      assert_eq!(listed.get(1).map(|row| row.sequence), Some(2));
    })
    .unwrap();
    owner.stop().unwrap();
  }

  /// Polls `future` once inside the current shard task context without dropping it, returning
  /// `Poll::Ready(true)` if it already completed or `Poll::Ready(false)` if it yielded `Pending`.
  struct PollOnceRef<'a, 'b, F>(&'a mut std::pin::Pin<&'b mut F>);

  impl<F: Future> Future for PollOnceRef<'_, '_, F> {
    type Output = bool;

    fn poll(mut self: std::pin::Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<bool> {
      Poll::Ready(matches!(self.0.as_mut().poll(cx), Poll::Ready(_)))
    }
  }

  /// W11-C (`ReplySlot::drop` `Gone` sentinel on `StoreOwner::stop`): Do: hold a `land` request
  /// behind an open sliced landing, poll it once so `Asked` is queued in the owner before
  /// signalling another thread to call `owner.stop()`, then await the held future.
  ///
  /// Expect: `ReplySlot::drop` delivers the `Gone` sentinel so the waiting task wakes with
  /// `Err(OwnerError::Gone)` instead of hanging even though the shard retains its own `Sender`.
  #[test]
  fn stopping_owner_wakes_held_request_with_gone() {
    let dir = ScratchDir::new("stop-gone");
    let owner = start_owner(dir.path(), 4);
    let handle = owner.handle();
    let rt = one_shard_runtime();
    let (go_tx, go_rx) = std::sync::mpsc::sync_channel::<()>(1);
    let stopper = std::thread::spawn(move || {
      let _ = go_rx.recv();
      owner.stop()
    });

    let outcome = rt
      .block_on(async move {
        let _sliced = handle.begin(test_header(1)).await.unwrap();
        let mut held = pin!(handle.land(
          test_header(2),
          vec![(SectionKind::Record, b"held".to_vec())],
        ));
        let completed = PollOnceRef(&mut held).await;
        assert!(
          !completed,
          "held landing must yield Pending while sliced is open"
        );
        let _ = go_tx.send(());
        held.await
      })
      .unwrap();
    let stop_res = stopper.join().unwrap();
    assert!(stop_res.is_ok(), "owner stop failed: {stop_res:?}");
    assert!(
      matches!(outcome, Err(OwnerError::Gone)),
      "expected OwnerError::Gone when owner stops with held request, got {outcome:?}"
    );
  }
}
