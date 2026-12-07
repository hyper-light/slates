//! The kqueue driver (macOS, BSD): `EVFILT_USER` for kicks, `kevent64` (macOS) or `kevent` (BSD)
//! with a timeout for the wait [B: kqueue(2)]. macOS has no completion I/O, so sockets are driven
//! by readiness through the same `wait`.
//!
//! On macOS, two kernel costs dominated legacy `kevent` + `EV_ONESHOT` on Apple M5 Max
//! (measured 2026-12-07):
//! - A zero-timeout legacy `kevent(&zero)` slept 12–17 µs when no event was ready (A-218, g228);
//!   `kevent64` with `KEVENT_FLAG_IMMEDIATE` returns in ~150 ns (115x faster).
//! - `EV_ADD | EV_ONESHOT` allocates, attaches, delivers, detaches, and frees a kernel knote on
//!   every request (~11.9 µs N=1 blocking wake, ~640 ns/fd N=16 batch); `EV_ADD | EV_ENABLE |
//!   EV_DISPATCH` keeps the knote persistently attached while preserving level-triggered delivery,
//!   `EV_EOF` semantics, cross-shard move safety, and safe descriptor reuse (~7.7 µs N=1 wake,
//!   ~424 ns/fd N=16 batch).
//!
//! The queue is created and its kick event registered by [`prepare`] on whatever thread builds
//! the shard's seed (the registry owns the descriptor and pins each foreign borrow);
//! the driver itself, which holds an event buffer of raw kernel records, is built on the shard's
//! own thread by [`KqueueDriver::from_prepared`]. All kernel waits route through one platform
//! `kq_call` helper (`unsafe` because the kernel fills the output buffer), reducing `unsafe`
//! blocks in this module from three to two (one per target OS).

use std::os::fd::OwnedFd;
use std::time::{Duration, Instant};

use rustix::event::kqueue::kqueue;

use crate::driver::{Completion, Driver, DriverKind, Kick, KickFd, nanos_since, refused};
use crate::error::RtError;

/// Shape: initial events drained per wait; grows dynamically when a wait fills the buffer so
/// bursts of concurrent ready sockets drain in O(1) syscalls.
const EVENTS_PER_WAIT: usize = 64;

/// Format: sentinel `udata` attached to internal `EV_DISABLE` changes so `EV_ERROR` receipts on
/// already-closed descriptors are discarded without emitting spurious completions.
#[cfg(target_os = "macos")]
const INTERNAL_TAG: u64 = u64::MAX;

#[cfg(target_os = "macos")]
mod os {
  use std::os::fd::{AsRawFd, OwnedFd};
  use std::time::Duration;

  use super::{EVENTS_PER_WAIT, INTERNAL_TAG};
  use crate::driver::Completion;

  /// Format: the identifier of the kick event on the queue.
  const KICK_IDENT: u64 = 0;

  /// Format: an all-zero `kevent64_s` slot used to initialize the kernel output buffer.
  const EMPTY_EVENT: libc::kevent64_s = libc::kevent64_s {
    ident: 0,
    filter: 0,
    flags: 0,
    fflags: 0,
    data: 0,
    udata: 0,
    ext: [0, 0],
  };

  /// Raw kernel event record on macOS.
  pub(super) type RawEvent = libc::kevent64_s;

  /// Converts a signed descriptor into its two's-complement `kevent64_s::ident`.
  fn raw_to_ident(raw: i32) -> u64 {
    i64::from(raw).cast_unsigned()
  }

  /// Builds an `EVFILT_USER` kick record.
  pub(super) fn user_event(trigger: bool, add_clear: bool) -> RawEvent {
    let flags = if add_clear {
      libc::EV_ADD | libc::EV_CLEAR
    } else {
      0
    };
    let fflags = if trigger { libc::NOTE_TRIGGER } else { 0 };
    libc::kevent64_s {
      ident: KICK_IDENT,
      filter: libc::EVFILT_USER,
      flags,
      fflags,
      data: 0,
      udata: 0,
      ext: [0, 0],
    }
  }

