//! A test's waits on a daemon, patient while the daemon works (main 01a20182's ruling (a) of 2026-11-25 and its sweep
//! of 2026-11-28 13:23; CLAUDE.md's liveness pattern: a liveness question asked on a cold path only).
//!
//! **Why.** A test that waited for a reply, a session's outcome or a counter by a fixed patience of its own gave up on
//! a working daemon under load: `the answer ended inside a line (WouldBlock)` at the HTTP edge in both arms of main's
//! join A/B at load 52 to 99, and two Mercurial pushes at load 75 to 110 (main's suite on 00afe14bc). A stock client
//! waits as long as its server works, and how long the daemon takes is main's measured rounds' question, never an
//! always-run test's. So every wait here gives up only on a daemon that makes no step: it waits [`STALL_LOOK`] for what
//! it waits on; only when a look passes without it does it read the steps of the shards serving the test (their pulse
//! in `slates_rt::registry`, read on any thread), wait a beat ([`STALL_BEAT`]) and read them again. Stepped, it waits
//! on; not, it gives up typed, naming how long it waited and the steps it saw.
//!
//! **Which shards.** Those its caller names: a daemon's (`Daemon::shards`), or those serving a port a harness
//! registered before handing its client the address ([`serving_at`], [`serving_here`]). The table is a fixed set of
//! slots of atomics (R2: no lock, even in a test harness), each a port and up to [`SHARDS_A_PORT`] shard ids, claimed
//! once and never freed: [`SERVING_SLOTS`] bound the ports one test process registers.
//!
//! **Its forms.** A socket read ([`PatientSocket`]); a test thread's wait on a channel ([`recv_while_stepping`]); a
//! poll of a condition, a counter's move ([`wait_while_stepping`]).

