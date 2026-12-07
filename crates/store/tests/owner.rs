//! The store's owner thread, reached from a shard's task (A-767 item 4): landings answered once durable, changesets
//! and pieces read back, and a stop that checkpoints, so a new owner finds every row. Real directories in the build
//! output (`CARGO_TARGET_TMPDIR`), never `/tmp` (R1).
#![cfg(unix)]
#![allow(
  clippy::unwrap_used,
  clippy::disallowed_methods,
  clippy::indexing_slicing
)]

use std::path::{Path, PathBuf};

use slates_land::store_root::{StoreGrant, StoreRoot};
use slates_rt::runtime::{LocalRuntime, RuntimeConfig};
use slates_store::log::{Header, SectionKind, Tool};
use slates_store::owner::StoreOwner;
use slates_store::store::{Sizing, Store};

fn scratch(name: &str) -> PathBuf {
  let dir =
    Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("owner-{name}-{}", std::process::id()));
  let _ = std::fs::remove_dir_all(&dir);
  std::fs::create_dir_all(&dir).unwrap();
  dir.canonicalize().unwrap()
}

/// Shape: a test's store as the daemon sizes it (`slates_api`'s `store_sizing`): a memtable of one trunk node, eight
/// 64 KiB extents (512 KiB), 1 GiB of disk.
fn start(dir: &Path) -> StoreOwner {
  start_spinning(dir, 0)
}

/// [`start`], its owner spinning at most `spin_cap_ns` for work before it parks.
fn start_spinning(dir: &Path, spin_cap_ns: u64) -> StoreOwner {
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
  StoreOwner::start(
    StoreRoot::open(dir, &grant).unwrap(),
    sizing,
    (16, spin_cap_ns),
  )
  .unwrap()
}

/// Shape: one shard, a few tasks.
fn runtime() -> LocalRuntime {
  runtime_spinning(0)
}

/// [`runtime`], its shard spinning `spin_ns` for work before it parks, as a daemon's shard does while a client is active:
/// an asker that parks on every answer takes a wake of its own between its asks, as long as the owner's, so its asks
/// are never back to back.
fn runtime_spinning(spin_ns: u64) -> LocalRuntime {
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
    spin_ns,
    wake_tracking: None,
  })
  .unwrap()
}

fn header(sequence: u64) -> Header {
  Header {
    tool: Tool::Mercurial,
    repository: 11,
    sequence,
    judged_over: sequence.saturating_sub(1),
    grant: 1,
    work: sequence,
    time_ns: sequence,
    sections: 0,
  }
}

/// Do: from a shard's task, land two changesets through the owner, list them, read a payload back by identity a piece
/// at a time; stop the owner; start a new one and read again. Expect: both landed in order, the payload's bytes, and
/// the same after the restart (the stop's checkpoint and the log).
#[test]
fn a_shard_lands_and_reads_through_the_owner_across_a_restart() {
  let dir = scratch("restart");
  let payload: Vec<u8> = (0..200_000u32).map(|at| (at % 251) as u8).collect();
  let identity = *blake3::hash(&payload).as_bytes();
  let len = payload.len() as u64;
  let owner = start(&dir);
  let handle = owner.handle();
  let runtime = runtime();
  let to_land = payload.clone();
  let (first, listed, read) = runtime
    .block_on(async move {
      let first = handle
        .land(
          header(1),
          vec![
            (SectionKind::Record, b"heads".to_vec()),
            (SectionKind::Payload, to_land),
          ],
        )
        .await
        .unwrap();
      handle
        .land(header(2), vec![(SectionKind::Record, b"more".to_vec())])
        .await
        .unwrap();
      let listed = handle.changesets(11, 0, 10).await.unwrap();
      let mut read = Vec::new();
      while (read.len() as u64) < len {
        read.extend(
          handle
            .piece(identity, len, read.len() as u64)
            .await
            .unwrap()
            .unwrap(),
        );
      }
      // A replay's reading: the first changeset's sections, its record inline, its payload by place a piece at a time.
      let sections = handle.sections(listed[0]).await.unwrap();
      assert_eq!(sections.len(), 2);
      assert_eq!(sections[0].section.kind, SectionKind::Record);
      assert_eq!(sections[0].inline.as_deref(), Some(&b"heads"[..]));
      assert_eq!(sections[1].section.kind, SectionKind::Payload);
      assert!(
        sections[1].inline.is_none(),
        "a payload past one piece is read by its place"
      );
      let mut by_place = Vec::new();
      let payload = sections[1].section;
      while (by_place.len() as u64) < payload.len {
        let at = payload.offset + by_place.len() as u64;
        by_place.extend(
          handle
            .read(at, payload.len - by_place.len() as u64)
            .await
            .unwrap(),
        );
      }
      assert_eq!(by_place, read, "the same bytes by place as by identity");
      (first, listed, read)
    })
    .unwrap();
  assert_eq!(
    listed.iter().map(|row| row.sequence).collect::<Vec<_>>(),
    [1, 2]
  );
  assert_eq!(listed[0].identity, first.identity);
  assert_eq!(read, payload);
  owner.stop().unwrap();

  let owner = start(&dir);
  let handle = owner.handle();
  let again = runtime
    .block_on(async move {
      let listed = handle.changesets(11, 0, 10).await.unwrap();
      let head = handle.piece(identity, len, 0).await.unwrap().unwrap();
      (listed.len(), head)
    })
    .unwrap();
  assert_eq!(again.0, 2);
  assert_eq!(again.1, payload[..again.1.len()]);
  owner.stop().unwrap();
}

/// A hunk replacing `start..end` of the base with `data` (Mercurial's `mpatch` form, the store's one edit form).
fn hunk(start: u32, end: u32, data: &[u8]) -> Vec<u8> {
  [
    start.to_be_bytes().as_slice(),
    &end.to_be_bytes(),
    &u32::try_from(data.len()).unwrap().to_be_bytes(),
    data,
  ]
  .concat()
}

