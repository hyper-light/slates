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

  use super::super::{
    OwnerError, SlicedLanding, StoreHandle, StoreOwner, reply_pool_hits, reply_pool_len,
    take_read_waits,
  };
  use crate::log::{Header, SectionKind, Tool};
  use crate::store::Sizing;

  /// Scratch directory beside the test binary, removed on drop (never `/tmp`, R1).
  pub(super) struct ScratchDir(PathBuf);

  impl ScratchDir {
    #[allow(clippy::disallowed_methods)] // test code: scratch store directory beside test binary
    pub(super) fn new(name: &str) -> Self {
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

    pub(super) fn path(&self) -> &Path {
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

  pub(super) fn test_header(sequence: u64) -> Header {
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

  /// W13.2-C2 (the W13.2-E R2 review's P1): Do: hold a sliced landing open, ask a whole landing behind
  /// it and let the ask go unanswered, as a push whose client is gone does, ask to forget its changeset,
  /// then commit the sliced landing. Expect: the forget answered, the cancelled push's changeset is
  /// never listed, by the running store or one opened again.
  #[test]
  fn request_forget_does_not_bypass_held_single_message_landing_while_sliced_landing_open() {
    let dir = ScratchDir::new("forget-held");
    let owner = start_owner(dir.path(), 4);
    let handle = owner.handle();
    let rt = one_shard_runtime();
    let listed = rt
      .block_on(async move {
        let sliced = all_but_committed(&handle).await;
        let cancelled = Box::pin(handle.land(
          test_header(2),
          vec![(SectionKind::Record, b"seq2".to_vec())],
        ));
        assert!(!PollOnce(Some(cancelled)).await, "behind the open landing");
        let mut forget = pin!(handle.forget(19, 2));
        assert!(!PollOnceRef(&mut forget).await, "asked");
        let _ = sliced.commit().await.unwrap();
        let _ = forget.await.unwrap();
        sequences(&handle).await
      })
      .unwrap();
    assert_eq!(listed, vec![1], "the forgotten changeset never lands");
    owner.stop().unwrap();

    let owner = start_owner(dir.path(), 4);
    let handle = owner.handle();
    let reopened = rt.block_on(async move { sequences(&handle).await });
    assert_eq!(reopened.unwrap(), vec![1], "reopened");
    owner.stop().unwrap();
  }

  /// A sliced landing of changeset 1, all of it written but its commit.
  async fn all_but_committed(handle: &StoreHandle) -> SlicedLanding {
    let header = Header {
      sections: 1,
      ..test_header(1)
    };
    let mut sliced = handle.begin(header).await.unwrap();
    sliced.section(SectionKind::Record, 4).await.unwrap();
    let _ = sliced.part(b"seq1".to_vec()).await.unwrap();
    sliced
  }

  /// The sequences the store lists of [`test_header`]'s repository.
  async fn sequences(handle: &StoreHandle) -> Vec<u64> {
    let rows = handle.changesets(19, 0, 10).await.unwrap();
    rows.iter().map(|row| row.sequence).collect()
  }

  /// W12-A2 R1 Blocker #1: Do: fill a `StoreHandle` request ring to capacity (`max_inflight = 1`)
  /// so `try_begin_places_flat` fails with `Full` (returning `None`), drain the ring, and also
  /// invoke `try_begin_places_flat` on a stopped owner (`Closed`); then issue `places_flat` and
  /// `changesets` on a live `StoreOwner` from the same shard thread.
  ///
  /// Expect: `try_begin_places_flat` never returns a sentinel-poisoned channel to `REPLY_POOL`,
  /// so subsequent `places_flat` and `changesets` return `Ok(...)` (never `OwnerError::Gone`).
  #[test]
  fn try_begin_places_flat_send_failure_never_poisons_reply_pool() {
    let dir = ScratchDir::new("flat-full");
    let owner = start_owner(dir.path(), 4);
    let handle = owner.handle();

    let closed_dir = ScratchDir::new("flat-closed");
    let closed_owner = start_owner(closed_dir.path(), 2);
    let closed_handle = closed_owner.handle();
    closed_owner.stop().unwrap();

    let rt = one_shard_runtime();
    let payload = b"flat-chunk-no-poison-payload".to_vec();
    let payload_id = *blake3::hash(&payload).as_bytes();
    let payload_len = u64::try_from(payload.len()).unwrap();
    let place = crate::texts::Place {
      payload: payload_id,
      offset: 0,
      len: payload_len,
    };

    rt.block_on(async move {
      let _ = handle
        .land(
          test_header(1),
          vec![(SectionKind::Payload, payload.clone())],
        )
        .await
        .unwrap();
      let warmed = handle.places_flat(vec![place], 4096).await.unwrap();
      assert_eq!(warmed.get(0), Some(payload.as_slice()));

      // Case 1: `requests` ring full at `max_inflight = 1`.
      let (requests, mut incoming) = slates_rt::sync::channel_with(1, 1).unwrap();
      let full_handle = super::super::StoreHandle {
        requests,
        grant: 0,
        reply_pool_cap: 4,
      };
      let pending = full_handle
        .try_begin_places_flat(vec![place], 4096)
        .expect("first try_begin_places_flat fills capacity-1 ring");
      assert!(
        full_handle
          .try_begin_places_flat(vec![place], 4096)
          .is_none(),
        "second try_begin_places_flat must return None when ring is full"
      );
      let _ = incoming.try_recv();
      drop(pending);
      drop(incoming);

      let after_full = handle.places_flat(vec![place], 4096).await;
      assert!(
        after_full.is_ok(),
        "places_flat after Full try_begin_places_flat must succeed, got {after_full:?}"
      );
      assert_eq!(after_full.unwrap().get(0), Some(payload.as_slice()));
      let rows = handle.changesets(19, 0, 10).await;
      assert!(
        rows.is_ok(),
        "changesets after Full try_begin_places_flat must succeed, got {rows:?}"
      );

      // Case 2: stopped owner (`Closed`).
      assert!(
        closed_handle
          .try_begin_places_flat(vec![place], 4096)
          .is_none(),
        "try_begin_places_flat on stopped owner must return None"
      );
      let after_closed = handle.places_flat(vec![place], 4096).await;
      assert!(
        after_closed.is_ok(),
        "places_flat after Closed try_begin_places_flat must succeed, got {after_closed:?}"
      );
      assert_eq!(after_closed.unwrap().get(0), Some(payload.as_slice()));
    })
    .unwrap();
    owner.stop().unwrap();
  }

  /// W12-A2 P3 #4 (`places_flat`, `try_begin_places_flat` + `finish()`, mid-flight drop, and
  /// `flat_chunk_batches` non-vacuity counter on a real `StoreOwner`): Do: land multiple payloads,
  /// compare `places_flat` and `try_begin_places_flat().finish()` byte-for-byte against `places`,
  /// assert `flat_chunk_batches()` increments for every flat batch, and drop an in-flight
  /// `PendingPlacesFlat` before issuing subsequent `places_flat` and `changesets` calls.
  ///
  /// Expect: exact byte parity, `flat_chunk_batches()` increments by 1 per served flat batch,
  /// `reply_pool_hits()` advances on reuse, and dropping `PendingPlacesFlat` mid-flight never
  /// poisons subsequent requests.
  #[test]
  fn places_flat_owner_parity_counter_prefetch_and_midflight_drop() {
    let dir = ScratchDir::new("flat-owner");
    let owner = start_owner(dir.path(), 4);
    let handle = owner.handle();
    let rt = one_shard_runtime();

    let first = b"first-contiguous-chunk-bytes".to_vec();
    let second = b"second-chunk-with-subslice-offset-payload".to_vec();
    let first_id = *blake3::hash(&first).as_bytes();
    let second_id = *blake3::hash(&second).as_bytes();
    let places = vec![
      crate::texts::Place {
        payload: first_id,
        offset: 0,
        len: u64::try_from(first.len()).unwrap(),
      },
      crate::texts::Place {
        payload: second_id,
        offset: 7,
        len: 16,
      },
    ];

    rt.block_on(async move {
      let _ = handle
        .land(
          test_header(1),
          vec![
            (SectionKind::Payload, first.clone()),
            (SectionKind::Payload, second.clone()),
          ],
        )
        .await
        .unwrap();
      assert_eq!(handle.flat_chunk_batches().await.unwrap(), 0);

      let expected = handle.places(places.clone()).await.unwrap();
      let flat = handle.places_flat(places.clone(), 4096).await.unwrap();
      assert_eq!(flat.len(), expected.len());
      for (idx, want) in expected.iter().enumerate() {
        assert_eq!(flat.get(idx), Some(want.as_slice()));
      }
      assert_eq!(handle.flat_chunk_batches().await.unwrap(), 1);

      let hits_before = reply_pool_hits();
      let pending = handle
        .try_begin_places_flat(places.clone(), 4096)
        .expect("try_begin_places_flat on live owner");
      let prefetched = pending.finish().await.unwrap();
      assert_eq!(prefetched, flat);
      assert_eq!(handle.flat_chunk_batches().await.unwrap(), 2);
      assert!(
        reply_pool_hits() > hits_before,
        "try_begin_places_flat + finish must reuse pooled reply channels"
      );

      // Submit a second `PendingPlacesFlat` and drop it mid-flight without calling `finish()`.
      let dropped = handle
        .try_begin_places_flat(places.clone(), 4096)
        .expect("mid-flight prefetch submitted");
      drop(dropped);

      // Subsequent requests on the same shard thread must return exact answers cleanly.
      let after_drop = handle.places_flat(places, 4096).await.unwrap();
      assert_eq!(after_drop, flat);
      let rows = handle.changesets(19, 0, 10).await.unwrap();
      assert_eq!(rows.len(), 1);
      assert!(
        handle.flat_chunk_batches().await.unwrap() >= 3,
        "flat_chunk_batches must count served flat batches"
      );
    })
    .unwrap();
    owner.stop().unwrap();
  }

  /// W13.2-D3a (`A-998`): Do: land a raw text through `StoreOwner` and invoke
  /// `StoreHandle::plan_raw_texts` with `need_reader = false` and `need_reader = true`.
  /// Expect: both return matching `seal` and exact `RawTextSpan`; `reader` is `None` when
  /// `need_reader = false` and `Some` (reading exact matching bytes) when `need_reader = true`.
  #[test]
  fn owner_plan_raw_texts_roundtrip_and_need_reader_toggle() {
    let dir = ScratchDir::new("owner-plan-raw-texts");
    let owner = start_owner(dir.path(), 8);
    let handle = owner.handle();
    let runtime = one_shard_runtime();

    let raw_bytes = b"subversion fused raw text payload bytes for owner handle".to_vec();
    let raw_id = *blake3::hash(&raw_bytes).as_bytes();
    let len = u64::try_from(raw_bytes.len()).unwrap();
    let texts_sec = crate::texts::encode(&[crate::texts::TextEntry {
      path: b"file.txt".to_vec(),
      tool_id: b"n1".to_vec(),
      text: raw_id,
      len,
      base: None,
      place: crate::texts::Place {
        payload: raw_id,
        offset: 0,
        len,
      },
      form: crate::texts::Form::Raw,
    }]);

    runtime
      .block_on(async move {
        let header = Header {
          tool: Tool::Subversion,
          repository: 7,
          sequence: 1,
          judged_over: 0,
          grant: handle.grant(),
          work: 1,
          time_ns: 1,
          sections: 0,
        };
        handle
          .land(
            header,
            vec![
              (SectionKind::Record, b"rec".to_vec()),
              (SectionKind::Payload, raw_bytes.clone()),
              (SectionKind::Texts, texts_sec),
            ],
          )
          .await
          .unwrap();

        let plan_no_fd = handle.plan_raw_texts(7, vec![raw_id], false).await.unwrap();
        assert!(plan_no_fd.reader.is_none());
        assert_eq!(plan_no_fd.spans.len(), 1);

        let plan_with_fd = handle.plan_raw_texts(7, vec![raw_id], true).await.unwrap();
        assert_eq!(plan_with_fd.seal, plan_no_fd.seal);
        assert_eq!(plan_with_fd.spans, plan_no_fd.spans);
        let reader = plan_with_fd.reader.expect("reader cloned when requested");
        let span = plan_with_fd.spans[0];
        let mut got = vec![0u8; usize::try_from(span.len).unwrap()];
        reader.read_exact_at(&mut got, span.log_offset).unwrap();
        assert_eq!(got, raw_bytes);
      })
      .unwrap();
    owner.stop().unwrap();
  }
}

/// Commit groups (Wave 13.2 `W13.2-C2`), held over the owner's own loop ([`super::serve_requests`]) on
/// the test's thread with every request queued before it starts, so which requests wait together is
/// the test's choice and never the machine's timing.
#[cfg(unix)]
mod group_commit {
  use std::collections::VecDeque;
  use std::path::Path;
  use std::sync::atomic::Ordering;

  use slates_land::store_root::{StoreGrant, StoreRoot};
  use slates_rt::sync::{self, ChannelReceiver, Sender};

  use super::super::{
    Asked, GROUP_COMMIT_BATCHES, GROUP_COMMIT_COALESCED, GROUP_COMMIT_N1_BYPASS, Landings, Member,
    Part, Reply, ReplyEnvelope, ReplySlot, Request, Timing, contents_of, finish_store,
    serve_requests,
  };
  use super::reply_pool::{ScratchDir, test_header};
  use crate::log::{Header, Located, LogError, SectionKind, SyncPolicy};
  use crate::staging::{Identity, Staging};
  use crate::store::{Sizing, Store, StoreError};
  use crate::texts::{Form, Place, TextCache, TextEntry};

  /// Shape: room for every request a script queues.
  const ROOM: usize = 64;
  /// The repository [`test_header`] names.
  const REPOSITORY: u128 = 19;
  /// Shape: texts whose rows an empty [`TIGHT`] store has no room for.
  const MANY: usize = 1_025;
  /// Shape: a store with room for every script's rows.
  const ROOMY: Sizing = Sizing {
    memory: 512 << 10,
    disk: 1 << 30,
    extent_bytes: 64 << 10,
    fanout: 8,
  };
  /// Shape: a store of 64 extents, 8 KiB each.
  const TIGHT: Sizing = Sizing {
    memory: 512 << 10,
    disk: 64 * (8 << 10),
    extent_bytes: 8 << 10,
    fanout: 4,
  };

  fn open_store(dir: &Path) -> Store {
    open_store_sized(dir, ROOMY)
  }

  fn open_store_sized(dir: &Path, sizing: Sizing) -> Store {
    let grant = StoreGrant {
      repository: 1,
      target: StoreRoot::identify(dir).unwrap(),
      issued_ns: 0,
    };
    Store::open(StoreRoot::open(dir, &grant).unwrap(), sizing).unwrap()
  }

  /// The sequences a store lists.
  fn listed(store: &mut Store) -> Vec<u64> {
    let rows = store.changesets(REPOSITORY, 0, ROOM).unwrap();
    rows.iter().map(|row| row.sequence).collect()
  }

  fn land(sequence: u64, parts: Vec<Part>, sync: SyncPolicy) -> Request {
    Request::Land {
      header: test_header(sequence),
      parts,
      sync,
    }
  }

  /// A one-record landing of `sequence`.
  fn landing(sequence: u64) -> Request {
    let body = format!("record-{sequence}").into_bytes();
    land(
      sequence,
      vec![(SectionKind::Record, body)],
      SyncPolicy::Sync,
    )
  }

  /// Requests queued for the owner in order, and where each one's answer comes.
  struct Script {
    requests: Sender<Asked>,
    incoming: ChannelReceiver<Asked>,
    answers: Vec<ChannelReceiver<ReplyEnvelope>>,
    /// How many requests the owner lets wait.
    waiting: usize,
  }

  impl Script {
    fn of(requests: Vec<Request>) -> Self {
      let (sender, incoming) = sync::channel(ROOM).unwrap();
      let mut script = Self {
        requests: sender,
        incoming,
        answers: Vec::new(),
        waiting: ROOM,
      };
      for request in requests {
        script.ask(request);
      }
      script
    }

    fn ask(&mut self, request: Request) {
      let (sender, answer) = sync::channel(1).unwrap();
      let asked = Asked {
        sent_ns: slates_machine::clock::monotonic_ns(),
        timing: Timing::Quiet,
        answer: Some(ReplySlot::new(sender)),
        request,
      };
      self.requests.try_send(asked).unwrap();
      self.answers.push(answer);
    }

    /// Runs the owner's loop over the requests until they are served: every answer, in order.
    fn serve(mut self, store: &mut Store) -> Vec<Result<Reply, StoreError>> {
      let stop = Asked::untimed(Request::Stop);
      self.requests.try_send(stop).unwrap();
      let staging = Staging::new(0);
      let mut texts = TextCache::for_reads(1);
      let mut landings = Landings {
        open: None,
        held: VecDeque::new(),
        waiting: self.waiting,
        next: 0,
      };
      serve_requests(
        (store, &staging, &mut texts),
        &mut landings,
        &mut self.incoming,
        0,
      );
      let answers = self.answers.iter_mut();
      answers
        .map(|answer| answer.try_recv().unwrap().unwrap().outcome.unwrap())
        .collect()
    }
  }

  /// Where a landing's answer says it landed.
  fn located(answer: &Result<Reply, StoreError>) -> Located {
    match answer {
      Ok(Reply::Landed(landed)) => landed.located,
      Ok(Reply::Located(located)) => *located,
      Ok(_) => panic!("another request's answer"),
      Err(error) => panic!("a landing refused: {error}"),
    }
  }

  /// The sequences `answers` say landed, in log order as asked.
  fn landed_in_order(answers: &[Result<Reply, StoreError>]) -> Vec<u64> {
    let placed: Vec<Located> = answers.iter().map(located).collect();
    assert!(
      placed
        .windows(2)
        .all(|pair| pair[0].end() == pair[1].offset),
      "landings must lie in the order they were asked"
    );
    placed.iter().map(|at| at.header.sequence).collect()
  }

  /// Landing 1 in slices, with landings 2 and 3 and a sync sent before its commit, then landings 4
  /// and 5, a read of them all, and landing 6; `alive` is the sliced landing's liveness.
  fn sliced_among_whole(alive: ChannelReceiver<()>) -> Vec<Request> {
    let header = Header {
      sections: 1,
      ..test_header(1)
    };
    vec![
      Request::Begin { header, alive },
      Request::Section {
        landing: 0,
        kind: SectionKind::Record,
        len: 6,
      },
      landing(2),
      landing(3),
      Request::Part {
        landing: 0,
        bytes: b"sliced".to_vec(),
      },
      Request::Sync,
      Request::Commit {
        landing: 0,
        sync: SyncPolicy::Sync,
      },
      landing(4),
      landing(5),
      Request::Changesets {
        repository: REPOSITORY,
        from: 0,
        limit: ROOM,
      },
      landing(6),
    ]
  }

  /// Checks [`sliced_among_whole`]'s answers: landings 1 to 5 shared one flush in that order, the sync
  /// was answered their end, the read saw them all, and landing 6 came after them.
  fn assert_sliced_shared_its_flush(answers: &[Result<Reply, StoreError>]) {
    let [.., last_whole, Ok(Reply::Changesets(read)), after] = answers else {
      panic!("the read's answer before the last landing's");
    };
    let shared = [
      &answers[6],
      &answers[2],
      &answers[3],
      &answers[7],
      last_whole,
    ];
    let shared: Vec<Located> = shared.into_iter().map(located).collect();
    let sequences: Vec<u64> = shared.iter().map(|at| at.header.sequence).collect();
    assert_eq!(sequences, vec![1, 2, 3, 4, 5]);
    let seen: Vec<u64> = read.iter().map(|row| row.sequence).collect();
    assert_eq!(seen, sequences);
    let flush_ns = shared[0].flush_ns;
    assert!(flush_ns > 0 && shared.iter().all(|at| at.flush_ns == flush_ns));
    let Ok(Reply::Count(durable)) = answers[5] else {
      panic!("the sync's answer");
    };
    assert_eq!(durable, shared[4].end());
    assert_eq!(located(after).offset, durable);
  }

  /// The owner's group-commit counters: flushes shared, requests they answered, landings alone.
  fn group_counters() -> [u64; 3] {
    [
      &GROUP_COMMIT_BATCHES,
      &GROUP_COMMIT_COALESCED,
      &GROUP_COMMIT_N1_BYPASS,
    ]
    .map(|counter| counter.load(Ordering::Relaxed))
  }

  /// W13.2-C2: Do: while a sliced landing is open, queue two whole landings and a sync behind it,
  /// commit it, then queue two more landings, a read, and a last landing; then queue eight landings at
  /// once. Expect: the sliced commit and everything up to the read share one flush, the read sees them
  /// all, the last landing flushes alone, the eight share one flush, each is answered by its own
  /// place in the log in the order asked, and a reopened store holds them all.
  #[test]
  fn owner_group_commit_coalesces_whole_and_sliced_lands_via_held_queue() {
    let dir = ScratchDir::new("group-held");
    let mut store = open_store(dir.path());
    let before = group_counters();
    let flushes = store.log_sync_barriers();
    let (_client, alive) = sync::channel(1).unwrap();
    let answers = Script::of(sliced_among_whole(alive)).serve(&mut store);
    assert_eq!(store.log_sync_barriers() - flushes, 2);
    assert_sliced_shared_its_flush(&answers);

    let flushes = store.log_sync_barriers();
    let eight = Script::of((7..=14).map(landing).collect()).serve(&mut store);
    assert_eq!(store.log_sync_barriers() - flushes, 1);
    assert_eq!(landed_in_order(&eight), (7..=14).collect::<Vec<u64>>());

    let after = group_counters();
    assert!(after[0] >= before[0] + 2, "two flushes were shared");
    assert!(
      after[1] >= before[1] + 6 + 8,
      "by six requests and by eight"
    );
    assert!(after[2] > before[2], "the last landing went alone");

    finish_store(&mut store, "test").unwrap();
    drop(store);
    assert_reopens_with(dir.path(), &(1..=14).collect::<Vec<u64>>());
  }

  /// Opens the store in `dir` afresh: it lists `sequences` alone and scrubs clean.
  fn assert_reopens_with(dir: &Path, sequences: &[u64]) {
    let mut reopened = open_store(dir);
    assert_eq!(listed(&mut reopened), sequences, "reopened");
    reopened.scrub().unwrap();
  }

  /// A landing of `sequence` in forty sections, none of them another landing's.
  fn landing_of_forty(sequence: u64) -> (Header, Vec<Part>) {
    let parts = (0u64..40)
      .map(|section| [section.to_be_bytes(), sequence.to_be_bytes()].concat())
      .map(|bytes| (SectionKind::Record, bytes))
      .collect();
    (test_header(sequence), parts)
  }

  /// What a commit group of the first `count` [`landing_of_forty`]s holds until its flush.
  fn held_by_a_group_of(count: u64) -> usize {
    let dir = ScratchDir::new("group-held-by");
    let mut store = open_store(dir.path());
    let mut group = store.open_group();
    for sequence in 1..=count {
      let (header, parts) = landing_of_forty(sequence);
      let sections = contents_of(&parts);
      let staging = Staging::new(0);
      store
        .land_in_group(&mut group, header, &sections, &staging)
        .unwrap();
    }
    let waiters = usize::try_from(count).unwrap() * size_of::<Member>();
    group.held_bytes() + waiters
  }

  /// W13.2-C2: Do: lend landings awaiting a flush the memory a group of three holds and queue seven at
  /// once. Expect: every one is answered landed, in the order asked, by three flushes (three, three and
  /// one), never refused for the memory the others hold, and the store lists them all.
  #[test]
  fn owner_group_commit_parks_on_buffered_limit_without_false_err() {
    let dir = ScratchDir::new("group-limit");
    let mut store = open_store(dir.path());
    store.hold_pending_memory_to(held_by_a_group_of(3));
    let flushes = store.log_sync_barriers();
    let requests = (1..=7)
      .map(|sequence| land(sequence, landing_of_forty(sequence).1, SyncPolicy::Sync))
      .collect();
    let answers = Script::of(requests).serve(&mut store);
    assert_eq!(landed_in_order(&answers), (1..=7).collect::<Vec<u64>>());
    assert_eq!(store.log_sync_barriers() - flushes, 3);
    assert_eq!(listed(&mut store), (1..=7).collect::<Vec<u64>>());
  }

  /// W13.2-C2 R1 P3 5: Do: let the owner hold three waiting requests and queue eight landings at once.
  /// Expect: no flush answers more than three, so a stream of landings keeps none waiting for a flush
  /// that never comes: three flushes (three, three and two), each landing answered in order.
  #[test]
  fn owner_group_commit_takes_no_more_than_the_owner_lets_wait() {
    let dir = ScratchDir::new("group-waiting");
    let mut store = open_store(dir.path());
    let flushes = store.log_sync_barriers();
    let mut script = Script::of((1..=8).map(landing).collect());
    script.waiting = 3;
    let answers = script.serve(&mut store);
    assert_eq!(landed_in_order(&answers), (1..=8).collect::<Vec<u64>>());
    assert_eq!(store.log_sync_barriers() - flushes, 3);
    let flushed: Vec<u64> = answers.iter().map(|at| located(at).flush_ns).collect();
    assert!(
      flushed
        .chunks(3)
        .all(|shared| shared.windows(2).all(|two| two[0] == two[1]))
    );
  }

  /// W13.2-C2 R2 P3: Do: let the owner hold one waiting request and queue three landings at once. Expect:
  /// each lands alone, by its own flush, no commit group opened to hold it.
  #[test]
  fn owner_opens_no_commit_group_where_one_request_may_wait() {
    let dir = ScratchDir::new("group-one-waits");
    let mut store = open_store(dir.path());
    let (flushes, alone) = (store.log_sync_barriers(), group_counters()[2]);
    let mut script = Script::of((1..=3).map(landing).collect());
    script.waiting = 1;
    let answers = script.serve(&mut store);
    assert_eq!(landed_in_order(&answers), vec![1, 2, 3]);
    assert_eq!(store.log_sync_barriers() - flushes, 3);
    assert!(group_counters()[2] >= alone + 3, "each went alone");
  }

  /// A store in `dir` holding landing 1, and landing 2 buffered where `buffered`, whose next flush,
  /// shared by three landings and a sync, was refused after the device took their records.
  fn refused_group(dir: &Path, buffered: bool) -> Store {
    let mut store = open_store(dir);
    let mut first = vec![landing(1)];
    if buffered {
      let body = b"buffered".to_vec();
      first.push(land(
        2,
        vec![(SectionKind::Record, body)],
        SyncPolicy::Buffered,
      ));
    }
    for answer in Script::of(first).serve(&mut store) {
      located(&answer);
    }
    store.fail_next_syncs(1);
    let group = vec![landing(3), landing(4), Request::Sync, landing(5)];
    let answers = Script::of(group).serve(&mut store);
    for answer in &answers {
      assert!(
        matches!(answer, Err(StoreError::Log(LogError::Disk(_)))),
        "every request of the group is owed the flush's refusal"
      );
    }
    assert_eq!(store.buffered_landings_pending(), usize::from(buffered));
    store
  }

  /// W13.2-C2 (Rebello et al., ATC 2020): Do: refuse a commit group's shared flush after the device
  /// took its records, with and without a landing buffered before it; then, from that state, (a) end
  /// the process with no closing step, (b) sync and stop, and (c) land the group's first changeset
  /// again, byte for byte, as its client retries it, and end the process; and reopen. Expect: every
  /// request of the group is refused, its landings are never listed again by the running store or a
  /// reopened one but for the one retried (whose record the group's second, still on the device,
  /// would chain onto), the landing buffered before it is kept for the next sync, and the store
  /// scrubs clean.
  #[test]
  fn owner_group_commit_sync_failure_abandons_tail_and_never_resurrects() {
    for (buffered, kept) in [(false, vec![1]), (true, vec![1, 2])] {
      let dir = ScratchDir::new("group-refused-dies");
      drop(refused_group(dir.path(), buffered));
      assert_reopens_with(dir.path(), &kept);
      assert_a_sync_keeps_the_group_gone(buffered, &kept);
      assert_a_retry_brings_back_only_itself(buffered, kept);
    }
  }

  /// A store in `dir` holding landing 1, whose next flush, shared by two landings and a sync, was
  /// refused, and the flush that makes their going durable with it, and `again` more of those to come:
  /// each request was refused, every row taken back, and the log awaits its retry.
  fn refused_group_unneutralized(dir: &Path, again: u32) -> Store {
    let mut store = open_store(dir);
    located(&Script::of(vec![landing(1)]).serve(&mut store)[0]);
    let rows = store.raw_rows().unwrap();
    store.fail_next_syncs(2 + again);
    let group = vec![landing(2), landing(3), Request::Sync];
    for answer in Script::of(group).serve(&mut store) {
      assert_flush_refused(&answer);
    }
    assert!(store.awaits_flush_retry(), "the tail is still owed");
    assert_eq!(store.raw_rows().unwrap(), rows, "every row taken back");
    store
  }

  fn assert_flush_refused(answer: &Result<Reply, StoreError>) {
    let refused = matches!(answer, Err(StoreError::Log(LogError::Disk(_))));
    assert!(refused, "owed the flush's refusal");
  }

  /// W13.2-C2 R1 P0 2: Do: refuse a commit group's shared flush and the one that makes its landings'
  /// going durable; then ask a sync, or another landing, at once or with that flush refused once more.
  /// Expect: every request of the group is refused, its rows are taken back, and the log awaits its
  /// retry rather than take the going for done; what is asked next makes it durable before it is
  /// answered, refused itself while it cannot; and neither the store nor one opened again lists the
  /// group's landings.
  #[test]
  fn owner_group_commit_unneutralized_tail_is_retried_before_anything_else() {
    let next = |sequence: Option<u64>| sequence.map_or(Request::Sync, landing);
    for (again, asked) in [(0, None), (0, Some(9)), (1, None), (1, Some(9))] {
      let dir = ScratchDir::new("group-unneutralized");
      let mut store = refused_group_unneutralized(dir.path(), again);
      for _ in 0..again {
        assert_flush_refused(&Script::of(vec![next(asked)]).serve(&mut store)[0]);
        assert!(store.awaits_flush_retry(), "and still");
      }
      assert!(Script::of(vec![next(asked)]).serve(&mut store)[0].is_ok());
      assert!(!store.awaits_flush_retry());
      let kept: Vec<u64> = std::iter::once(1).chain(asked).collect();
      assert_eq!(listed(&mut store), kept);
      store.scrub().unwrap();
      drop(store);
      assert_reopens_with(dir.path(), &kept);
    }
  }

  /// After a refused group, a sync and a landing behind it are served, and a sync and the store's
  /// closing step list `kept` alone.
  fn assert_a_sync_keeps_the_group_gone(buffered: bool, kept: &[u64]) {
    let dir = ScratchDir::new("group-refused-goes-on");
    let mut store = refused_group(dir.path(), buffered);
    let answers = Script::of(vec![Request::Sync, landing(6)]).serve(&mut store);
    assert!(answers.iter().all(Result::is_ok), "the store goes on");

    let dir = ScratchDir::new("group-refused-syncs");
    let mut store = refused_group(dir.path(), buffered);
    let answers = Script::of(vec![Request::Sync]).serve(&mut store);
    assert!(answers.iter().all(Result::is_ok), "a later sync is served");
    assert_eq!(listed(&mut store), kept);
    finish_store(&mut store, "test").unwrap();
    drop(store);
    assert_reopens_with(dir.path(), kept);
  }

  /// After a refused group, its first landing landed again by itself, byte for byte, is listed with
  /// `kept`, and nothing else of the group is.
  fn assert_a_retry_brings_back_only_itself(buffered: bool, mut kept: Vec<u64>) {
    let dir = ScratchDir::new("group-refused-retried");
    let mut store = refused_group(dir.path(), buffered);
    if buffered {
      store.sync().unwrap();
    }
    located(&Script::of(vec![landing(3)]).serve(&mut store)[0]);
    kept.push(3);
    assert_eq!(listed(&mut store), kept);
    drop(store);
    assert_reopens_with(dir.path(), &kept);
  }

  /// The payload [`landing_with_text`] lands.
  fn text_of(sequence: u64) -> Vec<u8> {
    format!("text-of-{sequence}").into_bytes()
  }

  /// A landing of `sequence` that keeps one text, and that text's engine row key (§4.17.1's `T` row:
  /// its tag, the repository, the text's identity).
  fn landing_with_text(sequence: u64) -> (Request, Vec<u8>) {
    landing_with_tool_id(sequence, format!("node-{sequence}").into_bytes())
  }

  /// [`landing_with_text`], its text's version named `tool_id`.
  fn landing_with_tool_id(sequence: u64, tool_id: Vec<u8>) -> (Request, Vec<u8>) {
    let payload = text_of(sequence);
    let text: Identity = *blake3::hash(&payload).as_bytes();
    let len = u64::try_from(payload.len()).unwrap();
    let texts = crate::texts::encode(&[TextEntry {
      path: format!("file-{sequence}").into_bytes(),
      tool_id,
      text,
      len,
      base: None,
      place: Place {
        payload: text,
        offset: 0,
        len,
      },
      form: Form::Raw,
    }]);
    let parts = vec![(SectionKind::Payload, payload), (SectionKind::Texts, texts)];
    let mut key = vec![b'T'];
    key.extend_from_slice(&REPOSITORY.to_be_bytes());
    key.extend_from_slice(&text);
    (land(sequence, parts, SyncPolicy::Sync), key)
  }

  /// A one-record landing of `sequence` in the repository beside [`REPOSITORY`].
  fn landing_elsewhere(sequence: u64) -> Request {
    Request::Land {
      header: Header {
        repository: REPOSITORY + 1,
        ..test_header(sequence)
      },
      parts: vec![(SectionKind::Record, b"elsewhere".to_vec())],
      sync: SyncPolicy::Sync,
    }
  }

  /// The sequences a store lists of the repository beside [`REPOSITORY`].
  fn listed_elsewhere(store: &mut Store) -> Vec<u64> {
    let rows = store.changesets(REPOSITORY + 1, 0, ROOM).unwrap();
    rows.iter().map(|row| row.sequence).collect()
  }

  /// W13.2-C2 R1 P0 1: Do: damage the engine row the second of three landings waiting together would
  /// replace, the damage checkpointed, and queue the three, the third another repository's. Expect: one
  /// flush; the second alone is refused and leaves nothing behind it: a sync answers alike alone and
  /// beside another, another repository's forget, a checkpoint and a landing in steps are served, and
  /// the store opened again, the damage still on disk, lists the two that were answered and never the
  /// refused one.
  #[test]
  fn owner_group_commit_refused_peer_leaves_nothing_and_wedges_nobody() {
    let dir = ScratchDir::new("group-peer-refused");
    let mut store = open_store(dir.path());
    let (first, _) = landing_with_text(1);
    let (second, damaged_row) = landing_with_text(2);
    store.set_raw_row(&damaged_row, Some(b"damaged")).unwrap();
    store.checkpoint().unwrap();

    let flushes = store.log_sync_barriers();
    let answers = Script::of(vec![first, second, landing_elsewhere(1)]).serve(&mut store);
    let [first, Err(StoreError::BadRow), elsewhere] = &answers[..] else {
      panic!("the second landing alone is refused");
    };
    assert_eq!(store.log_sync_barriers() - flushes, 1, "one flush shared");
    let end = located(elsewhere).end();
    assert_eq!(
      located(first).end(),
      located(elsewhere).offset,
      "no byte of the refused one"
    );
    assert_eq!(listed(&mut store), vec![1]);
    assert_eq!(listed_elsewhere(&mut store), vec![1]);

    assert_nobody_is_wedged(&mut store, end);
    drop(store);
    let mut reopened = open_store(dir.path());
    assert_eq!(listed(&mut reopened), vec![1], "reopened");
    assert_eq!(listed_elsewhere(&mut reopened), vec![1, 3], "reopened");
  }

  /// A sync answers the log's durable `end` alone and beside another; then the repository beside lands 2
  /// and forgets it, lands 3 in steps, and the store checkpoints.
  fn assert_nobody_is_wedged(store: &mut Store, end: u64) {
    for syncs in [1, 2] {
      let asked = (0..syncs).map(|_| Request::Sync).collect();
      for answer in Script::of(asked).serve(store) {
        assert!(matches!(answer, Ok(Reply::Count(durable)) if durable == end));
      }
    }
    located(&Script::of(vec![landing_elsewhere(2)]).serve(store)[0]);
    assert!(store.forget(REPOSITORY + 1, 2).unwrap() > 0);
    let header = Header {
      repository: REPOSITORY + 1,
      sections: 1,
      ..test_header(3)
    };
    let mut appending = store.begin(header).unwrap();
    appending.section(SectionKind::Record, 3).unwrap();
    appending.piece(b"sec").unwrap();
    let landed = appending.commit().unwrap();
    store.applied(&landed).unwrap();
    store.checkpoint().unwrap();
  }

  /// W13.2-C2 R1 P0 1: Do: queue together two landings of one repository whose first's rows the engine
  /// refuses, then, the damage gone, the two again. Expect: the second, judged over the first, is refused
  /// with it and neither is listed, by the store or one opened again; then both land.
  #[test]
  fn owner_group_commit_keeps_one_repositorys_order() {
    let dir = ScratchDir::new("group-order");
    let mut store = open_store(dir.path());
    let pair = || vec![landing_with_text(1).0, landing_with_text(2).0];
    let (_, damaged_row) = landing_with_text(1);
    store.set_raw_row(&damaged_row, Some(b"damaged")).unwrap();
    let before = store.raw_rows().unwrap();
    for answer in Script::of(pair()).serve(&mut store) {
      assert!(
        matches!(answer, Err(StoreError::BadRow)),
        "both are refused"
      );
    }
    assert_eq!(listed(&mut store), Vec::<u64>::new());
    assert_eq!(store.raw_rows().unwrap(), before, "no row of either");

    store.set_raw_row(&damaged_row, None).unwrap();
    assert_eq!(store.sync().unwrap(), store.durable_end());
    assert_eq!(listed(&mut store), Vec::<u64>::new(), "neither comes back");
    let both = Script::of(pair()).serve(&mut store);
    assert_eq!(landed_in_order(&both), vec![1, 2]);
    finish_store(&mut store, "test").unwrap();
    drop(store);
    assert_reopens_with(dir.path(), &[1, 2]);
  }

  /// W13.2-C2 R1 P0 1: Do: commit a sliced landing a section short, with a landing of its repository and
  /// one of another's held behind it. Expect: the commit is refused, its repository's with it, and the
  /// other repository's lands.
  #[test]
  fn owner_group_commit_refused_sliced_lead_is_owed_to_its_repository() {
    let dir = ScratchDir::new("group-sliced-refused");
    let mut store = open_store(dir.path());
    let (_client, alive) = sync::channel(1).unwrap();
    let header = Header {
      sections: 2,
      ..test_header(1)
    };
    let requests = vec![
      Request::Begin { header, alive },
      Request::Section {
        landing: 0,
        kind: SectionKind::Record,
        len: 0,
      },
      landing(2),
      landing_elsewhere(1),
      Request::Commit {
        landing: 0,
        sync: SyncPolicy::Sync,
      },
    ];
    let answers = Script::of(requests).serve(&mut store);
    for refused in [&answers[4], &answers[2]] {
      assert!(matches!(
        refused,
        Err(StoreError::Log(LogError::OutOfOrder(_)))
      ));
    }
    assert_eq!(located(&answers[3]).header.repository, REPOSITORY + 1);
    assert_eq!(listed(&mut store), Vec::<u64>::new());
    assert_eq!(listed_elsewhere(&mut store), vec![1]);
  }

  /// W13.2-C2 R1 P0 2: Do: buffer a landing whose rows the engine refuses, land one of its repository
  /// alone behind it, and refuse the flush that takes the second back out of the log; then sync, the
  /// damage gone. Expect: the second is refused with the first's refusal, and the log awaits its retry;
  /// the sync makes the second's going durable and applies the first; and the store opened again lists
  /// the first alone.
  #[test]
  fn owner_landing_refused_behind_a_buffered_one_is_taken_back_durably() {
    let dir = ScratchDir::new("group-taken-back");
    let mut store = open_store(dir.path());
    let (first, damaged_row) = landing_with_text(1);
    let Request::Land { header, parts, .. } = first else {
      panic!("a landing");
    };
    store.set_raw_row(&damaged_row, Some(b"damaged")).unwrap();
    let buffered = Request::Land {
      header,
      parts,
      sync: SyncPolicy::Buffered,
    };
    located(&Script::of(vec![buffered]).serve(&mut store)[0]);
    store.fail_next_syncs(1);
    let refused = Script::of(vec![landing(2)]).serve(&mut store);
    assert!(matches!(refused[0], Err(StoreError::BadRow)));
    assert!(store.awaits_flush_retry(), "its going is still owed");

    store.set_raw_row(&damaged_row, None).unwrap();
    let synced = Script::of(vec![Request::Sync]).serve(&mut store);
    assert!(synced[0].is_ok());
    assert!(!store.awaits_flush_retry());
    assert_eq!(listed(&mut store), vec![1]);
    finish_store(&mut store, "test").unwrap();
    drop(store);
    assert_reopens_with(dir.path(), &[1]);
  }

  /// A landing of `sequence` that keeps `count` texts of one payload: as many rows, few bytes of log.
  fn landing_with_texts(sequence: u64, count: usize) -> Request {
    let payload = vec![0x5A; 64];
    let keeper: Identity = *blake3::hash(&payload).as_bytes();
    let entries: Vec<TextEntry> = (0..count)
      .map(|text| TextEntry {
        path: format!("{}/file-{sequence}-{text}", "a".repeat(96)).into_bytes(),
        tool_id: format!("node-{sequence}-{text}").into_bytes(),
        text: *blake3::hash(format!("{sequence}-{text}").as_bytes()).as_bytes(),
        len: 16,
        base: None,
        place: Place {
          payload: keeper,
          offset: 0,
          len: 16,
        },
        form: Form::Raw,
      })
      .collect();
    let texts = crate::texts::encode(&entries);
    let parts = vec![(SectionKind::Payload, payload), (SectionKind::Texts, texts)];
    land(sequence, parts, SyncPolicy::Sync)
  }

  /// W13.2-C2 R1 P0 1: Do: on a store of few extents, land alone one changeset whose rows need more; then
  /// on another such store, lent memory for the rows of few landings, queue it between two landings the
  /// store has room for. Expect: alone it is refused for want of room; in the group it is too, and
  /// nothing but it: the other two land by one flush, the refused one's rows taking none of the group's
  /// memory, and the store opened again lists them and scrubs clean.
  #[test]
  fn owner_group_commit_refuses_only_the_peer_the_engine_has_no_room_for() {
    let no_room = |answer: &Result<Reply, StoreError>| {
      let limit = matches!(
        answer,
        Err(StoreError::Engine(
          mantle_engine::error::Error::LimitExceeded { .. }
        ))
      );
      assert!(limit, "refused for room, not {:?}", answer.as_ref().err());
    };
    let dir = ScratchDir::new("group-room-alone");
    let mut alone = open_store_sized(dir.path(), TIGHT);
    no_room(&Script::of(vec![landing_with_texts(2, MANY)]).serve(&mut alone)[0]);

    let dir = ScratchDir::new("group-room");
    let mut store = open_store_sized(dir.path(), TIGHT);
    store.hold_pending_memory_to(64 << 10);
    let flushes = store.log_sync_barriers();
    let group = vec![
      landing(1),
      landing_with_texts(2, MANY),
      landing_elsewhere(1),
      Request::Sync,
    ];
    let answers = Script::of(group).serve(&mut store);
    no_room(&answers[1]);
    assert_eq!(located(&answers[0]).end(), located(&answers[2]).offset);
    assert!(matches!(answers[3], Ok(Reply::Count(end)) if end == located(&answers[2]).end()));
    assert_eq!(store.log_sync_barriers() - flushes, 1);
    finish_store(&mut store, "test").unwrap();
    drop(store);
    let mut reopened = open_store_sized(dir.path(), TIGHT);
    assert_eq!(listed(&mut reopened), vec![1]);
    assert_eq!(listed_elsewhere(&mut reopened), vec![1]);
    reopened.scrub().unwrap();
  }

  /// W13.2-C2 R2 P0: Do: queue a landing and one the engine refuses, for a row key longer than it takes
  /// or, on a store of few extents, for want of room, and refuse the flush the first is left to; then,
  /// the disk well again, ask a sync and another landing. Expect: what [`assert_refused_peer_bricks_nobody`]
  /// checks.
  #[test]
  fn repro_refused_peer_poisons_group_journal_and_bricks_owner() {
    let (past_any_key, _) = landing_with_tool_id(2, vec![b'x'; 65_500]);
    assert_refused_peer_bricks_nobody(ROOMY, past_any_key);
    assert_refused_peer_bricks_nobody(TIGHT, landing_with_texts(2, MANY));
  }

  /// Both landings are refused, each with its own refusal, and no row of either is left: putting the first
  /// one's back asks the engine for nothing of `peer`'s. The sync and the landing after them are served,
  /// and the store opened again lists that landing alone, with no byte past it left to clear.
  fn assert_refused_peer_bricks_nobody(sizing: Sizing, peer: Request) {
    let dir = ScratchDir::new("group-peer-journal");
    let mut store = open_store_sized(dir.path(), sizing);
    let rows = store.raw_rows().unwrap();
    store.fail_next_syncs(1);
    let refused = Script::of(vec![landing(1), peer]).serve(&mut store);
    assert_flush_refused(&refused[0]);
    assert!(matches!(refused[1], Err(StoreError::Engine(_))));
    let served = Script::of(vec![Request::Sync]).serve(&mut store);
    assert!(
      served[0].is_ok(),
      "the disk is well: {:?}",
      served[0].as_ref().err()
    );
    assert_eq!(store.raw_rows().unwrap(), rows, "no row of either");
    located(&Script::of(vec![landing(3)]).serve(&mut store)[0]);
    drop(store);

    let mut reopened = open_store_sized(dir.path(), sizing);
    assert_eq!(listed(&mut reopened), vec![3], "reopened");
    reopened.scrub().unwrap();
    reopened.sync().unwrap();
    assert_eq!(reopened.log_sync_barriers(), 0, "nothing left to clear");
  }

  /// W13.2-C2 R2 P1: Do: land a changeset and checkpoint it, refuse a commit group's shared flush and the
  /// one that makes its landings' going durable, and ask twice to forget the changeset, that flush refused
  /// once more the first time. Expect: the first is refused and forgets nothing; the second makes the
  /// going durable and forgets what it would have on a store that refused nothing; and the store opened
  /// again does not list the changeset.
  #[test]
  fn repro_forget_during_tail_owed_loses_checkpoint_on_retry() {
    let dirs = ["group-forget-owed", "group-forget-well"].map(ScratchDir::new);
    let [mut store, mut well] = dirs.each_ref().map(|dir| open_store(dir.path()));
    for store in [&mut store, &mut well] {
      located(&Script::of(vec![landing(1)]).serve(store)[0]);
      store.checkpoint().unwrap();
    }
    store.fail_next_syncs(3);
    for answer in Script::of(vec![landing(2), landing(3)]).serve(&mut store) {
      assert_flush_refused(&answer);
    }
    assert_flush_refused(&forget_first(&mut store));
    assert_eq!(
      listed(&mut store),
      vec![1],
      "a refused forget forgets nothing"
    );
    let [Ok(Reply::Count(retried)), Ok(Reply::Count(once))] =
      [forget_first(&mut store), forget_first(&mut well)]
    else {
      panic!("a forget refused again");
    };
    assert_eq!(retried, once, "rows changed");
    assert!(retried > 0 && !store.awaits_flush_retry());
    drop(store);
    assert_reopens_with(dirs[0].path(), &[]);
  }

  /// The answer to a request to forget landing 1.
  fn forget_first(store: &mut Store) -> Result<Reply, StoreError> {
    let mut answers = Script::of(vec![forget(1)]).serve(store);
    answers.remove(0)
  }

  /// W13.2-C2 (the W13.2-E R2 review's P1): Do: buffer landing 1 and hold landing 2 open in steps, the
  /// owner letting three requests wait; behind it ask landing 3, another repository's landing 3, landing
  /// 5, to forget 3, to forget 1, and landing 4; then commit landing 2. Expect: landing 3 alone is let
  /// go, no byte of it written; both forgets are served, though the queue was full, the second finding
  /// the changeset buffered before the open landing; landing 4 is refused for want of room; and the
  /// store, opened again too, lists what is left.
  #[test]
  fn owner_forget_waits_behind_an_open_landing_though_the_queue_is_full() {
    let dir = ScratchDir::new("forget-queue-full");
    let mut store = open_store(dir.path());
    let (_client, alive) = sync::channel(1).unwrap();
    let mut script = Script::of(forgets_behind_an_open_landing(alive));
    script.waiting = 3;
    let answers = script.serve(&mut store);
    let refusals: Vec<Option<&StoreError>> = answers.iter().map(|at| at.as_ref().err()).collect();
    assert!(
      matches!(
        &answers[3..],
        [
          Err(StoreError::NoLanding),
          Ok(Reply::Landed(_)),
          Ok(Reply::Landed(_)),
          Ok(Reply::Count(0)),
          Ok(Reply::Count(1..)),
          Err(StoreError::Held),
          Ok(Reply::Located(_)),
        ]
      ),
      "{refusals:?}"
    );
    let (open, next) = (located(&answers[9]), located(&answers[4]));
    assert_eq!(open.end(), next.offset, "landing 3 was never written");
    assert_eq!(listed(&mut store), vec![2, 5]);
    assert_eq!(listed_elsewhere(&mut store), vec![3]);
    drop(store);
    assert_reopens_with(dir.path(), &[2, 5]);
  }

  /// The requests [`owner_forget_waits_behind_an_open_landing_though_the_queue_is_full`] asks; `alive` is
  /// the open landing's liveness.
  fn forgets_behind_an_open_landing(alive: ChannelReceiver<()>) -> Vec<Request> {
    let header = Header {
      sections: 1,
      ..test_header(2)
    };
    let body = b"buffered".to_vec();
    vec![
      land(1, vec![(SectionKind::Record, body)], SyncPolicy::Buffered),
      Request::Begin { header, alive },
      Request::Section {
        landing: 0,
        kind: SectionKind::Record,
        len: 0,
      },
      landing(3),
      landing_elsewhere(3),
      landing(5),
      forget(3),
      forget(1),
      landing(4),
      Request::Commit {
        landing: 0,
        sync: SyncPolicy::Sync,
      },
    ]
  }

  /// A request to forget [`REPOSITORY`]'s changeset `sequence`.
  fn forget(sequence: u64) -> Request {
    Request::Forget {
      repository: REPOSITORY,
      sequence,
    }
  }

  /// A store's rows, but for its own seal and grant, and a changeset's and the anchor's by key alone:
  /// they name a record's identity, which its store's seal and what was durable when it was written
  /// go into.
  fn rows_whatever_the_store(store: &mut Store) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut rows = store.raw_rows().unwrap();
    rows.retain(|(key, _)| !matches!(key.first(), Some(b'S' | b'G')));
    for (key, value) in &mut rows {
      if matches!(key.first(), Some(b'C' | b'A')) {
        value.clear();
      }
    }
    rows
  }

  /// W13.2-C2 R1 P0 1: Do: land the same changesets as one group and one at a time: texts, a payload a
  /// later landing and another repository keep too, and a sequence landed again over itself. Expect:
  /// the same rows either way, and both stores scrub clean.
  #[test]
  fn owner_group_commit_leaves_the_rows_landings_one_at_a_time_do() {
    let shared = |sequence| {
      let parts = vec![(SectionKind::Payload, text_of(1))];
      land(sequence, parts, SyncPolicy::Sync)
    };
    let elsewhere = || Request::Land {
      header: Header {
        repository: REPOSITORY + 1,
        ..test_header(1)
      },
      parts: vec![(SectionKind::Payload, text_of(2))],
      sync: SyncPolicy::Sync,
    };
    let landings = || {
      let (first, _) = landing_with_text(1);
      let (second, _) = landing_with_text(2);
      let (again, _) = landing_with_text(1);
      vec![
        first,
        second,
        shared(3),
        elsewhere(),
        again,
        shared(2),
        landing_with_texts(4, 40),
      ]
    };
    let dirs = ["group-together", "group-apart"].map(ScratchDir::new);
    let [mut together, mut apart] = dirs.each_ref().map(|dir| open_store(dir.path()));
    let flushes = together.log_sync_barriers();
    let answers = Script::of(landings()).serve(&mut together);
    assert_eq!(together.log_sync_barriers() - flushes, 1);
    assert!(answers.iter().all(Result::is_ok));
    for request in landings() {
      located(&Script::of(vec![request]).serve(&mut apart)[0]);
    }
    let rows = rows_whatever_the_store(&mut together);
    assert_eq!(rows, rows_whatever_the_store(&mut apart));
    assert!(rows.len() > 40, "the landings left their rows");
    together.scrub().unwrap();
    apart.scrub().unwrap();
  }

  /// W13.2-C2 R1 P0 2: Do: leave the store owing the engine a row it refuses, then one it takes, and ask
  /// a read, a landing and a sync of it each time, and a checkpoint and a scrub. Expect: all are refused
  /// while the row is owed, since what they would answer from, keep or vouch for is a refused landing's;
  /// and once the engine takes it, the row is back and all are served.
  #[test]
  fn owner_serves_nothing_from_rows_a_refused_group_left() {
    let dir = ScratchDir::new("group-rows-owed");
    let mut store = open_store(dir.path());
    located(&Script::of(vec![landing(1)]).serve(&mut store)[0]);
    let read = Request::Changesets {
      repository: REPOSITORY,
      from: 0,
      limit: ROOM,
    };
    let asked = |read| vec![read, landing(2), Request::Sync];

    let no_engine_takes = vec![b'T'; usize::from(u16::MAX) + 1];
    store.owe_row(&no_engine_takes, None);
    for answer in Script::of(asked(read)).serve(&mut store) {
      assert!(matches!(answer, Err(StoreError::Engine(_))), "while owed");
    }
    assert_neither_kept_nor_vouched_for(&mut store);
    assert!(finish_store(&mut store, "test").is_err());

    let (_, row) = landing_with_text(1);
    store.owe_row(&row, Some(b"as it was"));
    let read = Request::Changesets {
      repository: REPOSITORY,
      from: 0,
      limit: ROOM,
    };
    let answers = Script::of(asked(read)).serve(&mut store);
    assert!(answers.iter().all(Result::is_ok), "once taken");
    assert_eq!(listed(&mut store), vec![1, 2]);
    assert!(
      store
        .raw_rows()
        .unwrap()
        .contains(&(row, b"as it was".to_vec()))
    );
  }

  /// A store owing the engine a row takes no checkpoint and scrubs nothing clean.
  fn assert_neither_kept_nor_vouched_for(store: &mut Store) {
    for refused in [store.checkpoint(), store.scrub()] {
      assert!(matches!(refused, Err(StoreError::Engine(_))), "while owed");
    }
  }

  /// W13.2-C2 R1 P0 1: Do: buffer two landings of one repository, the first's rows refused, and one of
  /// another's, and sync; then, the damage gone, sync again. Expect: the first sync is refused, and the
  /// second landing waits for the first rather than land without it, while the other repository's is
  /// listed; the next applies both in order, as the store opened again does.
  #[test]
  fn owner_sync_never_applies_a_landing_past_its_repositorys_refused_one() {
    let dir = ScratchDir::new("group-buffered-order");
    let mut store = open_store(dir.path());
    let (first, damaged_row) = landing_with_text(1);
    store.set_raw_row(&damaged_row, Some(b"damaged")).unwrap();
    let buffered = [first, landing(2), landing_elsewhere(1)].map(|request| match request {
      Request::Land { header, parts, .. } => Request::Land {
        header,
        parts,
        sync: SyncPolicy::Buffered,
      },
      other => other,
    });
    let answers = Script::of(buffered.into()).serve(&mut store);
    assert!(answers.iter().all(Result::is_ok), "buffered");
    assert!(matches!(store.sync(), Err(StoreError::BadRow)));
    assert_eq!(listed(&mut store), Vec::<u64>::new());
    assert_eq!(listed_elsewhere(&mut store), vec![1]);

    store.set_raw_row(&damaged_row, None).unwrap();
    store.sync().unwrap();
    assert_eq!(listed(&mut store), vec![1, 2]);
    finish_store(&mut store, "test").unwrap();
    drop(store);
    assert_reopens_with(dir.path(), &[1, 2]);
  }

  /// W13.2-C2: Do: buffer a landing whose rows the engine then refuses, and behind it ask a landing of
  /// its repository, one of another repository and a sync, all at once and then one at a time.
  /// Expect: its repository's landing and the sync are refused, since the buffered landing's own
  /// client was answered before any flush and they answer for it; the other repository's landing is
  /// not, and no checkpoint passes the buffered one for it. The refused landing is never listed: not
  /// then, and not once the damage is gone and a sync applies the buffered one, nor by the store opened
  /// again.
  #[test]
  fn owner_group_commit_buffered_refusal_is_owed_to_its_own_repository() {
    for together in [true, false] {
      let dir = ScratchDir::new("group-owed");
      let mut store = open_store(dir.path());
      let (refused, damaged_row) = landing_with_text(1);
      store.set_raw_row(&damaged_row, Some(b"damaged")).unwrap();
      let Request::Land { header, parts, .. } = refused else {
        panic!("a landing");
      };
      let buffered = Request::Land {
        header,
        parts,
        sync: SyncPolicy::Buffered,
      };
      let requests = vec![buffered, landing(2), landing_elsewhere(1), Request::Sync];
      let answers: Vec<Result<Reply, StoreError>> = if together {
        Script::of(requests).serve(&mut store)
      } else {
        let alone = requests
          .into_iter()
          .map(|request| Script::of(vec![request]));
        alone.flat_map(|script| script.serve(&mut store)).collect()
      };
      assert!(
        matches!(
          &answers[..],
          [
            Ok(_),
            Err(StoreError::BadRow),
            Ok(_),
            Err(StoreError::BadRow)
          ]
        ),
        "together {together}"
      );
      assert_eq!(listed(&mut store), Vec::<u64>::new(), "together {together}");
      assert_eq!(listed_elsewhere(&mut store), vec![1], "together {together}");
      assert!(matches!(store.checkpoint(), Err(StoreError::BadRow)));

      store.set_raw_row(&damaged_row, None).unwrap();
      store.sync().unwrap();
      assert_eq!(listed(&mut store), vec![1], "only what was answered");
      finish_store(&mut store, "test").unwrap();
      drop(store);
      assert_reopens_with(dir.path(), &[1]);
    }
  }
}