use std::io::{Read, Write};
use std::net::TcpStream as ClientStream;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Derived: how long a wait waits for what it waits on before it asks whether the daemon serving it still steps (main
/// 01a20182's ruling of 2026-11-25 on `daemon_edge.rs:418`): one liveness window, the watchdog's own judgement of a
/// shard stuck.
pub(crate) const STALL_LOOK: Duration = Duration::from_nanos(crate::daemon::LIVENESS_BUDGET_NS);
/// Derived: how long a stalled wait waits between two readings of the daemon's steps: the heartbeat, the cadence the
/// watchdog itself looks at its shards in (`daemon::HEARTBEAT_NS`).
pub(crate) const STALL_BEAT: Duration = Duration::from_nanos(crate::daemon::HEARTBEAT_NS);

/// A daemon's steps now, summed over the shards serving a test; none where it cannot be asked.
pub(crate) type Steps = Box<dyn FnMut() -> Option<u64> + Send>;

/// Shape: the ports one test process registers as served ([`serving_at`]): every edge test's listener, a few hundred,
/// with room.
pub(crate) const SERVING_SLOTS: usize = 2048;
/// Shape: the most shards a registered port is served by: a test daemon's ([`SHARDS_A_PORT`] ids packed in a word).
pub(crate) const SHARDS_A_PORT: usize = 4;
/// Format: an unused shard id in a slot's packed word.
const NO_SHARD: u16 = u16::MAX;
/// Format: the bits one shard id takes in a slot's packed word.
const SHARD_BITS: u32 = u16::BITS;

/// One registered port: the port (0 for a free slot) and its shards' ids packed, [`NO_SHARD`] in the unused places.
struct ServingSlot {
  /// The port.
  port: AtomicU32,
  /// The shards' ids.
  shards: AtomicU64,
}

impl ServingSlot {
  /// A free slot.
  const fn free() -> Self {
    ServingSlot {
      port: AtomicU32::new(0),
      shards: AtomicU64::new(u64::MAX),
    }
  }
}

/// The ports registered as served (module docs, "Which shards").
static SERVING: [ServingSlot; SERVING_SLOTS] = [const { ServingSlot::free() }; SERVING_SLOTS];

/// Registers `port` as served by `shards` (at most [`SHARDS_A_PORT`]), so a client of it reads their steps
/// ([`steps_at`]); a port registered again takes the new shards (a port the kernel reused).
///
/// # Panics
/// Where `shards` are more than [`SHARDS_A_PORT`], or every slot is taken: the test's harness is past its shape.
pub(crate) fn serving_at(port: u16, shards: &[u16]) {
  assert!(
    shards.len() <= SHARDS_A_PORT,
    "{} shards serve port {port}, past {SHARDS_A_PORT}",
    shards.len()
  );
  let packed = (0..SHARDS_A_PORT).fold(0u64, |packed, at| {
    let id = shards.get(at).copied().unwrap_or(NO_SHARD);
    packed | (u64::from(id) << (SHARD_BITS * u32::try_from(at).unwrap()))
  });
  let wanted = u32::from(port);
  for slot in &SERVING {
    let claimed = match slot
      .port
      .compare_exchange(0, wanted, Ordering::SeqCst, Ordering::SeqCst)
    {
      Ok(_) => true,
      Err(held) => held == wanted,
    };
    if claimed {
      slot.shards.store(packed, Ordering::SeqCst);
      return;
    }
  }
  panic!("every one of {SERVING_SLOTS} serving slots is taken: port {port} not registered");
}

/// Registers `port` as served by the shard this runs on ([`serving_at`]): a harness that binds its listener on a shard.
///
/// # Panics
/// Off a shard's thread, or as [`serving_at`].
pub(crate) fn serving_here(port: u16) {
  let shard = slates_rt::registry::current_shard().expect("a shard's thread");
  serving_at(port, &[shard]);
}

/// The shards registered as serving `port` ([`serving_at`]); none where it is not registered.
fn shards_at(port: u16) -> Option<Vec<u16>> {
  let wanted = u32::from(port);
  let slot = SERVING
    .iter()
    .find(|slot| slot.port.load(Ordering::SeqCst) == wanted)?;
  let packed = slot.shards.load(Ordering::SeqCst);
  let shards: Vec<u16> = (0..SHARDS_A_PORT)
    .map(|at| {
      u16::try_from((packed >> (SHARD_BITS * u32::try_from(at).unwrap())) & u64::from(NO_SHARD))
        .unwrap()
    })
    .filter(|id| *id != NO_SHARD)
    .collect();
  (!shards.is_empty()).then_some(shards)
}

/// The steps the shards serving `port` have run, summed ([`serving_at`]); none for a port no harness registered.
pub(crate) fn steps_at(port: u16) -> Steps {
  Box::new(move || summed(&shards_at(port)?))
}

/// The steps `daemon`'s shards have run, summed.
pub(crate) fn steps_of(daemon: &crate::Daemon) -> Steps {
  let shards: Vec<u16> = daemon.shards().iter().map(|shard| shard.0).collect();
  Box::new(move || summed(&shards))
}

/// The steps `shards` have run, summed (`slates_rt::registry`'s pulse); none where none of them is registered.
fn summed(shards: &[u16]) -> Option<u64> {
  let pulses: Vec<u64> = shards
    .iter()
    .filter_map(|shard| slates_rt::registry::with_entry(*shard, |entry| entry.pulse.steps()))
    .collect();
  (!pulses.is_empty()).then(|| pulses.iter().sum())
}

/// Why a patient wait gave up.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum GaveUp {
  /// A look passed without what it waited on, and the daemon made no step over the beat after it: how long it had
  /// waited, and the steps it saw.
  Stalled {
    /// How long it waited in all.
    waited: Duration,
    /// The daemon's steps at the last reading; none where they could not be read.
    steps: Option<u64>,
  },
  /// The channel it waited on was closed with nothing sent.
  Hung,
}