/// A-645 on A-767 through the node's store (main's order of 2026-11-20 19:50: red first on the real store). Do: land a
/// path's whole and three edits as four changesets through a shard's handle, each with its payload and `Texts` section;
/// read its first and second versions back through the handle a piece at a time, and its history; restart the owner
/// (its rows recovered from the log) and read again. Expect: each version's bytes, the history in order, both times.
#[test]
fn a_shard_reads_an_old_file_revision_through_the_owner_across_a_restart() {
  use slates_store::texts::{self, Place, TextEntry};
  let dir = scratch("texts");
  let mut versions: Vec<Vec<u8>> = vec![(0..150_000u32).map(|at| (at % 241) as u8).collect()];
  let mut changesets: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
  for sequence in 1..=4u64 {
    let (payload, base) = if sequence == 1 {
      (versions[0].clone(), None)
    } else {
      let before = versions.last().unwrap().clone();
      let at = u32::try_from((sequence - 1) * 40_000 + 3).unwrap();
      let data = [u8::try_from(sequence).unwrap(); 16];
      let mut text = before.clone();
      text[at as usize..at as usize + 16].copy_from_slice(&data);
      versions.push(text);
      (
        hunk(at, at + 16, &data),
        Some(*blake3::hash(&before).as_bytes()),
      )
    };
    let text = versions.last().unwrap();
    let entry = TextEntry {
      path: b"big.bin".to_vec(),
      tool_id: Vec::new(),
      text: *blake3::hash(text).as_bytes(),
      len: text.len() as u64,
      base,
      place: Place {
        payload: *blake3::hash(&payload).as_bytes(),
        offset: 0,
        len: payload.len() as u64,
      },
      form: slates_store::texts::Form::Raw,
    };
    changesets.push((payload, texts::encode(&[entry])));
  }
  let read_back = |handle: slates_store::owner::StoreHandle, wanted: Vec<Vec<u8>>| async move {
    let mut read = Vec::new();
    for text in &wanted {
      let identity = *blake3::hash(text).as_bytes();
      let mut bytes = Vec::new();
      loop {
        let piece = handle
          .text(11, identity, bytes.len() as u64)
          .await
          .unwrap()
          .expect("a landed text");
        if piece.is_empty() {
          break;
        }
        bytes.extend(piece);
      }
      read.push(bytes);
    }
    let history = handle
      .path_texts(11, b"big.bin".to_vec(), 0, 10)
      .await
      .unwrap();
    (
      read,
      history
        .into_iter()
        .map(|(sequence, _)| sequence)
        .collect::<Vec<_>>(),
    )
  };
  let owner = start(&dir);
  let handle = owner.handle();
  let runtime = runtime();
  let wanted = vec![versions[0].clone(), versions[1].clone()];
  let first = runtime
    .block_on({
      let wanted = wanted.clone();
      async move {
        for (sequence, (payload, section)) in (1u64..).zip(changesets) {
          handle
            .land(
              header(sequence),
              vec![
                (SectionKind::Payload, payload),
                (SectionKind::Texts, section),
              ],
            )
            .await
            .unwrap();
        }
        read_back(handle, wanted).await
      }
    })
    .unwrap();
  assert_eq!(first, (wanted.clone(), vec![1, 2, 3, 4]));
  owner.stop().unwrap();
  let owner = start(&dir);
  let handle = owner.handle();
  let again = runtime.block_on(read_back(handle, wanted.clone())).unwrap();
  assert_eq!(
    again,
    (wanted, vec![1, 2, 3, 4]),
    "the same after the owner's restart"
  );
  owner.stop().unwrap();
  let _ = std::fs::remove_dir_all(&dir);
}

/// The sliced landing (A-767; promised to w-svn for an import as one changeset). Do: open a sliced landing and, while
/// it is open, land another changeset whole from a second task and list the changesets; send the first's record and its
/// 200,000-byte payload one piece a part, and commit. Then open a third, write part of it and let it go; land a fourth
/// whole. Then open a fifth and send a part past one piece. Restart the owner. Expect: nothing listed while the first is
/// open and the whole landing unanswered until the commit, then landed after it; the payload read back by identity; the
/// dropped third never listed and the fourth landed; the oversized part refused and its landing gone; the same list
/// after the restart.
#[test]
fn a_changeset_lands_in_parts_alone_and_a_dropped_one_leaves_nothing() {
  use slates_rt::futures::{join, spawn, yield_now};
  use slates_store::owner::OwnerError;
  use slates_store::store::{PIECE_BYTES, StoreError};
  let dir = scratch("sliced");
  let payload: Vec<u8> = (0..200_000u32).map(|at| (at % 239) as u8).collect();
  let identity = *blake3::hash(&payload).as_bytes();
  let len = payload.len() as u64;
  let owner = start(&dir);
  let handle = owner.handle();
  let runtime = runtime();
  let to_land = payload.clone();
  let listed = runtime
    .block_on(async move {
      let mut first = handle
        .begin(Header {
          sections: 2,
          ..header(1)
        })
        .await
        .unwrap();
      let (sent, mut whole) = slates_rt::sync::channel(1).unwrap();
      let other = handle.clone();
      let task = spawn(async move {
        let landed = other
          .land(header(2), vec![(SectionKind::Record, b"whole".to_vec())])
          .await;
        let _ = sent.try_send(landed);
      })
      .unwrap();
      yield_now().await;
      assert!(
        handle.changesets(11, 0, 10).await.unwrap().is_empty(),
        "nothing is visible while a landing is open"
      );
      assert!(
        whole.try_recv().unwrap().is_none(),
        "a whole landing waits for the open one"
      );
      first.section(SectionKind::Record, 5).await.unwrap();
      first.part(b"heads".to_vec()).await.unwrap();
      first.section(SectionKind::Payload, len).await.unwrap();
      for part in to_land.chunks(PIECE_BYTES) {
        first.part(part.to_vec()).await.unwrap();
      }
      let first = first.commit().await.unwrap();
      join(task).await.unwrap();
      let second = whole.recv().await.unwrap().unwrap();
      assert!(second.offset > first.offset, "the held landing lands after");
      let mut read = Vec::new();
      while (read.len() as u64) < len {
        read.extend(
          handle
            .piece(identity, len, read.len() as u64)
            .await
            .unwrap()
            .unwrap(),
        );
      }
      assert_eq!(read, to_land, "the payload by identity");

      let mut dropped = handle
        .begin(Header {
          sections: 1,
          ..header(3)
        })
        .await
        .unwrap();
      dropped.section(SectionKind::Record, 100).await.unwrap();
      dropped.part(vec![3; 50]).await.unwrap();
      drop(dropped);
      handle
        .land(header(4), vec![(SectionKind::Record, b"after".to_vec())])
        .await
        .unwrap();

      let mut oversized = handle
        .begin(Header {
          sections: 1,
          ..header(5)
        })
        .await
        .unwrap();
      let past = PIECE_BYTES + 1;
      oversized
        .section(SectionKind::Payload, past as u64)
        .await
        .unwrap();
      assert!(matches!(
        oversized.part(vec![5; past]).await,
        Err(OwnerError::Store(StoreError::Sizing(_)))
      ));
      assert!(matches!(
        oversized.commit().await,
        Err(OwnerError::Store(StoreError::NoLanding))
      ));
      handle.changesets(11, 0, 10).await.unwrap()
    })
    .unwrap();
  let sequences = |rows: &[slates_store::store::Changeset]| {
    rows.iter().map(|row| row.sequence).collect::<Vec<_>>()
  };
  assert_eq!(sequences(&listed), [1, 2, 4]);
  owner.stop().unwrap();

  let owner = start(&dir);
  let handle = owner.handle();
  let again = runtime
    .block_on(async move {
      let listed = handle.changesets(11, 0, 10).await.unwrap();
      let head = handle.piece(identity, len, 0).await.unwrap().unwrap();
      (listed, head)
    })
    .unwrap();
  assert_eq!(sequences(&again.0), [1, 2, 4]);
  assert_eq!(again.1, payload[..again.1.len()]);
  owner.stop().unwrap();
}