  /// Builds a persistent-knote (`EV_ADD | EV_ENABLE | EV_DISPATCH`) readiness record for `raw`.
  pub(super) fn readiness_event(raw: i32, writable: bool, user_data: u64) -> RawEvent {
    let filter = if writable {
      libc::EVFILT_WRITE
    } else {
      libc::EVFILT_READ
    };
    libc::kevent64_s {
      ident: raw_to_ident(raw),
      filter,
      flags: libc::EV_ADD | libc::EV_ENABLE | libc::EV_DISPATCH,
      fflags: 0,
      data: 0,
      udata: user_data,
      ext: [0, 0],
    }
  }

  /// Allocates the initial kernel output buffer.
  pub(super) fn initial_events() -> Vec<RawEvent> {
    vec![EMPTY_EVENT; EVENTS_PER_WAIT]
  }

  /// Ensures `events` can hold at least `min_slots` kernel receipts in one syscall.
  pub(super) fn ensure_event_slots(events: &mut Vec<RawEvent>, min_slots: usize) {
    if events.len() < min_slots {
      events.resize(min_slots, EMPTY_EVENT);
    }
  }

  /// Doubles `events` when a wait completely filled it so concurrent bursts drain in O(1) calls.
  pub(super) fn grow_if_full(events: &mut Vec<RawEvent>, received: usize) {
    if received == events.len() {
      let doubled = events.len().saturating_mul(2);
      events.resize(doubled, EMPTY_EVENT);
    }
  }

  /// Drops any pending non-internal readiness change for `(raw, writable)` and queues one
  /// internal `EV_DISABLE` unless one is already queued, so an already-flushed persistent knote
  /// cannot fire even after a second registration followed by cancellation before `wait()`.
  pub(super) fn forget_change(changes: &mut Vec<RawEvent>, raw: i32, writable: bool) {
    let ident = raw_to_ident(raw);
    let filter = if writable {
      libc::EVFILT_WRITE
    } else {
      libc::EVFILT_READ
    };
    changes.retain(|ev| !(ev.ident == ident && ev.filter == filter && ev.udata != INTERNAL_TAG));
    let already_disabling = changes.iter().any(|ev| {
      ev.ident == ident
        && ev.filter == filter
        && ev.udata == INTERNAL_TAG
        && (ev.flags & libc::EV_DISABLE) != 0
    });
    if !already_disabling {
      changes.push(libc::kevent64_s {
        ident,
        filter,
        flags: libc::EV_DISABLE,
        fflags: 0,
        data: 0,
        udata: INTERNAL_TAG,
        ext: [0, 0],
      });
    }
  }

  /// Appends non-kick, non-internal kernel events from `events[..received]` to `out`.
  pub(super) fn push_completions(events: &[RawEvent], received: usize, out: &mut Vec<Completion>) {
    for ev in events.get(..received).unwrap_or_default() {
      if ev.filter == libc::EVFILT_USER {
        continue;
      }
      if ev.udata == INTERNAL_TAG && (ev.flags & libc::EV_ERROR) != 0 {
        continue;
      }
      out.push(Completion {
        user_data: ev.udata,
        result: 0,
      });
    }
  }

  /// Converts a positive [`Duration`] to `libc::timespec`, saturating seconds on overflow.
  fn to_timespec(duration: Duration) -> libc::timespec {
    libc::timespec {
      tv_sec: libc::time_t::try_from(duration.as_secs()).unwrap_or(libc::time_t::MAX),
      tv_nsec: libc::c_long::from(duration.subsec_nanos()),
    }
  }