/// Reads `steps` around a wait of `beat`: whether the daemon stepped over it; the steps after where it did not, or
/// where they could not be read. `late` is added what the beat's park overran its length by.
fn stepped_over_a_beat(
  steps: &mut impl FnMut() -> Option<u64>,
  beat: Duration,
  late: &mut Duration,
) -> Result<(), Option<u64>> {
  let before = steps();
  let parked = Instant::now();
  std::thread::park_timeout(beat);
  *late = late.saturating_add(parked.elapsed().saturating_sub(beat));
  let after = steps();
  if before.is_some() && after != before {
    Ok(())
  } else {
    Err(after)
  }
}

/// Waits until `done` holds, while the daemon whose steps `steps` reads steps (module docs): `done` asked every beat of
/// each look of `(look, beat)`; given up typed ([`GaveUp::Stalled`]) once a look passes without it and the daemon makes
/// no step over the beat after. How long it waited.
pub(crate) fn wait_while_stepping(
  mut steps: impl FnMut() -> Option<u64>,
  (look, beat): (Duration, Duration),
  mut done: impl FnMut() -> bool,
) -> Result<Duration, GaveUp> {
  let began = Instant::now();
  let mut late = Duration::ZERO;
  loop {
    let looked = Instant::now();
    while looked.elapsed() < look {
      if done() {
        return Ok(began.elapsed());
      }
      std::thread::park_timeout(beat.min(look.saturating_sub(looked.elapsed())));
    }
    if done() {
      return Ok(began.elapsed());
    }
    stepped_over_a_beat(&mut steps, beat, &mut late).map_err(|steps| GaveUp::Stalled {
      waited: began.elapsed(),
      steps,
    })?;
  }
}

/// [`wait_while_stepping`] at [`STALL_LOOK`] and [`STALL_BEAT`]: a test's wait on a counter of `daemon`'s.
pub(crate) fn wait_on_daemon(
  daemon: &crate::Daemon,
  done: impl FnMut() -> bool,
) -> Result<Duration, GaveUp> {
  wait_while_stepping(steps_of(daemon), (STALL_LOOK, STALL_BEAT), done)
}

/// What `received` is sent, waited for while the daemon whose steps `steps` reads steps (module docs): each look of
/// `(look, beat)` a wait on the channel; given up typed ([`GaveUp::Stalled`]) once a look passes with nothing and the
/// daemon makes no step over the beat after, or [`GaveUp::Hung`] once the channel closes with nothing sent.
pub(crate) fn recv_while_stepping<T>(
  received: &std::sync::mpsc::Receiver<T>,
  mut steps: impl FnMut() -> Option<u64>,
  (look, beat): (Duration, Duration),
) -> Result<T, GaveUp> {
  let began = Instant::now();
  let mut late = Duration::ZERO;
  loop {
    match received.recv_timeout(look) {
      Ok(value) => return Ok(value),
      Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Err(GaveUp::Hung),
      Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
        stepped_over_a_beat(&mut steps, beat, &mut late).map_err(|steps| GaveUp::Stalled {
          waited: began.elapsed(),
          steps,
        })?;
      }
    }
  }
}

/// [`recv_while_stepping`] at [`STALL_LOOK`] and [`STALL_BEAT`] on `daemon`'s steps: a test's wait on a task it started
/// on one of `daemon`'s shards.
pub(crate) fn recv_from_daemon<T>(
  received: &std::sync::mpsc::Receiver<T>,
  daemon: &crate::Daemon,
) -> Result<T, GaveUp> {
  recv_while_stepping(received, steps_of(daemon), (STALL_LOOK, STALL_BEAT))
}