/// P7's finding (2), main 01a20182's routing of 2026-11-22 00:57 (a sliced landing took a fresh `Vec` a part, each
/// part's bytes copied into it: the import's churn of sub-1 MiB blocks the system allocator keeps). Do: open a sliced
/// landing and send a 200,000-byte payload a piece at a time through one buffer, filling again the buffer each part
/// gives back; commit; read the payload back by identity. Expect: every part answered with the same buffer (its
/// allocation, its capacity kept) emptied for the next piece, never a new one; the payload landed whole.
#[test]
fn a_sliced_landings_part_gives_its_buffer_back_to_be_filled_again() {
  use slates_store::store::PIECE_BYTES;
  let dir = scratch("sliced-buffer");
  let payload: Vec<u8> = (0..200_000u32).map(|at| (at % 241) as u8).collect();
  let identity = *blake3::hash(&payload).as_bytes();
  let len = payload.len() as u64;
  let owner = start(&dir);
  let handle = owner.handle();
  let runtime = runtime();
  let to_land = payload.clone();
  let (kept, read) = runtime
    .block_on(async move {
      let mut landing = handle
        .begin(Header {
          sections: 1,
          ..header(1)
        })
        .await
        .unwrap();
      landing.section(SectionKind::Payload, len).await.unwrap();
      let mut buffer = Vec::with_capacity(PIECE_BYTES);
      let (at, capacity) = (buffer.as_ptr(), buffer.capacity());
      let mut kept = true;
      for piece in to_land.chunks(PIECE_BYTES) {
        buffer.extend_from_slice(piece);
        buffer = landing.part(buffer).await.unwrap();
        kept &= buffer.as_ptr() == at && buffer.capacity() == capacity && buffer.is_empty();
      }
      landing.commit().await.unwrap();
      let mut read = Vec::new();
      while (read.len() as u64) < len {
        read.extend(
          handle
            .piece(identity, len, read.len() as u64)
            .await
            .unwrap()
            .unwrap(),
        );
      }
      (kept, read)
    })
    .unwrap();
  assert_eq!((kept, read == payload), (true, true));
  owner.stop().unwrap();
}

/// Goal 93, jupiter's red (w-k90-win, 2026-11-21: the owner thread gone with no word, every `repository create` answered
/// `Overloaded`). Do: start an owner on a sizing the engine refuses (no memory, no disk), so its store cannot open; from a
/// shard's task land a changeset and list changesets through it. Expect: each answered the store's own refusal, saying
/// it could not be opened and why (here the sizing), never `Gone`; and the owner's stop answers the open's error.
#[test]
fn an_owner_whose_store_cannot_open_answers_every_request_why() {
  let dir = scratch("unopened");
  let grant = StoreGrant {
    repository: 1,
    target: StoreRoot::identify(&dir).unwrap(),
    issued_ns: 0,
  };
  let refused = Sizing {
    memory: 0,
    disk: 0,
    extent_bytes: 64 << 10,
    fanout: 8,
  };
  let owner = StoreOwner::start(StoreRoot::open(&dir, &grant).unwrap(), refused, (16, 0)).unwrap();
  let handle = owner.handle();
  let runtime = runtime();
  let (landed, listed) = runtime
    .block_on(async move {
      let landed = handle
        .land(header(1), vec![(SectionKind::Record, b"heads".to_vec())])
        .await
        .map(|_| ())
        .map_err(|error| error.to_string());
      let listed = handle
        .changesets(11, 0, 10)
        .await
        .map(|_| ())
        .map_err(|error| error.to_string());
      (landed, listed)
    })
    .unwrap();
  for (what, answer) in [("the landing", landed), ("the listing", listed)] {
    let reason = answer.expect_err(what);
    assert!(
      reason.contains("could not be opened") && reason.contains("sizing"),
      "{what} answered the store's own refusal: {reason}"
    );
  }
  assert!(owner.stop().is_err(), "the stop answers the open's error");
}