  /// Submits `changes` and receives up to `events.len()` events via `kevent64`, using
  /// `KEVENT_FLAG_IMMEDIATE` for zero-timeout or changelist-only calls so XNU never enters its
  /// sleeping timeout path.
  pub(super) fn kq_call(
    kq: &OwnedFd,
    changes: &[RawEvent],
    events: &mut [RawEvent],
    timeout: Option<Duration>,
  ) -> Result<usize, rustix::io::Errno> {
    let immediate = events.is_empty() || timeout == Some(Duration::ZERO);
    let flags: libc::c_uint = if immediate {
      libc::KEVENT_FLAG_IMMEDIATE
    } else {
      0
    };
    let ts = (!immediate)
      .then_some(timeout)
      .flatten()
      .filter(|duration| !duration.is_zero())
      .map(to_timespec);
    let ts_ptr = ts.as_ref().map_or(std::ptr::null(), std::ptr::from_ref);
    let nchanges = libc::c_int::try_from(changes.len()).unwrap_or(libc::c_int::MAX);
    let nevents = libc::c_int::try_from(events.len()).unwrap_or(libc::c_int::MAX);
    let chg_ptr = if nchanges == 0 {
      std::ptr::null()
    } else {
      changes.as_ptr()
    };
    let ev_ptr = if nevents == 0 {
      std::ptr::null_mut()
    } else {
      events.as_mut_ptr()
    };
    // SAFETY: `kq` is a live kqueue descriptor owned by `prepare` or pinned by `KickFd::with`;
    // `chg_ptr` is null or points to `nchanges` initialized `kevent64_s` records; `ev_ptr` is
    // null or points to `nevents` writable `kevent64_s` slots; `ts_ptr` is null or points to
    // `ts` on this stack frame for the duration of the syscall.
    let rc = unsafe {
      libc::kevent64(
        kq.as_raw_fd(),
        chg_ptr,
        nchanges,
        ev_ptr,
        nevents,
        flags,
        ts_ptr,
      )
    };
    if rc < 0 {
      let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
      return Err(rustix::io::Errno::from_raw_os_error(code));
    }
    Ok(usize::try_from(rc).unwrap_or(0))
  }
}

#[cfg(target_os = "freebsd")]
mod os {
  use std::os::fd::OwnedFd;
  use std::time::Duration;

  use rustix::event::kqueue::{
    Event, EventFilter, EventFlags, UserDefinedFlags, UserFlags, kevent,
  };

  use super::EVENTS_PER_WAIT;
  use crate::driver::Completion;

  /// Format: the identifier of the kick event on the queue.
  const KICK_IDENT: isize = 0;

  /// Raw kernel event record on FreeBSD.
  pub(super) type RawEvent = Event;

  /// Builds an `EVFILT_USER` kick record.
  pub(super) fn user_event(trigger: bool, add_clear: bool) -> RawEvent {
    let flags = if trigger {
      UserFlags::TRIGGER
    } else {
      UserFlags::empty()
    };
    let event_flags = if add_clear {
      EventFlags::ADD | EventFlags::CLEAR
    } else {
      EventFlags::empty()
    };
    Event::new(
      EventFilter::User {
        ident: KICK_IDENT,
        flags,
        user_flags: UserDefinedFlags::new(0),
      },
      event_flags,
      std::ptr::null_mut(),
    )
  }

  /// Builds a one-shot readiness record for `raw`.
  pub(super) fn readiness_event(raw: i32, writable: bool, user_data: u64) -> RawEvent {
    let filter = if writable {
      EventFilter::Write(raw)
    } else {
      EventFilter::Read(raw)
    };
    Event::new(
      filter,
      EventFlags::ADD | EventFlags::ONESHOT,
      core::ptr::without_provenance_mut(usize::try_from(user_data).unwrap_or(usize::MAX)),
    )
  }

  /// Allocates the initial kernel output buffer.
  pub(super) fn initial_events() -> Vec<RawEvent> {
    Vec::with_capacity(EVENTS_PER_WAIT)
  }

  /// Ensures `events` has spare capacity for at least `min_slots` receipts.
  pub(super) fn ensure_event_slots(events: &mut Vec<RawEvent>, min_slots: usize) {
    events.clear();
    if events.capacity() < min_slots {
      let grow = min_slots.saturating_sub(events.capacity());
      events.reserve(grow);
    }
  }

  /// Doubles `events` capacity when a wait completely filled it.
  pub(super) fn grow_if_full(events: &mut Vec<RawEvent>, _received: usize) {
    if events.len() == events.capacity() {
      let current = events.capacity();
      events.reserve(current);
    }
  }

  /// Drops any pending readiness change for `(raw, writable)` from `changes`.
  pub(super) fn forget_change(changes: &mut Vec<RawEvent>, raw: i32, writable: bool) {
    changes.retain(|ev| {
      !matches!(
        (ev.filter(), writable),
        (EventFilter::Read(fd), false) | (EventFilter::Write(fd), true) if fd == raw
      )
    });
  }