/// A client's socket that waits for its answer as long as the daemon serving it works (module docs). Each read waits a
/// look for a byte; only when one passes with none does it read the daemon's steps (`steps`), wait a beat and read them
/// again: stepped, it reads on; not, it gives up, typed `TimedOut`, naming how long it waited and the steps it saw. A
/// fixed patience gave up on a working daemon under load (main's join A/B, load 52 to 99: "the answer ended inside a
/// line (WouldBlock)" in both arms).
pub(crate) struct PatientSocket<P> {
  /// The connection.
  pub(crate) socket: ClientStream,
  /// The daemon's steps now; none where it cannot be asked.
  steps: P,
  /// How long a look and a beat last.
  look: (Duration, Duration),
  /// How far past their length its waits woke, summed (each look's read and each beat's park, timed on the reading
  /// thread as it waited): what a loaded host's scheduler added, which a bound on the give-up allows for.
  pub(crate) overrun: Duration,
}

impl<P: FnMut() -> Option<u64>> PatientSocket<P> {
  /// `socket` read patiently, the daemon's steps asked of `steps`, each read waiting `look` before it asks and `beat`
  /// between its two readings.
  pub(crate) fn new(socket: ClientStream, steps: P, (look, beat): (Duration, Duration)) -> Self {
    socket.set_read_timeout(Some(look)).expect("a read timeout");
    PatientSocket {
      socket,
      steps,
      look: (look, beat),
      overrun: Duration::ZERO,
    }
  }
}

impl PatientSocket<Steps> {
  /// `socket`, a connection to a port a harness registered ([`serving_at`]), read patiently at [`STALL_LOOK`] and
  /// [`STALL_BEAT`] on its shards' steps.
  pub(crate) fn serving(socket: ClientStream, port: u16) -> Self {
    PatientSocket::new(socket, steps_at(port), (STALL_LOOK, STALL_BEAT))
  }

  /// `socket`, a connection to `daemon`, read patiently at [`STALL_LOOK`] and [`STALL_BEAT`] on its shards' steps.
  pub(crate) fn of_daemon(socket: ClientStream, daemon: &crate::Daemon) -> Self {
    PatientSocket::new(socket, steps_of(daemon), (STALL_LOOK, STALL_BEAT))
  }
}

impl<P: FnMut() -> Option<u64>> Read for PatientSocket<P> {
  fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
    let began = Instant::now();
    loop {
      let asked = Instant::now();
      match self.socket.read(buf) {
        Err(error)
          if matches!(
            error.kind(),
            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
          ) =>
        {
          let late = asked.elapsed().saturating_sub(self.look.0);
          self.overrun = self.overrun.saturating_add(late);
          if let Err(after) = stepped_over_a_beat(&mut self.steps, self.look.1, &mut self.overrun) {
            return Err(std::io::Error::new(
              std::io::ErrorKind::TimedOut,
              format!(
                "no byte for {:?} and the daemon made no step over a beat ({:?}): its shards at {after:?} steps",
                began.elapsed(),
                self.look.1
              ),
            ));
          }
        }
        other => return other,
      }
    }
  }
}

impl<P> Write for PatientSocket<P> {
  fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
    self.socket.write(buf)
  }

  fn flush(&mut self) -> std::io::Result<()> {
    self.socket.flush()
  }
}

#[cfg(test)]
mod tests {
  use std::time::{Duration, Instant};

  use super::{GaveUp, recv_while_stepping, wait_while_stepping};

  /// Shape: the look and beat these tests use: a tenth of the liveness window and of the heartbeat, so they run in a
  /// second; what they pin is the order of events, not the lengths.
  const TEST_LOOK: (Duration, Duration) = (
    Duration::from_nanos(crate::daemon::LIVENESS_BUDGET_NS / 10),
    Duration::from_nanos(crate::daemon::HEARTBEAT_NS / 10),
  );