/// Main 01a20182's ruling of 2026-11-22 12:00 (an abandoned run's rows forgotten at its abandonment). Do: from a shard's
/// task, land two changesets through the owner, forget the first, forget it again; stop the owner and start a new one.
/// Expect the first forgetting to forget rows and the second none; the owner then listing only the second changeset,
/// the first's payload unread; and the same after the restart.
#[test]
fn a_changeset_forgotten_through_the_owner_stays_forgotten_across_a_restart() {
  let dir = scratch("forget");
  let payload = b"an abandoned segment's payload".to_vec();
  let identity = *blake3::hash(&payload).as_bytes();
  let len = payload.len() as u64;
  let owner = start(&dir);
  let handle = owner.handle();
  let runtime = runtime();
  let (forgot, again, listed, read) = runtime
    .block_on(async move {
      handle
        .land(
          header(1),
          vec![
            (SectionKind::Record, b"segment".to_vec()),
            (SectionKind::Payload, payload),
          ],
        )
        .await
        .unwrap();
      handle
        .land(header(2), vec![(SectionKind::Record, b"named".to_vec())])
        .await
        .unwrap();
      let forgot = handle.forget(11, 1).await.unwrap();
      let again = handle.forget(11, 1).await.unwrap();
      let listed = handle.changesets(11, 0, 10).await.unwrap();
      let read = handle.piece(identity, len, 0).await.unwrap();
      (forgot, again, listed, read)
    })
    .unwrap();
  assert!(forgot >= 2, "{forgot} rows forgotten");
  assert_eq!(again, 0);
  assert_eq!(
    listed.iter().map(|row| row.sequence).collect::<Vec<_>>(),
    [2]
  );
  assert_eq!(read, None);
  owner.stop().unwrap();
  let owner = start(&dir);
  let handle = owner.handle();
  let (listed, read) = runtime
    .block_on(async move {
      (
        handle.changesets(11, 0, 10).await.unwrap(),
        handle.piece(identity, len, 0).await.unwrap(),
      )
    })
    .unwrap();
  assert_eq!(
    listed.iter().map(|row| row.sequence).collect::<Vec<_>>(),
    [2]
  );
  assert_eq!(read, None);
  owner.stop().unwrap();
}

/// Shape: how long the test waits for a stop before it calls the stop blind: far past the checkpoint of one row on a
/// loaded machine, short of a test that hangs (the fleet test that met this joined for 75 minutes).
const STOP_PATIENCE: std::time::Duration = std::time::Duration::from_secs(60);

/// The owner's stop with a handle still held (main 01a20182's ruling of 2026-11-23: a blind join is a bug; the fleet's
/// `GitFleet::stop_store` joined for 75 minutes, its sample in `StoreOwner::stop` waiting on a daemon's handle). Do: land
/// a changeset through the owner, keep a handle, stop the owner on a plain thread, as the daemon does after its shards
/// stop; then ask through the kept handle; start a new owner. Expect: the stop answers within [`STOP_PATIENCE`], Ok (its
/// checkpoint written); the kept handle's request refused `Gone`; the new owner lists the changeset. Failing first: the
/// stop joined an owner that ends only once every handle is gone, and never answered.
#[test]
fn a_stop_with_a_handle_still_held_ends_the_owner_and_the_handle_is_refused_gone() {
  let dir = scratch("stop-held");
  let owner = start(&dir);
  let kept = owner.handle();
  let handle = owner.handle();
  let runtime = runtime();
  runtime
    .block_on(async move {
      handle
        .land(header(1), vec![(SectionKind::Record, b"heads".to_vec())])
        .await
        .unwrap();
    })
    .unwrap();
  let (stopped, answered) = std::sync::mpsc::channel();
  let stopper = std::thread::spawn(move || {
    let _ = stopped.send(owner.stop().map_err(|error| error.to_string()));
  });
  let outcome = answered.recv_timeout(STOP_PATIENCE);
  assert_eq!(
    outcome,
    Ok(Ok(())),
    "the stop answered while a handle was held, its checkpoint written"
  );
  stopper.join().unwrap();
  let refused = runtime
    .block_on(async move { kept.changesets(11, 0, 10).await.map(|rows| rows.len()) })
    .unwrap();
  assert!(
    matches!(refused, Err(slates_store::owner::OwnerError::Gone)),
    "the kept handle's request after the stop: {refused:?}"
  );
  let owner = start(&dir);
  let handle = owner.handle();
  let listed = runtime
    .block_on(async move { handle.changesets(11, 0, 10).await.unwrap().len() })
    .unwrap();
  assert_eq!(listed, 1, "the changeset landed before the stop");
  owner.stop().unwrap();
}

/// Concurrent reads past the owner channel's immediate capacity wait asynchronously for room instead
/// of failing `OwnerError::Busy` mid-stream (found at 10,000 concurrent hg getbundle-inc clients).
/// Do: start an owner with channel capacity 1 and waiter capacity 8, land one changeset, then spawn
/// 6 concurrent read tasks over one runtime. Expect: every read succeeds and returns the landed
/// changeset (zero `OwnerError::Busy`).
#[test]
fn concurrent_reads_past_channel_capacity_wait_instead_of_failing_busy() {
  use slates_rt::futures::{join, spawn};
  let dir = scratch("read-waiters");
  let grant = StoreGrant {
    repository: 1,
    target: StoreRoot::identify(&dir).unwrap(),
    issued_ns: 0,
  };
  let sizing = Sizing {
    memory: 512 << 10,
    disk: 1 << 30,
    extent_bytes: 64 << 10,
    fanout: 8,
  };
  // Capacity 1 in the channel, 8 async waiters: 6 concurrent reads exceed capacity 1 and must wait.
  let owner =
    StoreOwner::start_with_waiters(StoreRoot::open(&dir, &grant).unwrap(), sizing, (1, 0), 8)
      .unwrap();
  let handle = owner.handle();
  let runtime = runtime();
  let counts = runtime
    .block_on(async move {
      handle
        .land(header(1), vec![(SectionKind::Record, b"heads".to_vec())])
        .await
        .unwrap();
      let (tx, rx) = std::sync::mpsc::channel();
      let mut tasks = Vec::new();
      for _ in 0..6 {
        let reader = handle.clone();
        let reply = tx.clone();
        tasks.push(
          spawn(async move {
            let res = reader.changesets(11, 0, 10).await.map(|rows| rows.len());
            let _ = reply.send(res);
          })
          .unwrap(),
        );
      }
      drop(tx);
      for task in tasks {
        join(task).await.unwrap();
      }
      rx.into_iter().collect::<Vec<_>>()
    })
    .unwrap();
  assert_eq!(counts.len(), 6);
  for result in &counts {
    assert_eq!(
      result.as_ref().ok().copied(),
      Some(1),
      "read result: {result:?}"
    );
  }
  owner.stop().unwrap();
  let _ = std::fs::remove_dir_all(&dir);
}