  /// Appends non-kick kernel events from `events` to `out`.
  pub(super) fn push_completions(events: &[RawEvent], _received: usize, out: &mut Vec<Completion>) {
    for ev in events {
      if !matches!(ev.filter(), EventFilter::User { .. }) {
        out.push(Completion {
          user_data: u64::try_from(ev.udata().addr()).unwrap_or(0),
          result: 0,
        });
      }
    }
  }

  /// Submits `changes` and receives events into `events`'s spare capacity via `kevent`.
  pub(super) fn kq_call(
    kq: &OwnedFd,
    changes: &[RawEvent],
    events: &mut Vec<RawEvent>,
    timeout: Option<Duration>,
  ) -> Result<usize, rustix::io::Errno> {
    // SAFETY: `kq` is a live kqueue descriptor; `changes` holds valid change records; the output
    // buffer is `events`'s spare capacity.
    unsafe { kevent(kq, changes, rustix::buffer::spare_capacity(events), timeout) }
  }
}

/// The driver.
pub struct KqueueDriver {
  kq: KickFd,
  epoch: Instant,
  /// Pending readiness registrations (`register_readable`/`register_writable`) batched into the
  /// next `kevent` wait call so N socket armings + 1 harvest take one syscall instead of N + 1.
  changes: Vec<os::RawEvent>,
  events: Vec<os::RawEvent>,
  nops: Vec<u64>,
}

impl std::fmt::Debug for KqueueDriver {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    f.debug_struct("KqueueDriver")
      .field("events_capacity", &self.events.capacity())
      .finish()
  }
}

/// Creates the queue and registers the kick event; the descriptor is owned by the registry slot
/// that the shard registers into (closed at unregistration, never leaked).
pub fn prepare() -> Result<OwnedFd, RtError> {
  let kq = kqueue().map_err(|e| refused("kqueue", e))?;
  let register = os::user_event(false, true);
  let mut none: Vec<os::RawEvent> = Vec::new();
  os::kq_call(&kq, &[register], &mut none, None)
    .map_err(|e| refused("kevent(EV_ADD EVFILT_USER)", e))?;
  Ok(kq)
}

/// Triggers the kick event on `kq`; safe from any thread. A closed slot (the shard unregistered)
/// makes it a no-op.
pub fn trigger(kq: &KickFd) {
  let _ = kq.with(|kq| {
    let trigger = os::user_event(true, false);
    let mut none: Vec<os::RawEvent> = Vec::new();
    let _ = os::kq_call(kq, &[trigger], &mut none, None);
  });
}

impl KqueueDriver {
  /// Builds the driver over the slot's prepared queue, on the shard's thread.
  pub fn from_prepared(kq: KickFd) -> KqueueDriver {
    KqueueDriver {
      kq,
      epoch: Instant::now(),
      changes: Vec::with_capacity(EVENTS_PER_WAIT),
      events: os::initial_events(),
      nops: Vec::new(),
    }
  }
}

impl Driver for KqueueDriver {
  fn kind(&self) -> DriverKind {
    DriverKind::Kqueue
  }

  fn kick_handle(&self) -> Kick {
    Kick::Kqueue(self.kq)
  }

  fn now_ns(&self) -> u64 {
    nanos_since(self.epoch)
  }

  fn wait(&mut self, timeout_ns: Option<u64>, out: &mut Vec<Completion>) -> Result<(), RtError> {
    let mut timeout = timeout_ns.map(Duration::from_nanos);
    if !self.nops.is_empty() {
      out.extend(self.nops.drain(..).map(|user_data| Completion {
        user_data,
        result: 0,
      }));
      timeout = Some(Duration::ZERO);
    }
    os::ensure_event_slots(&mut self.events, self.changes.len());
    let outcome = self
      .kq
      .with(|kq| os::kq_call(kq, &self.changes, &mut self.events, timeout))
      .ok_or(RtError::DriverLost)?;
    self.changes.clear();
    let received = match outcome {
      Ok(count) => count,
      Err(rustix::io::Errno::INTR) => return Ok(()),
      Err(rustix::io::Errno::BADF) => return Err(RtError::DriverLost),
      Err(other) => return Err(refused("kevent", other)),
    };
    os::push_completions(&self.events, received, out);
    os::grow_if_full(&mut self.events, received);
    Ok(())
  }