  /// Main 01a20182's sweep of 2026-11-28 13:23 (a test polled a counter to a wall deadline of its own, as
  /// `daemon_edge.rs`'s 3 s and 10 s let-go waits did). Do: wait for a condition that holds only three looks from now,
  /// once by a deadline of one look, as those polls did, and once while a daemon steps at every reading
  /// ([`wait_while_stepping`]). Expect: the deadline passes with the condition unmet; the patient wait meets it, after
  /// the three looks.
  #[test]
  fn a_patient_poll_waits_for_its_condition_while_its_daemon_steps() {
    let (look, beat) = TEST_LOOK;
    let ready = Instant::now() + 3 * look;
    let deadline = Instant::now() + look;
    let mut met_by_the_deadline = false;
    while Instant::now() < deadline {
      met_by_the_deadline |= Instant::now() >= ready;
      std::thread::park_timeout(beat);
    }
    assert!(!met_by_the_deadline, "a deadline of one look gave up first");
    let mut stepped = 0u64;
    let ready = Instant::now() + 3 * look;
    let waited = wait_while_stepping(
      || {
        stepped += 1;
        Some(stepped)
      },
      TEST_LOOK,
      || Instant::now() >= ready,
    );
    assert!(
      waited.as_ref().is_ok_and(|waited| *waited >= 2 * look),
      "met after the three looks: {waited:?}"
    );
  }

  /// The same rule's other half. Do: wait for a condition that never holds, while a daemon makes no step. Expect: given
  /// up typed ([`GaveUp::Stalled`], naming the steps it saw) after one look and a beat, never before the look.
  #[test]
  fn a_patient_poll_gives_up_on_a_daemon_that_makes_no_step() {
    let (look, _) = TEST_LOOK;
    let began = Instant::now();
    let waited = wait_while_stepping(|| Some(7), TEST_LOOK, || false);
    let took = began.elapsed();
    assert!(
      matches!(waited, Err(GaveUp::Stalled { steps: Some(7), .. })),
      "{waited:?}"
    );
    assert!(took >= look, "given up after {took:?}, before a look");
  }

  /// Main 01a20182's sweep of 2026-11-28 13:23 (`vcs_ssh/tests/hg.rs`'s `PATIENCE`: a session's outcome waited for by a
  /// fixed four liveness windows). Do: send on a channel three looks from now, and wait for it once by a fixed patience
  /// of one look, as those tests did, and once while a daemon steps at every reading ([`recv_while_stepping`]); then
  /// wait on a channel nothing is sent on, its daemon making no step, and on one closed with nothing sent. Expect: the
  /// fixed patience times out; the patient wait receives; the stalled one given up typed with the steps it saw; the
  /// closed one [`GaveUp::Hung`].
  #[test]
  fn a_patient_receive_waits_for_its_message_while_its_daemon_steps() {
    let (look, _) = TEST_LOOK;
    let sending = |delay: Duration| {
      let (sent, received) = std::sync::mpsc::sync_channel(1);
      let sender = std::thread::spawn(move || {
        let until = Instant::now() + delay;
        while Instant::now() < until {
          std::thread::park_timeout(until.saturating_duration_since(Instant::now()));
        }
        let _ = sent.send(42u32);
      });
      (received, sender)
    };
    let (received, sender) = sending(3 * look);
    let fixed = received.recv_timeout(look);
    assert!(fixed.is_err(), "a fixed patience of one look gave up");
    sender.join().expect("the sender");
    let (received, sender) = sending(3 * look);
    let mut stepped = 0u64;
    let patient = recv_while_stepping(
      &received,
      || {
        stepped += 1;
        Some(stepped)
      },
      TEST_LOOK,
    );
    sender.join().expect("the sender");
    assert_eq!(patient, Ok(42));
    let (_kept, silent) = std::sync::mpsc::sync_channel::<u32>(1);
    let stalled = recv_while_stepping(&silent, || Some(9), TEST_LOOK);
    assert!(
      matches!(stalled, Err(GaveUp::Stalled { steps: Some(9), .. })),
      "{stalled:?}"
    );
    let (closed, nothing) = std::sync::mpsc::sync_channel::<u32>(1);
    drop(closed);
    assert_eq!(
      recv_while_stepping(&nothing, || Some(9), TEST_LOOK),
      Err(GaveUp::Hung)
    );
  }
}