/// Goal 93 (main's order of 2026-11-25: hg's 57k clone waited 121.35 s on 6,232 store asks, the bulk of the clone, its
/// parts unknown). Do: from a shard's task, land a changeset, then read its payload back by places, a batch an ask, as a
/// stream does; take the thread's read waits twice. Expect: every read ask counted, the landing not; each part (queued
/// behind other work, the owner's wake, its service, its disk reads, the hop back) summing to the whole wait, nanosecond
/// for nanosecond; the disk's share moved by the reads (non-vacuity); none left after the take.
#[test]
fn a_reads_wait_on_the_owner_is_split_into_parts_that_sum_to_it() {
  let dir = scratch("waits");
  let payload: Vec<u8> = (0..200_000u32).map(|at| (at % 251) as u8).collect();
  let identity = *blake3::hash(&payload).as_bytes();
  let owner = start(&dir);
  let handle = owner.handle();
  let runtime = runtime();
  let (read, waits, left) = runtime
    .block_on(async move {
      handle
        .land(header(1), vec![(SectionKind::Payload, payload)])
        .await
        .unwrap();
      let mut read = Vec::new();
      for offset in (0..200_000u64).step_by(50_000) {
        let place = slates_store::texts::Place {
          payload: identity,
          offset,
          len: 50_000,
        };
        read.extend(handle.places(vec![place]).await.unwrap().concat());
      }
      (
        read,
        slates_store::owner::take_read_waits(),
        slates_store::owner::take_read_waits(),
      )
    })
    .unwrap();
  owner.stop().unwrap();
  assert_eq!(read.len(), 200_000, "the payload read back");
  assert_eq!(waits.asks, 4, "every read counted, the landing not");
  let parts = waits.behind_ns + waits.wake_ns + waits.serve_ns + waits.disk_ns + waits.back_ns;
  assert_eq!(
    parts, waits.total_ns,
    "the parts sum to the whole: {waits:?}"
  );
  assert!(waits.disk_ns > 0, "the reads' disk time counted: {waits:?}");
  assert!(waits.most_ns > 0 && waits.most_ns <= waits.total_ns);
  assert_eq!(left.asks, 0, "none left after the take");
}

/// Shape: the wake the spin tests seed their owners with, 2 ms: past every wake this machine measures, so back to back
/// every gap is within it, and an owner that spun to its seed apart would spin on every wait there.
const SPIN_CAP_NS: u64 = 2_000_000;

/// Shape: the reads of [`back_to_back_reads_are_met_and_their_waits_sum`], each one place of a landed payload.
const BACK_TO_BACK: u64 = 64;

/// [`BACK_TO_BACK`]-sized reads of a landed payload, one place each, asked `apart` after the last answer, through an
/// owner whose wake is seeded at `wake_seed_ns`: what they waited on.
fn reads_apart(
  name: &str,
  wake_seed_ns: u64,
  (count, apart): (u64, std::time::Duration),
) -> slates_store::owner::AskWaits {
  let dir = scratch(name);
  let payload: Vec<u8> = (0..65_536u32).map(|at| (at % 251) as u8).collect();
  let identity = *blake3::hash(&payload).as_bytes();
  let owner = start_spinning(&dir, wake_seed_ns);
  let handle = owner.handle();
  let waits = runtime_spinning(SPIN_CAP_NS)
    .block_on(async move {
      handle
        .land(header(1), vec![(SectionKind::Payload, payload)])
        .await
        .unwrap();
      // One read first, apart as the rest, so the owner has learned their gap (not its start's, before the landing)
      // when the counted reads begin.
      for at in 0..=count {
        if at == 1 {
          let _ = slates_store::owner::take_read_waits();
        }
        if !apart.is_zero() {
          // The asker idle between its asks, as a fetch whose shard serves others between turns.
          #[allow(clippy::disallowed_methods, reason = "a test spacing its asks")]
          std::thread::sleep(apart);
        }
        let place = slates_store::texts::Place {
          payload: identity,
          offset: (at % 64) * 1_024,
          len: 1_024,
        };
        handle.places(vec![place]).await.unwrap();
      }
      slates_store::owner::take_read_waits()
    })
    .unwrap();
  owner.stop().unwrap();
  let _ = std::fs::remove_dir_all(&dir);
  waits
}

/// Goal 93, main's order of 2026-11-25 (the 57k clone's store wait split into its parts). Do: read a landed payload by
/// [`BACK_TO_BACK`] places asked one after another, through an owner whose wake is seeded at [`SPIN_CAP_NS`], its asker
/// spinning as a shard does. Expect: every read answered and counted, the parts summing to the whole. Whether a read is met spinning follows the machine (a descheduled asker is a long gap,
/// which parks by the rule), so the decision itself is held over fixed histories in `owner/tests.rs`; here it spun 64
/// of 64 on the MacBook at load 30 in five runs of eight, and parked the rest.
#[test]
fn back_to_back_reads_are_met_and_their_waits_sum() {
  let met = reads_apart(
    "spin-back-to-back",
    SPIN_CAP_NS,
    (BACK_TO_BACK, std::time::Duration::ZERO),
  );
  assert_eq!(met.asks, BACK_TO_BACK);
  let parts = met.behind_ns + met.wake_ns + met.serve_ns + met.disk_ns + met.back_ns;
  assert_eq!(parts, met.total_ns);
  println!("owner spin, back to back: {met:?}");
}

/// Shape: the reads of [`reads_further_apart_than_a_wake_park_at_once`] and the time between them: 20 ms, past any wake
/// this machine has measured (1.36 ms under load 24 on the Studio), yet ten times [`SPIN_CAP_NS`], the seed.
const APART: (u64, std::time::Duration) = (16, std::time::Duration::from_millis(20));