  fn submit_nop(&mut self, user_data: u64) -> Result<(), RtError> {
    self.nops.push(user_data);
    Ok(())
  }

  fn register_readable(&mut self, raw: i32, user_data: u64) -> Result<(), RtError> {
    self
      .changes
      .push(os::readiness_event(raw, false, user_data));
    Ok(())
  }

  fn register_writable(&mut self, raw: i32, user_data: u64) -> Result<(), RtError> {
    self.changes.push(os::readiness_event(raw, true, user_data));
    Ok(())
  }

  fn forget_readiness(&mut self, raw: i32, writable: bool) {
    os::forget_change(&mut self.changes, raw, writable);
  }

  fn has_pending(&self) -> bool {
    !self.nops.is_empty()
  }
}

#[cfg(test)]
mod tests {
  // Test harness code: an unwrap here is a failed test, which is what it should be.
  #![allow(clippy::unwrap_used, clippy::expect_used)]

  use std::os::fd::AsRawFd;

  use crate::driver::os_driver;

  /// Format: completion tag for the first readiness cycle.
  const TAG_FIRST: u64 = 0x1111;
  /// Format: completion tag for the second readiness cycle on the same persistent knote.
  const TAG_SECOND: u64 = 0x2222;
  /// Format: completion tag for a fresh descriptor after closing and reusing the same fd slot.
  const TAG_REUSED: u64 = 0x3333;

  /// E2 (`EV_ADD | EV_ENABLE | EV_DISPATCH` + `kevent64(KEVENT_FLAG_IMMEDIATE)`): Do: drive a
  /// real kqueue driver through repeated readable armings on one pipe, a `forget_readiness` after
  /// flush followed by close (must emit zero spurious completions), and closing + reopening a
  /// descriptor that reuses the same fd number. Expect: every real readiness fires once with its
  /// exact tag, `EV_DISPATCH` disables after delivery without re-firing, `forget_readiness`
  /// suppresses wakes cleanly, and fd reuse delivers without hanging.
  #[test]
  #[cfg_attr(miri, ignore)]
  fn persistent_dispatch_rearms_disables_and_survives_fd_reuse() {
    let prepared = os_driver().unwrap();
    let (registration, _control) =
      crate::registry::register(2, 1, crate::runtime::register_kick(prepared.kick_fd)).unwrap();
    let kick = crate::registry::with_entry(registration.shard(), |entry| entry.kick).unwrap();
    let mut driver = (prepared.seed)(kick).unwrap();

    let (reader, writer) = rustix::pipe::pipe().unwrap();
    let raw = reader.as_raw_fd();
    let mut out = Vec::new();
    let mut byte = [0u8; 1];

    // Cycle 1: register, write, immediate wait delivers TAG_FIRST; a second wait without re-arm
    // delivers nothing (EV_DISPATCH disabled the knote).
    driver.register_readable(raw, TAG_FIRST).unwrap();
    rustix::io::write(&writer, &[1]).unwrap();
    driver.wait(Some(0), &mut out).unwrap();
    assert_eq!(out.len(), 1, "{out:?}");
    assert_eq!(out[0].user_data, TAG_FIRST);
    out.clear();
    driver.wait(Some(0), &mut out).unwrap();
    assert!(
      out.is_empty(),
      "EV_DISPATCH must disable after delivery: {out:?}"
    );
    let _ = rustix::io::read(&reader, &mut byte).unwrap();

    // Cycle 2: re-enable the persistent knote with a new tag; unread data fires immediately.
    driver.register_readable(raw, TAG_SECOND).unwrap();
    rustix::io::write(&writer, &[2]).unwrap();
    driver.wait(Some(0), &mut out).unwrap();
    assert_eq!(out.len(), 1, "{out:?}");
    assert_eq!(out[0].user_data, TAG_SECOND);
    out.clear();
    let _ = rustix::io::read(&reader, &mut byte).unwrap();

    // Cycle 3: flush an armed knote, then forget_readiness and close before wait — must emit
    // zero completions (EV_DISABLE error on closed fd discarded via INTERNAL_TAG).
    driver.register_readable(raw, TAG_FIRST).unwrap();
    driver.wait(Some(0), &mut out).unwrap();
    assert!(out.is_empty(), "{out:?}");
    driver.forget_readiness(raw, false);
    drop(reader);
    drop(writer);
    driver.wait(Some(0), &mut out).unwrap();
    assert!(
      out.is_empty(),
      "forgotten closed fd must emit nothing: {out:?}"
    );

    // Cycle 4: open a fresh pipe (reusing the closed fd slot on Unix) and register again.
    let (reader2, writer2) = rustix::pipe::pipe().unwrap();
    driver
      .register_readable(reader2.as_raw_fd(), TAG_REUSED)
      .unwrap();
    rustix::io::write(&writer2, &[3]).unwrap();
    driver.wait(Some(0), &mut out).unwrap();
    assert_eq!(out.len(), 1, "{out:?}");
    assert_eq!(out[0].user_data, TAG_REUSED);

    drop(driver);
    drop(registration);
  }