/// Main's ruling of 2026-11-25 on the 57k split at 7a9cb385e (asks 12.7 ms apart, a wake 1.36 ms: a spin to a cap misses
/// nearly every time and burns the owner's CPU). Do: read [`APART`]'s count of places, each asked its time after the
/// last answer, through an owner seeded with a wake of [`SPIN_CAP_NS`]. Expect: every read met parked, none spinning, no
/// time spun: the gap predicted past a wake parks at once. Red before: the spin was the predicted gap capped at the seed,
/// 2 ms a wait spun for nothing.
#[test]
fn reads_further_apart_than_a_wake_park_at_once() {
  let parked = reads_apart("spin-apart", SPIN_CAP_NS, APART);
  assert_eq!(parked.asks, APART.0);
  assert_eq!(
    (parked.spin_hits, parked.spin_ns),
    (0, 0),
    "no read met spinning, no time spun: {parked:?}"
  );
  assert_eq!(parked.parks, APART.0, "every read met parked: {parked:?}");
  println!("owner spin, apart: {parked:?}");
}

/// Flips one bit at `offset` in `path` and flushes it to disk.
fn flip_bit(path: &Path, offset: u64, bit: u8) {
  use std::io::{Read, Seek, SeekFrom, Write};
  let mut file = std::fs::OpenOptions::new()
    .read(true)
    .write(true)
    .open(path)
    .unwrap();
  file.seek(SeekFrom::Start(offset)).unwrap();
  let mut byte = [0u8; 1];
  file.read_exact(&mut byte).unwrap();
  byte[0] ^= 1u8 << bit;
  file.seek(SeekFrom::Start(offset)).unwrap();
  file.write_all(&byte).unwrap();
  file.sync_all().unwrap();
}

/// Overwrites one byte at `offset` in `path` and flushes it to disk.
fn write_byte(path: &Path, offset: u64, value: u8) {
  use std::io::{Seek, SeekFrom, Write};
  let mut file = std::fs::OpenOptions::new()
    .read(true)
    .write(true)
    .open(path)
    .unwrap();
  file.seek(SeekFrom::Start(offset)).unwrap();
  file.write_all(&[value]).unwrap();
  file.sync_all().unwrap();
}

/// Round-5 Blocker 3 + Round-8 Blocker 2 (A-946): Do: land both an inline (`<= 64 KiB`) and a
/// multi-piece (`> 64 KiB`) `SectionKind::Record`, stop the owner (checkpointing `rows`), flip
/// 1 bit in each `Record` section body in `changesets`, restart the owner, and read both via
/// `StoreHandle::sections` and `StoreHandle::read_section`.
/// Expect: inline tampered `Record` refuses `OwnerError::Store(StoreError::Log(LogError::Corrupt))`
/// immediately inside `handle.sections`, and multi-piece tampered `Record` refuses `Corrupt`
/// inside `handle.read_section`.
#[test]
fn corrupt_checkpointed_record_section_is_refused_inline_and_multipiece() {
  use slates_store::log::LogError;
  use slates_store::owner::OwnerError;
  use slates_store::store::{LOG_FILE, PIECE_BYTES, StoreError};

  let dir = scratch("record-crc");
  let inline_msg = b"clean-audit-msg".to_vec();
  let multi_msg: Vec<u8> = (0..(2 * PIECE_BYTES + 123))
    .map(|at| u8::try_from((at * 17 + 3) % 251).unwrap())
    .collect();
  let runtime = runtime();

  let (inline_off, multi_off) = {
    let owner = start(&dir);
    let handle = owner.handle();
    let inline_bytes = inline_msg.clone();
    let multi_bytes = multi_msg.clone();
    let offsets = runtime
      .block_on(async move {
        handle
          .land(header(1), vec![(SectionKind::Record, inline_bytes.clone())])
          .await
          .unwrap();
        handle
          .land(header(2), vec![(SectionKind::Record, multi_bytes.clone())])
          .await
          .unwrap();
        let rows = handle.changesets(11, 1, 10).await.unwrap();
        let s1 = handle.sections(rows[0]).await.unwrap();
        let s2 = handle.sections(rows[1]).await.unwrap();
        assert_eq!(s1[0].inline.as_deref(), Some(inline_bytes.as_slice()));
        assert!(s2[0].inline.is_none());
        assert_eq!(
          handle.read_section(s2[0].clone()).await.unwrap(),
          multi_bytes
        );
        (s1[0].section.offset, s2[0].section.offset)
      })
      .unwrap();
    owner.stop().unwrap();
    offsets
  };

  let log_path = dir.join(LOG_FILE);
  flip_bit(&log_path, inline_off + 6, 1);
  flip_bit(
    &log_path,
    multi_off + u64::try_from(PIECE_BYTES + 55).unwrap(),
    2,
  );

  let owner = start(&dir);
  let handle = owner.handle();
  let (inline_res, multi_res) = runtime
    .block_on(async move {
      let rows = handle.changesets(11, 1, 10).await.unwrap();
      let inline_res = handle.sections(rows[0]).await;
      let multi_sections = handle.sections(rows[1]).await.unwrap();
      let multi_res = handle.read_section(multi_sections[0].clone()).await;
      (inline_res, multi_res)
    })
    .unwrap();
  assert!(
    matches!(
      inline_res,
      Err(OwnerError::Store(StoreError::Log(LogError::Corrupt(
        "a section's bytes"
      ))))
    ),
    "inline tampered Record must refuse Corrupt, got {inline_res:?}"
  );
  assert!(
    matches!(
      multi_res,
      Err(OwnerError::Store(StoreError::Log(LogError::Corrupt(
        "a section's bytes"
      ))))
    ),
    "multi-piece tampered Record must refuse Corrupt, got {multi_res:?}"
  );
  owner.stop().unwrap();
  let _ = std::fs::remove_dir_all(&dir);
}

/// A-946 (`S_TAG` closed section-head MAC): Do: land a changeset carrying an inline `Record`
/// followed by a multi-piece (`> PIECE_BYTES`) `Record`, stop the owner (checkpointing `rows`),
/// rewrite the second `Record`'s `S_KIND` byte with a 4-bit flip from `0x0F` (`Record`) to `0x55`
/// (`Work`), restart the owner, and call `StoreHandle::sections`.
///
/// Expect: `StoreHandle::sections` immediately refuses `OwnerError::Store(StoreError::Log(
/// LogError::Corrupt("a section's head")))` via `S_TAG` instead of silently classifying the
/// multi-piece `Record` as `Work` and dropping it.
#[test]
fn multipiece_record_skind_rewrite_refused_by_owner_sections() {
  use slates_store::log::{LogError, SECTION_HEAD_BYTES};
  use slates_store::owner::OwnerError;
  use slates_store::store::{LOG_FILE, PIECE_BYTES, StoreError};

  let dir = scratch("multipiece-record-skind-rewrite");
  let rec1 = b"record-one-inline".to_vec();
  let rec2: Vec<u8> = (0..(PIECE_BYTES + 1024))
    .map(|at| u8::try_from((at * 13 + 7) % 251).unwrap())
    .collect();
  let runtime = runtime();

  let rec2_head_off = {
    let owner = start(&dir);
    let handle = owner.handle();
    let off = runtime
      .block_on(async move {
        handle
          .land(
            header(1),
            vec![(SectionKind::Record, rec1), (SectionKind::Record, rec2)],
          )
          .await
          .unwrap();
        let rows = handle.changesets(11, 1, 10).await.unwrap();
        let secs = handle.sections(rows[0]).await.unwrap();
        assert_eq!(secs.len(), 2);
        assert!(secs[0].inline.is_some());
        assert!(secs[1].inline.is_none());
        secs[1].section.offset - u64::try_from(SECTION_HEAD_BYTES).unwrap()
      })
      .unwrap();
    owner.stop().unwrap();
    off
  };

  // 4-bit S_KIND rewrite: Record (0x0F) -> Work (0x55).
  write_byte(&dir.join(LOG_FILE), rec2_head_off, 0x55);

  let owner = start(&dir);
  let handle = owner.handle();
  let res = runtime
    .block_on(async move {
      let rows = handle.changesets(11, 1, 10).await.unwrap();
      handle.sections(rows[0]).await
    })
    .unwrap();
  assert!(
    matches!(
      res,
      Err(OwnerError::Store(StoreError::Log(LogError::Corrupt(
        "a section's head"
      ))))
    ),
    "multi-piece Record 0x0F->0x55 Work rewrite must fail S_TAG inside owner::sections_of, got {res:?}"
  );
  owner.stop().unwrap();
  let _ = std::fs::remove_dir_all(&dir);
}

/// A-946 (`StoreHandle::read_section` inline CRC boundary): Do: fetch a valid inline `SectionAt`
/// from `StoreHandle::sections`, tamper 1 byte inside its `inline` buffer, and pass it to
/// `StoreHandle::read_section`.
///
/// Expect: `StoreHandle::read_section` verifies `at.section.verify_bytes` on the inline path too
/// and refuses `OwnerError::Store(StoreError::Log(LogError::Corrupt("a section's bytes")))`.
#[test]
fn read_section_verifies_inline_bytes_at_boundary() {
  use slates_store::log::LogError;
  use slates_store::owner::OwnerError;
  use slates_store::store::StoreError;

  let dir = scratch("read-section-inline-boundary");
  let owner = start(&dir);
  let handle = owner.handle();
  let runtime = runtime();
  let (good, bad) = runtime
    .block_on(async move {
      handle
        .land(
          header(1),
          vec![(SectionKind::Record, b"valid-inline-record".to_vec())],
        )
        .await
        .unwrap();
      let rows = handle.changesets(11, 1, 10).await.unwrap();
      let mut at = handle.sections(rows[0]).await.unwrap().remove(0);
      let ok = handle.read_section(at.clone()).await.unwrap();
      if let Some(bytes) = at.inline.as_mut() {
        bytes[0] ^= 0x01;
      }
      let err = handle.read_section(at).await;
      (ok, err)
    })
    .unwrap();
  assert_eq!(good, b"valid-inline-record");
  assert!(
    matches!(
      bad,
      Err(OwnerError::Store(StoreError::Log(LogError::Corrupt(
        "a section's bytes"
      ))))
    ),
    "tampered inline SectionAt must refuse Corrupt at read_section boundary, got {bad:?}"
  );
  owner.stop().unwrap();
  let _ = std::fs::remove_dir_all(&dir);
}

/// Opens `dir` directly as a [`Store`], runs [`Store::scrub`], and returns `(durable_end, sequences)`
/// for repository 11 so owner tests verify recovery and durability strictly through observable APIs.
fn open_and_scrub_repo11(dir: &Path) -> (u64, Vec<u64>) {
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
  let mut store = Store::open(StoreRoot::open(dir, &grant).unwrap(), sizing).unwrap();
  store.scrub().unwrap();
  let seqs = store
    .changesets(11, 0, 10)
    .unwrap()
    .into_iter()
    .map(|row| row.sequence)
    .collect();
  (store.durable_end(), seqs)
}