  /// R1 P3 (`kqueue::os::forget_change` suppression contract):
  /// Do: flush an enabled persistent read knote (`register -> wait` with no data), queue a second
  /// `register_readable` on the same descriptor before `wait()`, immediately call
  /// `forget_readiness`, then write bytes to the pipe and `wait(Some(0))`; also verify double
  /// `forget_readiness` and `forget_readiness -> register_readable -> wait` recovery.
  /// Expect: the already-flushed knote is disabled in the kernel (`out.is_empty()`), double forget
  /// emits zero spurious completions, and re-registering after forget delivers the new tag cleanly.
  #[test]
  #[cfg_attr(miri, ignore)]
  fn forget_readiness_disables_flushed_knote_even_after_queued_re_register() {
    let prepared = os_driver().unwrap();
    let (registration, _control) =
      crate::registry::register(2, 1, crate::runtime::register_kick(prepared.kick_fd)).unwrap();
    let kick = crate::registry::with_entry(registration.shard(), |entry| entry.kick).unwrap();
    let mut driver = (prepared.seed)(kick).unwrap();

    let (reader, writer) = rustix::pipe::pipe().unwrap();
    let raw = reader.as_raw_fd();
    let mut out = Vec::new();
    let mut byte = [0u8; 1];

    // Step 1: flush an armed knote (`TAG_FIRST`) into the kernel while the pipe is empty.
    driver.register_readable(raw, TAG_FIRST).unwrap();
    driver.wait(Some(0), &mut out).unwrap();
    assert!(out.is_empty(), "{out:?}");

    // Step 2: queue a second registration (`TAG_SECOND`), then cancel via one `forget_readiness`
    // before `wait()`. Even though the pending `TAG_SECOND` change is dropped, the previously
    // flushed kernel knote must still be disabled.
    driver.register_readable(raw, TAG_SECOND).unwrap();
    driver.forget_readiness(raw, false);
    rustix::io::write(&writer, &[7]).unwrap();
    driver.wait(Some(0), &mut out).unwrap();
    assert!(
      out.is_empty(),
      "previously flushed knote must be disabled after register -> wait -> register -> forget -> wait: {out:?}"
    );

    // Step 3: double `forget_readiness` must not emit spurious completions.
    driver.forget_readiness(raw, false);
    driver.forget_readiness(raw, false);
    driver.wait(Some(0), &mut out).unwrap();
    assert!(out.is_empty(), "double forget must emit nothing: {out:?}");

    // Step 4: re-registering after forget re-enables readiness with the new tag on unread bytes.
    driver.register_readable(raw, TAG_REUSED).unwrap();
    driver.wait(Some(0), &mut out).unwrap();
    assert_eq!(out.len(), 1, "{out:?}");
    assert_eq!(out[0].user_data, TAG_REUSED);
    let _ = rustix::io::read(&reader, &mut byte).unwrap();

    drop(driver);
    drop(registration);
  }
}