/// S4 (A-904): Do: drive `StoreOwner` / `StoreHandle` / `SlicedLanding` with
/// `SlicedLanding::commit_buffered`, `StoreHandle::land_buffered`, `StoreHandle::sync` (including
/// a `sync()` submitted concurrently while a sliced landing is open), `StoreHandle::forget` on a
/// buffered landing, and `StoreHandle::buffered_landings_synced`, plus a trailing buffered landing
/// across clean `StoreOwner::stop`.
/// Expect: buffered landings stay invisible before `sync()`, become durable and readable after one
/// `sync()` with `buffered_landings_synced == 3`, the concurrent `sync()` waits cleanly until the
/// open sliced landing commits, `forget` of a buffered landing syncs+forgets without resurrection,
/// and clean `StoreOwner::stop()` syncs and checkpoints the trailing buffered landing so reopening
/// and `scrub()` recover `[1, 2, 3, 4]` intact and a subsequent append lands at `durable_end` and
/// survives another reopen and `scrub()`.
#[test]
fn s4_owner_buffered_sliced_and_whole_landings_sync_barrier_and_stop_fence() {
  let dir = scratch("s4-owner-buffered");
  let p1 = vec![0xA1u8; 4_096];
  let p2 = vec![0xB2u8; 8_192];
  let p3 = vec![0xC3u8; 2_048];
  let p_unsynced = vec![0xD4u8; 3_072];
  let id1 = *blake3::hash(&p1).as_bytes();
  let id2 = *blake3::hash(&p2).as_bytes();
  let id3 = *blake3::hash(&p3).as_bytes();
  let id_unsynced = *blake3::hash(&p_unsynced).as_bytes();

  let owner = start(&dir);
  let handle = owner.handle();
  let runtime = runtime();
  let (durable_end, synced_count) = runtime
    .block_on({
      let p1 = p1.clone();
      let p2 = p2.clone();
      let p3 = p3.clone();
      let p_unsynced = p_unsynced.clone();
      async move {
        // 1. SlicedLanding::commit_buffered
        let mut sliced = handle
          .begin(Header {
            sections: 1,
            ..header(1)
          })
          .await
          .unwrap();
        sliced
          .section(SectionKind::Payload, u64::try_from(p1.len()).unwrap())
          .await
          .unwrap();
        let _ = sliced.part(p1).await.unwrap();
        let r1 = sliced.commit_buffered().await.unwrap();
        assert_eq!(r1.flush_ns, 0);

        // 2. StoreHandle::land_buffered
        let _r2 = handle
          .land_buffered(header(2), vec![(SectionKind::Payload, p2)])
          .await
          .unwrap();

        // Still invisible in rows before sync().
        assert!(handle.changesets(11, 0, 10).await.unwrap().is_empty());
        assert_eq!(handle.buffered_landings_synced().await.unwrap(), 0);

        // 3. Open sliced landing 3, spawn concurrent handle.sync() while it is open (held in
        // Landings::hold_while_open), then commit_buffered() and await the held sync!
        let mut sliced3 = handle
          .begin(Header {
            sections: 1,
            ..header(3)
          })
          .await
          .unwrap();
        let (sync_tx, mut sync_rx) = slates_rt::sync::channel(1).unwrap();
        let sync_handle = handle.clone();
        let sync_task = slates_rt::futures::spawn(async move {
          let res = sync_handle.sync().await;
          let _ = sync_tx.try_send(res);
        })
        .unwrap();
        slates_rt::futures::yield_now().await;
        sliced3
          .section(SectionKind::Payload, u64::try_from(p3.len()).unwrap())
          .await
          .unwrap();
        let _ = sliced3.part(p3).await.unwrap();
        let r3 = sliced3.commit_buffered().await.unwrap();

        let durable_end = sync_rx.recv().await.unwrap().unwrap();
        slates_rt::futures::join(sync_task).await.unwrap();
        assert_eq!(durable_end, r3.end());
        let synced_count = handle.buffered_landings_synced().await.unwrap();
        assert_eq!(synced_count, 3);

        let rows = handle.changesets(11, 0, 10).await.unwrap();
        assert_eq!(
          rows.iter().map(|row| row.sequence).collect::<Vec<_>>(),
          vec![1, 2, 3]
        );
        assert_eq!(
          handle.piece(id1, 4_096, 0).await.unwrap().as_deref(),
          Some(&vec![0xA1u8; 4_096][..])
        );
        assert_eq!(
          handle.piece(id2, 8_192, 0).await.unwrap().as_deref(),
          Some(&vec![0xB2u8; 8_192][..])
        );
        assert_eq!(
          handle.piece(id3, 2_048, 0).await.unwrap().as_deref(),
          Some(&vec![0xC3u8; 2_048][..])
        );

        // 4. Forget of a buffered landing syncs+forgets cleanly without resurrection (B2).
        let _r_forgot = handle
          .land_buffered(header(99), vec![(SectionKind::Payload, vec![0xEEu8; 512])])
          .await
          .unwrap();
        assert!(handle.forget(11, 99).await.unwrap() > 0);
        let _ = handle.sync().await.unwrap();
        let seqs_after_forget: Vec<u64> = handle
          .changesets(11, 0, 10)
          .await
          .unwrap()
          .into_iter()
          .map(|row| row.sequence)
          .collect();
        assert_eq!(seqs_after_forget, vec![1, 2, 3]);

        // 5. Trailing buffered landing right before clean StoreOwner::stop() is synced+checkpointed (S2).
        let r4 = handle
          .land_buffered(header(4), vec![(SectionKind::Payload, p_unsynced)])
          .await
          .unwrap();
        (r4.end(), synced_count)
      }
    })
    .unwrap();
  assert_eq!(synced_count, 3);
  owner.stop().unwrap();

  // Clean stop synced and checkpointed seq=4: direct reopen + scrub must observe [1, 2, 3, 4] at
  // `durable_end`, and a subsequent append over the reopened owner must continue at `durable_end`
  // and survive another stop + reopen + scrub cleanly (R5).
  assert_eq!(open_and_scrub_repo11(&dir), (durable_end, vec![1, 2, 3, 4]));

  let p5 = vec![0xE5u8; 2_048];
  let id5 = *blake3::hash(&p5).as_bytes();
  let reopened = start(&dir);
  let handle = reopened.handle();
  let (seqs, p4_found, r5_offset, r5_end) = runtime
    .block_on({
      let p5 = p5.clone();
      async move {
        let rows = handle.changesets(11, 0, 10).await.unwrap();
        let seqs: Vec<u64> = rows.iter().map(|row| row.sequence).collect();
        let p4 = handle.piece(id_unsynced, 3_072, 0).await.unwrap();
        let r5 = handle
          .land(header(5), vec![(SectionKind::Payload, p5)])
          .await
          .unwrap();
        (seqs, p4, r5.offset, r5.end())
      }
    })
    .unwrap();
  assert_eq!(seqs, vec![1, 2, 3, 4]);
  assert_eq!(p4_found.as_deref(), Some(p_unsynced.as_slice()));
  assert_eq!(r5_offset, durable_end);
  reopened.stop().unwrap();

  assert_eq!(open_and_scrub_repo11(&dir), (r5_end, vec![1, 2, 3, 4, 5]));
  let reopened_again = start(&dir);
  let handle = reopened_again.handle();
  let (p4_again, p5_found) = runtime
    .block_on(async move {
      let p4 = handle.piece(id_unsynced, 3_072, 0).await.unwrap();
      let p5 = handle.piece(id5, 2_048, 0).await.unwrap();
      (p4, p5)
    })
    .unwrap();
  assert_eq!(p4_again.as_deref(), Some(p_unsynced.as_slice()));
  assert_eq!(p5_found.as_deref(), Some(p5.as_slice()));
  reopened_again.stop().unwrap();
  let _ = std::fs::remove_dir_all(&dir);
}
