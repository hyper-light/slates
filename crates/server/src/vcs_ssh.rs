//! The version-control servers' SSH edge on the daemon's runtime (A-651; §4.17.2 "Transports" item 2 and "Pieces (git)"
//! piece 9; §4.17.3's SSH transport; §4.17.4's svn+ssh, piece 12; §4.3, R6): a listener on the runtime's TCP, one
//! connection a task, each driving `slates-ssh`'s [`Session`] (A-594, A-633, A-634) over its socket; every wait on a client
//! learned per phase ([`waits`]); the connections served at once and each one's room derived from the shard's budget
//! (A-625 part 2's [`Bounds`]); and a site ([`site`]) that proves keys to principals of §4.13 and dispatches each `exec`
//! by its tool. It is the SSH counterpart of the HTTP edge (`crate::vcs_http`), and keeps its shape.
//!
//! **The listener** ([`serve`]) is a task on its shard and owns its connections: each is a child task, detached so its
//! slot is given back as soon as it ends, and cancelled and joined when the listener ends, whoever ends it, which is the
//! runtime's rule for a task's children. So no connection served on the listener's shard outlives its listener (banned
//! item 9). A connection that moved to another shard is a task of that shard's, recorded in the seat it took there, so
//! that shard's reap or its runtime's end cancels it.
//!
//! **A connection moves to its repository's shard** (A-651 part 4; main's ruling for the HTTP edge, A-625 part 3).
//! Once an `exec` names a repository another shard's partition holds ([`site::SshSite::locate`]: the name routes to its
//! partition, D-14), the connection goes there whole, as the HTTP edge moves one once a head names its repository: its
//! socket's handle, its session (the transport's keys and sequence numbers, the channel, and whatever the client sent
//! after the `exec`, not yet read), the client's bytes the session has not taken, its waits, its phase and its proven
//! principal, with the `exec` undecided, as one spawn on that shard's control channel, sharing by move. Its seat here is
//! given back first, and there it takes one of that shard's seats as a new connection would: a free one, or the most
//! overdue connection's, or it waits, and at most as many arrivals wait as the shard has seats, past which the arrival
//! is closed and counted, as the HTTP edge closes one. There the `exec` is dispatched and answered, so the repository's
//! record, its policy and its store are read on their own shard with no crossing. Each shard keeps its own edge state
//! ([`keep_here`]): its seats, learned waits, lifetimes and counts; only the listener's holds the host key, since only
//! it makes sessions. A command that names no repository (Subversion's tunnel, whose client names one in its greeting)
//! is dispatched where its connection was accepted.
//!
//! **Bounds, derived** (A-625 part 2's [`Bounds::of_shard`]). An SSH connection is a client of its shard: the edge serves
//! as many at once as the shard seats clients, and each may hold what one client's region holds, which is its channel's
//! window (`SessionConfig::channel_window`): the client's bytes the server holds unconsumed. Beside it a connection holds
//! one read ([`READ_BYTES`]) and the session's own buffers, each about a packet cap. The packet cap is the one every peer
//! accepts ([`PACKET_CAP`]). The kernel's queue of connections not yet accepted is the same bound as the seats
//! (`Bounds::backlog`).
//!
//! **Overdue, and reaped for a new connection** (main's rulings, 2026-11-19, the HTTP edge's rule). A wait past its
//! learned bound ([`waits`]) marks its connection overdue in its seat and goes on. The listener accepts the next
//! connection whenever it comes; when every seat is taken it reaps the most overdue connection for it (its task
//! cancelled, its seat given back as its guard drops; the reap teaches nothing and backs the phase off), and with none
//! overdue it waits until a seat comes back or a connection becomes overdue. So the listener holds at most one accepted
//! connection beyond the seats, and none is cut while no new connection needs its seat, because an SSH connection waits
//! on people inside it: OpenSSH asks for a key's passphrase only after the server's `SSH_MSG_USERAUTH_PK_OK`
//! (`input_userauth_pk_ok` calls `sign_and_send_pubkey`, whose `identity_sign` loads a key not yet loaded through
//! `load_identity_file`, which prompts "Enter passphrase for key") \[C: OpenSSH `sshconnect2.c` at `fa4b2a82`, lines 745,
//! 1242 and 1543\], asks a person to confirm an unknown host key before its `SSH_MSG_NEWKEYS` ("Are you sure you want to
//! continue connecting", `check_host_key` in `sshconnect.c`) \[C\], and a
//! push's client compresses its pack before it sends a byte of it. A cut at a bound learned from the clients that
//! finished would cut every agent-less passphrase on every connection, and a cut before the proof backs nothing off, so
//! it would never be learned (g294's finding; main's ruling).
//!
//! **One connection's loop.** It writes what the session has to send; takes the session's events; asks the command for
//! its output while the channel has room; and otherwise reads the client's bytes, within the session's own timer
//! (rekeying by time). The phases move as the session does: the handshake ends when the first exchange gives the session
//! its id, authentication with the principal's proof, setup with the `exec`, which the site dispatches, the command with
//! its exit (`exit-status`, EOF and close, in order), and closing with the channel's close, after which the connection
//! ends. A refused `exec` is answered as its tool's program refuses: the message on standard error, then its exit
//! status. One command output run, and one client input run, a turn (§4.3): the task yields after each.
//!
//! **The key time** (RFC 4253 §9; A-745): each session's key is replaced after a gigabyte of data each way or an hour,
//! whichever comes first (`slates_ssh::keylife`), and at any client's request; every exchange after the first is
//! logged with what started it. A-594 had learned the time from earlier connections' lifetimes, which put long
//! transfers on a rekey every few seconds after one short session.
//!
//! **The daemon's edge** ([`daemon_edge`], A-684): `--vcs-ssh ADDRESS` starts it, its listener on the control shard and
//! an edge state kept on every shard, so a connection moves to its repository's owner; its listener and host key held
//! by the anchor across daemon restarts (the fleet node's own key on a fleet node); and the daemon's log names its
//! address and its host key's fingerprint. Its site serves git's receive-pack through the push driver on that owner
//! shard, each step lent the shard's state (`receive`, A-683).
//!
//! Subversion's `svnserve -t` runs there too (A-688's `SvnServices` over `vcs_store::svn_view::TunnelRecords`, its
//! commits through the owner's step, A-698).
//!
//! **Owed** (GAPS, the §4.17 entry): Subversion's tunnel moved to the shard of the repository its greeting names (it
//! finds repositories on the shard its connection is on); the live `git clone`, `git push`, `hg clone` and `svn checkout
//! svn+ssh://` over SSH (main's runs).

mod daemon_edge;
mod git;
mod hg;
mod receive;
pub(crate) mod site;
pub(crate) mod svn;
mod waits;

pub(crate) use daemon_edge::{bind, start};

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::task::Poll;

use slates_db::catalog::Principal;
use slates_rt::TaskId;
use slates_rt::error::RtError;
use slates_rt::futures::{cancel, detach, now_ns, sleep, spawn_child, step_budget_ns, yield_now};
use slates_rt::shard::Kept;
use slates_rt::tcp::{OwnedStream, TcpListener, TcpStream};
use slates_ssh::command::Command as Asked;
use slates_ssh::entropy::SystemEntropy;
use slates_ssh::hostkey::{ED25519_SEED_LEN, HostKey};
use slates_ssh::keylife::{RECOMMENDED_KEY_TIME_NS, UsageCap};
use slates_ssh::packet::MAX_PACKET_EVERY_PEER_ACCEPTS;
use slates_ssh::session::{Session, SessionConfig, SessionEvent};
use slates_ssh::transport::TransportConfig;
use slates_ssh::userauth::{KeyHolders, RECOMMENDED_FAILURE_LIMIT};

use crate::vcs_http::Bounds;
use crate::vcs_http::git::Located;
use crate::vcs_http::seats::{OverdueMark, SeatTable, Seating};
use site::{ClientGone, Command, Dispatched, Next, Refused, SshSite};
use waits::{Overdue, Phase, PhaseWaits, Tracker};

impl OverdueMark for Overdue {
  fn since_ns(self) -> u64 {
    self.since_ns
  }
}

/// Format: nanoseconds in a millisecond, as a rekey's log line names its times.
const NS_PER_MS: u64 = 1_000_000;

/// Derived: the transport's packet cap: the size every peer accepts (RFC 4253 §6.1: "All implementations MUST be able to
/// process packets with ... a total packet size of 35000 bytes or less"). A larger cap buys nothing from OpenSSH, whose
/// session channels carry packets of 32 KiB (`CHAN_SES_PACKET_DEFAULT` in `channels.h`) \[C\], and every byte past it is
/// held per connection.
const PACKET_CAP: usize = MAX_PACKET_EVERY_PEER_ACCEPTS;
/// Derived: the bytes one read takes from a connection's socket: a packet cap, so a read never splits a packet it could
/// have taken whole.
const READ_BYTES: usize = PACKET_CAP;

/// Derived: the window a connection's session channel offers over an edge whose room is `room`
/// (`SessionConfig::channel_window`): the room, as much of it as the window's 32-bit field holds (RFC 4254 §5.1). A
/// command that bounds the input it holds bounds it by this (Mercurial's, `hg`).
fn channel_window(room: u64) -> u32 {
  u32::try_from(room).unwrap_or(u32::MAX)
}

/// Format: the refusal counts the edge keeps in the daemon's status report beside its own [`Counts`] (banned item 9:
/// every connection ended other than by its client is counted by its reason).
const SPAWN_REFUSED: &str = "vcs_ssh.spawn";
/// A connection task that could not be detached, which keeps its slot until its listener ends.
const NOT_DETACHED: &str = "vcs_ssh.detach";
/// A connection no session could be made for.
const NO_SESSION: &str = "vcs_ssh.no_session";
/// A connection whose round trip the kernel could not give.
const NO_ROUND_TRIP: &str = "vcs_ssh.no_round_trip";
/// An overdue connection reaped for a new one.
const REAPED: &str = "vcs_ssh.reaped";
/// A reaped connection whose task could not be cancelled (already gone).
const NOT_REAPED: &str = "vcs_ssh.not_reaped";
/// A connection whose socket failed.
const SOCKET_FAILED: &str = "vcs_ssh.socket";
/// A move its target shard's control channel refused: the socket's handle dropped with the spawn, so the connection
/// closed.
const MOVE_REFUSED: &str = "vcs_ssh.move_refused";
/// A connection that arrived on a shard keeping no edge state, or whose socket could not be adopted there.
const ARRIVAL_LOST: &str = "vcs_ssh.arrival_lost";
/// A connection that arrived on a shard whose seats were all taken with as many arrivals already waiting as it has
/// seats: closed.
const ARRIVAL_REFUSED: &str = "vcs_ssh.arrival_refused";

/// Why an edge cannot serve, or stopped serving.
#[derive(Debug)]
pub(crate) enum EdgeRefused {
  /// The edge's state is not on the shard serving it: kept on another shard, or its shard gone.
  StateGone,
  /// The listener failed.
  Listener(RtError),
}

impl std::fmt::Display for EdgeRefused {
  /// The refusal as the daemon's log line names it.
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      EdgeRefused::StateGone => formatter.write_str("the SSH edge's state is not on its shard"),
      EdgeRefused::Listener(error) => write!(formatter, "the SSH edge's listener failed: {error}"),
    }
  }
}

/// The host key's seed, overwritten with zeros when dropped (as `slates_ssh::kex::Secret` is): the edge's own, and each
/// copy the daemon's start holds on its way there ([`daemon_edge`]).
struct HostSeed([u8; ED25519_SEED_LEN]);

impl Drop for HostSeed {
  fn drop(&mut self) {
    self.0.fill(0);
    std::hint::black_box(&self.0);
  }
}

/// What an edge has counted: its non-vacuity counters, which its tests read.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Counts {
  /// Connections accepted.
  pub(crate) accepted: u64,
  /// Times the listener held an accepted connection with every seat taken.
  pub(crate) full: u64,
  /// Waits that passed their bound, marking their connection overdue.
  pub(crate) overdue: u64,
  /// Overdue connections reaped for a new one.
  pub(crate) reaped: u64,
  /// Connections whose socket failed, or for which no session or round trip could be had.
  pub(crate) failed: u64,
  /// Connections the session refused (a protocol error, a failed exchange, too many authentication failures).
  pub(crate) refused: u64,
  /// `exec`s refused by the site.
  pub(crate) commands_refused: u64,
  /// Commands run to their exit.
  pub(crate) commands_run: u64,
  /// Connections this shard moved to their repository's shard.
  pub(crate) moved: u64,
  /// Connections that moved to this shard and took a seat here.
  pub(crate) arrived: u64,
  /// Connections that moved to this shard and were closed with every seat taken and the arrivals' bound reached.
  pub(crate) arrivals_refused: u64,
}

/// An edge's state on its shard, shared by its listener and its connections through a [`Kept`] handle: what bounds it,
/// its host key, its O(1) seat table, every phase's learned waits, and its counts.
/// Nothing in it is lent across a wait.
pub(crate) struct EdgeState {
  /// The edge's bounds.
  bounds: Bounds,
  /// The host key's seed: each connection's key is made from it. None on a shard that only seats connections that moved
  /// there ([`EdgeState::arrivals`]), which makes no session.
  host_seed: Option<HostSeed>,
  /// O(1) free-list seat table, O(log K) overdue index, and strict-FIFO wake-one waiters.
  seats: RefCell<SeatTable<Overdue>>,
  /// The connections that moved here and wait for a seat: at most as many as the shard has seats.
  arriving: Cell<usize>,
  /// Every phase's learned waits.
  waits: RefCell<PhaseWaits>,
  /// The counts.
  counts: Cell<Counts>,
  /// The writes waiting on their clients now, each from its first pend until it ends or is dropped ([`WriteWaiting`]):
  /// at most one a seat.
  writes_waiting: Cell<u64>,
  /// A key time a test gives its sessions in place of the RFC's hour, so its rekeys come within the test.
  #[cfg(test)]
  key_time_for_test: Cell<Option<u64>>,
}

impl EdgeState {
  /// An edge's state on a listener shard: `bounds`, and the seed of its Ed25519 host key.
  pub(crate) fn new(bounds: Bounds, host_seed: [u8; ED25519_SEED_LEN]) -> EdgeState {
    EdgeState::of(bounds, Some(HostSeed(host_seed)))
  }

  /// An edge's state on a shard that only seats connections that moved there (the module doc): `bounds`, and no host
  /// key, since it makes no session.
  pub(crate) fn arrivals(bounds: Bounds) -> EdgeState {
    EdgeState::of(bounds, None)
  }

  /// An edge's state of `bounds` whose sessions' host key is made from `host_seed`, if it makes any.
  fn of(bounds: Bounds, host_seed: Option<HostSeed>) -> EdgeState {
    EdgeState {
      bounds,
      host_seed,
      seats: RefCell::new(SeatTable::new(bounds.connections)),
      arriving: Cell::new(0),
      waits: RefCell::new(PhaseWaits::default()),
      counts: Cell::new(Counts::default()),
      writes_waiting: Cell::new(0),
      #[cfg(test)]
      key_time_for_test: Cell::new(None),
    }
  }

  /// What the edge has counted.
  pub(crate) fn counts(&self) -> Counts {
    self.counts.get()
  }

  /// The writes waiting on their clients now ([`WRITES_WAITING`]).
  pub(crate) fn writes_waiting(&self) -> u64 {
    self.writes_waiting.get()
  }

  /// The connections being served: the seats taken, in O(1).
  pub(crate) fn serving(&self) -> usize {
    self.seats.try_borrow().map_or(0, |seats| seats.serving())
  }

  /// How many of `phase`'s waits completed and how many of its connections were reaped; nothing while the waits are lent,
  /// which is never across a wait.
  pub(crate) fn learned(&self, phase: Phase) -> (u64, u64) {
    self
      .waits
      .try_borrow()
      .map_or((0, 0), |waits| (waits.samples(phase), waits.reaps(phase)))
  }

  /// How many back-offs `phase` has taken from reaps of proven connections; nothing while the waits are lent.
  pub(crate) fn backoffs(&self, phase: Phase) -> u64 {
    self
      .waits
      .try_borrow()
      .map_or(0, |waits| waits.generation(phase))
  }

  /// The key time a new session's key is replaced at: RFC 4253 §9's hour (the module doc), whatever earlier sessions
  /// lived.
  pub(crate) fn key_time_ns(&self) -> u64 {
    #[cfg(test)]
    if let Some(key_time_ns) = self.key_time_for_test.get() {
      return key_time_ns;
    }
    RECOMMENDED_KEY_TIME_NS
  }

  /// The edge's sessions' keys replaced after `key_time_ns` instead of the RFC's hour: a test's, so its rekeys come
  /// within it.
  #[cfg(test)]
  pub(crate) fn with_key_time_ns(self, key_time_ns: u64) -> EdgeState {
    self.key_time_for_test.set(Some(key_time_ns));
    self
  }

  /// Changes the counts.
  fn count(&self, change: impl FnOnce(&mut Counts)) {
    let mut counts = self.counts.get();
    change(&mut counts);
    self.counts.set(counts);
  }

  /// Runs `f` over the learned waits; none while they are lent, which is never across a wait.
  fn with_waits<R>(&self, f: impl FnOnce(&mut PhaseWaits) -> R) -> Option<R> {
    self
      .waits
      .try_borrow_mut()
      .ok()
      .map(|mut waits| f(&mut waits))
  }

  /// Runs `f` over the seat table; none while it is lent, which is never across a wait.
  fn with_seats<R>(&self, f: impl FnOnce(&mut SeatTable<Overdue>) -> R) -> Option<R> {
    self
      .seats
      .try_borrow_mut()
      .ok()
      .map(|mut seats| f(&mut seats))
  }

  /// Allocates a unique FIFO waiter id for one wait operation.
  fn allocate_waiter(&self) -> Option<u64> {
    self.with_seats(SeatTable::allocate_waiter)
  }

  /// Claims a free seat immediately in O(1), if one is available.
  fn claim_free(&self) -> Option<usize> {
    self.with_seats(SeatTable::claim_free).flatten()
  }

  /// Removes a cancelled waiter and passes the wake baton if a seat or overdue target is available.
  fn cancel_waiter(&self, waiter: u64) {
    if let Some(waker) = self
      .with_seats(|seats| seats.cancel_waiter(waiter))
      .flatten()
    {
      waker.wake();
    }
  }

  /// Admits one more connection that moved here to wait for a seat, while fewer than the shard's seats wait.
  fn admit_arrival(&self) -> bool {
    let arriving = self.arriving.get();
    if arriving >= self.bounds.connections {
      return false;
    }
    self.arriving.set(arriving.saturating_add(1));
    true
  }

  /// One connection that waited here for a seat stopped waiting.
  fn arrival_seated(&self) {
    self.arriving.set(self.arriving.get().saturating_sub(1));
  }

  /// How a connection waiting for a seat stands: a free seat claimed atomically in O(1); or, with every seat taken,
  /// the most overdue connection not already being reaped (O(log K), its reap counted, teaching nothing and backing
  /// its phase off); or a FIFO wait. A first look with every seat taken (`first`) is counted.
  fn seating(&self, waiter: u64, waker: &std::task::Waker, first: bool) -> Seating {
    let Some((seating, reaped)) = self.with_seats(|seats| seats.seating(waiter, waker)) else {
      return Seating::Wait;
    };
    if matches!(seating, Seating::Free(_)) {
      return seating;
    }
    if first {
      self.count(|counts| counts.full = counts.full.saturating_add(1));
    }
    if let Some(overdue) = reaped {
      let _ = self.with_waits(|waits| waits.reap(&overdue));
      self.count(|counts| counts.reaped = counts.reaped.saturating_add(1));
    }
    seating
  }

  /// Records the task serving seat `slot`.
  fn set_task(&self, slot: usize, task: TaskId) {
    let _ = self.with_seats(|seats| seats.set_task(slot, task));
  }

  /// Marks seat `slot`'s connection overdue as `overdue` says, or clears its mark (`None`); a mark wakes one waiter.
  fn mark(&self, slot: usize, overdue: Option<Overdue>) {
    let (marked, wake) = self
      .with_seats(|seats| seats.mark(slot, overdue))
      .unwrap_or((false, None));
    if marked && overdue.is_some() {
      self.count(|counts| counts.overdue = counts.overdue.saturating_add(1));
    }
    if let Some(waker) = wake {
      waker.wake();
    }
  }

  /// Gives seat `slot` back in O(1), waking one waiter if any waits for one.
  fn give_back(&self, slot: usize) {
    if let Some(waker) = self.with_seats(|seats| seats.give_back(slot)).flatten() {
      waker.wake();
    }
  }

  /// A session for a connection accepted at `now_ns` whose keys' lookup is `keys`; none when none can be made, or this
  /// shard's edge holds no host key ([`EdgeState::arrivals`]).
  fn session<K: KeyHolders>(&self, keys: K, now_ns: u64) -> Option<Session<SystemEntropy, K>> {
    let host_key = HostKey::ed25519_from_seed(&self.host_seed.as_ref()?.0).ok()?;
    let config = SessionConfig {
      transport: TransportConfig {
        packet_cap: PACKET_CAP,
        banner: Vec::new(),
        comments: None,
        key_time_ns: self.key_time_ns(),
        usage_cap: UsageCap::default(),
        extensions: Vec::new(),
      },
      banner: None,
      failure_limit: RECOMMENDED_FAILURE_LIMIT,
      channel_window: channel_window(self.bounds.room),
    };
    Session::new(config, host_key, SystemEntropy::new(), keys, now_ns).ok()
  }
}

/// A connection's seat among those its edge serves at once: claimed atomically when handed out and given back when
/// this drops, however the connection leaves, waking one waiter if any waits for one.
struct Seat {
  /// The edge.
  state: Kept<EdgeState>,
  /// Which seat.
  slot: usize,
}

impl Seat {
  /// Wraps a seat `slot` already claimed from `state`'s table.
  fn from_claimed(state: Kept<EdgeState>, slot: usize) -> Seat {
    Seat { state, slot }
  }
}

impl Drop for Seat {
  fn drop(&mut self) {
    let slot = self.slot;
    // Off its shard (the runtime gone) no edge is left to give the seat back to.
    let _ = self.state.with(|state| state.give_back(slot));
  }
}

/// Removes a waiter from the FIFO queue on drop and passes the wake baton if cancelled without claiming a seat.
struct SeatWaitGuard {
  state: Kept<EdgeState>,
  waiter: u64,
  claimed: bool,
}

impl Drop for SeatWaitGuard {
  fn drop(&mut self) {
    if !self.claimed {
      let waiter = self.waiter;
      let _ = self.state.with(|state| state.cancel_waiter(waiter));
    }
  }
}

thread_local! {
  /// This shard's edge state, once kept here ([`keep_here`]): where a connection that moves here is seated.
  static HERE: Cell<Option<Kept<EdgeState>>> = const { Cell::new(None) };
}

/// Keeps `state` on this shard for its life as the shard's SSH edge (the module doc): the listener's shard keeps the
/// one with the host key ([`EdgeState::new`]), every other shard one without ([`EdgeState::arrivals`]), so a connection
/// that moves to a shard finds its seats there. Called once a shard, at the daemon's start; refused off a shard's
/// thread.
pub(crate) fn keep_here(state: EdgeState) -> Result<Kept<EdgeState>, RtError> {
  let kept = slates_rt::registry::with_current(|context| context.keep(state))
    .ok_or(RtError::NotOnShardThread)??;
  HERE.with(|here| here.set(Some(kept)));
  Ok(kept)
}

/// This shard's edge state, if one was kept here.
pub(crate) fn here() -> Option<Kept<EdgeState>> {
  HERE.with(Cell::get)
}

/// Format: the status row of the writes this shard's SSH edge has waiting on their clients now (A-859; main 01a20182's
/// ruling (a) of 2026-11-23 20:08): a reading at the report, not a count, each write from its first pend to its end
/// ([`WriteWaiting`]).
pub(crate) const WRITES_WAITING: &str = "vcs_ssh.writes_waiting";

/// [`WRITES_WAITING`]'s reading on this shard: none where no edge is kept here.
pub(crate) fn writes_waiting_here() -> u64 {
  here()
    .and_then(|edge| edge.with(EdgeState::writes_waiting))
    .unwrap_or(0)
}

/// A write of the edge waiting on its client, counted live in the edge's state ([`WRITES_WAITING`]) from its first pend
/// until it ends or is dropped, the session's timer coming due or its connection reaped included.
struct WriteWaiting(Kept<EdgeState>);

impl WriteWaiting {
  /// Counts a write of `state`'s edge waiting.
  fn begin(state: Kept<EdgeState>) -> WriteWaiting {
    state.with(|state| {
      state
        .writes_waiting
        .set(state.writes_waiting.get().saturating_add(1));
    });
    WriteWaiting(state)
  }
}

impl Drop for WriteWaiting {
  fn drop(&mut self) {
    self.0.with(|state| {
      state
        .writes_waiting
        .set(state.writes_waiting.get().saturating_sub(1));
    });
  }
}

/// Waits, holding an accepted connection, until a seat is claimed for it (the module doc): at once below the bound;
/// with every seat taken, by reaping the most overdue connection, or once a seat comes back or a connection becomes
/// overdue.
async fn seat_for(state: Kept<EdgeState>) -> Result<Seat, EdgeRefused> {
  if let Some(slot) = state
    .with(EdgeState::claim_free)
    .ok_or(EdgeRefused::StateGone)?
  {
    return Ok(Seat::from_claimed(state, slot));
  }
  let waiter = state
    .with(EdgeState::allocate_waiter)
    .ok_or(EdgeRefused::StateGone)?
    .ok_or(EdgeRefused::StateGone)?;
  let mut guard = SeatWaitGuard {
    state,
    waiter,
    claimed: false,
  };
  let mut first = true;
  let slot = std::future::poll_fn(|cx| {
    let seating = state.with(|state| state.seating(waiter, cx.waker(), first));
    first = false;
    match seating {
      Some(Seating::Free(slot)) => {
        guard.claimed = true;
        Poll::Ready(Ok(slot))
      }
      Some(Seating::Reap(task)) => {
        // Its seat comes back, waking a waiter, as the cancellation drops its task.
        if let Some(task) = task
          && cancel(task).is_err()
        {
          crate::fleet::count_refusal(NOT_REAPED);
        }
        crate::fleet::count_refusal(REAPED);
        Poll::Pending
      }
      Some(Seating::Wait) => Poll::Pending,
      None => Poll::Ready(Err(EdgeRefused::StateGone)),
    }
  })
  .await?;
  Ok(Seat::from_claimed(state, slot))
}

/// Serves the edge `state` keeps on `listener` until the listener fails or its task ends (the module doc): each
/// connection a child task, its keys and commands those of a site `site` makes for it, here or on the shard it moves to.
/// Refused at once when `state` is not on this shard.
pub(crate) async fn serve<S, M>(
  listener: TcpListener,
  state: Kept<EdgeState>,
  site: M,
) -> Result<(), EdgeRefused>
where
  S: SshSite + 'static,
  S::Keys: Send + 'static,
  S::Command: Send + 'static,
  M: Fn() -> S + Clone + Send + 'static,
{
  state.with(|_| ()).ok_or(EdgeRefused::StateGone)?;
  let mut batch_start_ns = now_ns();
  loop {
    let stream = match listener.accept_now().map_err(EdgeRefused::Listener)? {
      Some(stream) => stream,
      None => {
        listener
          .wait_readable()
          .await
          .map_err(EdgeRefused::Listener)?;
        batch_start_ns = now_ns();
        continue;
      }
    };
    let _ =
      state.with(|state| state.count(|counts| counts.accepted = counts.accepted.saturating_add(1)));
    let Ok(round_trip) = stream.round_trip() else {
      let _ =
        state.with(|state| state.count(|counts| counts.failed = counts.failed.saturating_add(1)));
      crate::fleet::count_refusal(NO_ROUND_TRIP);
      continue;
    };
    let seat = seat_for(state).await?;
    let slot = seat.slot;
    let tracker = Tracker::new(round_trip);
    match spawn_child(drive(stream, site.clone(), seat, tracker)) {
      Ok(task) => {
        let _ = state.with(|state| state.set_task(slot, task));
        if detach(task).is_err() {
          crate::fleet::count_refusal(NOT_DETACHED);
        }
      }
      // The refused task's future, its seat with it, was dropped: the seat is given back.
      Err(_) => {
        crate::fleet::count_refusal(SPAWN_REFUSED);
      }
    }
    if step_budget_ns().is_some_and(|budget| now_ns().saturating_sub(batch_start_ns) >= budget) {
      yield_now().await;
      batch_start_ns = now_ns();
    }
  }
}

/// How a wait on a client ended: never at its bound, which only marks its connection overdue.
enum Waited<T> {
  /// It completed with this.
  Done(T),
  /// The session's own timer came first (a rekey by time): the wait goes on after it.
  Timer,
  /// No deadline could be armed (off the shard).
  Failed,
}

/// Awaits `work` with no end of its own: once `deadline_ns` passes with it still waiting, `overdue` is called, once, and
/// the same work goes on (never dropped mid-way, so a write past its deadline loses no byte it handed the kernel); and
/// once the session's timer `timer_ns` passes, the work is set aside for the session to run it. What ended the wait, and
/// whether it was overdue.
async fn awaited<F: Future>(
  work: F,
  deadline_ns: u64,
  timer_ns: Option<u64>,
  mut overdue: impl FnMut(),
) -> (Waited<F::Output>, bool) {
  let now = now_ns();
  let mut work = std::pin::pin!(work);
  let mut deadline = std::pin::pin!(sleep(deadline_ns.saturating_sub(now)));
  let mut timer = std::pin::pin!(sleep(
    timer_ns.map_or(0, |timer_ns| timer_ns.saturating_sub(now))
  ));
  let mut passed = false;
  std::future::poll_fn(|cx| {
    if let Poll::Ready(output) = work.as_mut().poll(cx) {
      return Poll::Ready((Waited::Done(output), passed));
    }
    if !passed {
      match deadline.as_mut().poll(cx) {
        Poll::Ready(Ok(())) => {
          passed = true;
          overdue();
        }
        Poll::Ready(Err(_)) => return Poll::Ready((Waited::Failed, passed)),
        Poll::Pending => {}
      }
    }
    if timer_ns.is_some() {
      match timer.as_mut().poll(cx) {
        Poll::Ready(Ok(())) => return Poll::Ready((Waited::Timer, passed)),
        Poll::Ready(Err(_)) => return Poll::Ready((Waited::Failed, passed)),
        Poll::Pending => {}
      }
    }
    Poll::Pending
  })
  .await
}

/// Why a connection's loop ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Why {
  /// Its client closed it, disconnected, or closed the channel: as the client meant.
  Closed,
  /// The session refused the client, and said why.
  Refused,
  /// The socket failed, or the edge's state left its shard.
  Failed,
}

/// How a connection's loop left: it ended, or it moves to the shard its repository lives on (the module doc).
enum Exit<C> {
  /// It ended.
  Ended(Why),
  /// It moves to runtime shard `shard`, carrying either an undispatched `exec` or an already-running command
  /// (`svnserve -t` once the client's URL names a repository on another shard).
  Moved {
    /// The shard.
    shard: u16,
    /// What resumes on the target shard.
    work: MovingWork<C>,
  },
}

/// What a migrated SSH connection resumes on its repository's owner shard.
enum MovingWork<C> {
  /// An `exec` not yet dispatched.
  Exec(Exec),
  /// A running command (such as `svnserve -t`) that learned its target shard mid-session.
  Running(Running<C>),
}

/// An `exec` a connection carries to the shard its repository lives on, where it is dispatched and answered.
struct Exec {
  /// The command.
  command: Asked,
  /// The `GIT_PROTOCOL` value sent before it.
  git_protocol: Option<Vec<u8>>,
}

/// A running command, or the refusal standing in for one, and what it waits for.
struct Running<C> {
  /// The command; none for a refused `exec` or a failed command, whose words alone are sent.
  command: Option<C>,
  /// A refusal's or a failure's words not yet sent, on standard error.
  refusal: Vec<u8>,
  /// What it waits for.
  next: Next,
  /// Whether the channel took nothing it was offered: held until the session says it is writable.
  held: bool,
}

impl<C> Drop for Running<C> {
  /// Drops the running command first (releasing any pinned `svn+ssh` `FetchedPiece`) and then
  /// reclaims idle `Pieces::cached` retention on the owning shard back to zero (`A-955` R3
  /// follow-up #1).
  fn drop(&mut self) {
    self.command = None;
    let _ = crate::state::with_state(crate::vcs_store::svn_texts::reclaim_if_idle);
  }
}

impl<C: Command> Running<C> {
  /// A command just started.
  fn started(command: C) -> Self {
    Self {
      command: Some(command),
      refusal: Vec::new(),
      next: Next::More,
      held: false,
    }
  }

  /// A refused `exec`: its words, then its status.
  fn refused(refused: Refused) -> Self {
    Self {
      command: None,
      refusal: refused.stderr,
      next: Next::Exited(refused.exit_status),
      held: false,
    }
  }

  /// Whether anything it wrote is not yet sent.
  fn unsent(&self) -> bool {
    match &self.command {
      Some(command) => {
        let (stderr, stdout) = command.output();
        !stderr.is_empty() || !stdout.is_empty()
      }
      None => !self.refusal.is_empty(),
    }
  }

  /// Whether it is still taking input: a command that has not exited.
  fn taking(&mut self) -> Option<&mut C> {
    if matches!(self.next, Next::Exited(_)) {
      return None;
    }
    self.command.as_mut()
  }
}

/// What one turn of the command did.
enum Turn {
  /// It moved: output written to the channel, or the command asked again.
  Moved,
  /// The running command asked to migrate this connection to runtime shard `shard`.
  Move(u16),
  /// It waits on the client: for input, or for the channel's room.
  Client,
  /// Nothing runs.
  Idle,
}

thread_local! {
  /// Shard-local read scratch shared by every SSH connection on this shard thread: connections only touch it
  /// synchronously inside `read_now` (never across an `.await`), eliminating one permanent `READ_BYTES` heap buffer
  /// per idle connection.
  static SSH_READ_SCRATCH: std::cell::RefCell<Vec<u8>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// One connection: its socket, its session, its site, its waits, the principal its key proved, its command, and when
/// it was accepted.
struct Link<S: SshSite> {
  /// The socket.
  stream: TcpStream,
  /// The client's bytes read and not yet taken by the session.
  unread: Vec<u8>,
  /// The session.
  session: Session<SystemEntropy, S::Keys>,
  /// The site.
  site: S,
  /// The edge.
  state: Kept<EdgeState>,
  /// The connection's seat.
  slot: usize,
  /// The connection's waits.
  tracker: Tracker,
  /// The phase it is in.
  phase: Phase,
  /// The principal its key proved.
  principal: Option<Principal>,
  /// Its command, once its `exec` was dispatched.
  running: Option<Running<S::Command>>,
  /// When its listener accepted it, on whichever shard it is served now: its lifetime's start.
  accepted_ns: u64,
}

impl<S: SshSite> Link<S> {
  /// Runs `f` over the connection's waits and the edge's learned ones; none off the edge's shard.
  fn learning<R>(&mut self, f: impl FnOnce(&mut Tracker, &mut PhaseWaits) -> R) -> Option<R> {
    let tracker = &mut self.tracker;
    self
      .state
      .with(|state| state.with_waits(|waits| f(&mut *tracker, waits)))
      .flatten()
  }

  /// The connection moves into `phase` now.
  fn enter(&mut self, phase: Phase) {
    let now = now_ns();
    self.phase = phase;
    let _ = self.learning(|tracker, waits| tracker.observe(phase, now, waits));
  }

  /// Where a wait in the connection's phase starting now passes its bound ([`Tracker::deadline_ns`]), and the mark its
  /// connection takes then: `Failed` off the edge's shard, where no wait can be kept.
  fn armed(&mut self) -> Result<(u64, Overdue), Why> {
    let (now, phase) = (now_ns(), self.phase);
    let granularity_ns = self
      .state
      .with(|state| state.bounds.granularity_ns())
      .ok_or(Why::Failed)?;
    let deadline_ns = self
      .learning(|tracker, waits| tracker.deadline_ns(phase, now, granularity_ns, waits))
      .ok_or(Why::Failed)?;
    Ok((deadline_ns, self.tracker.overdue(phase, deadline_ns)))
  }

  /// What marks the connection's seat overdue as `overdue` says, when its wait passes its bound.
  fn marker(&self, overdue: Overdue) -> impl FnMut() + use<S> {
    let (state, slot) = (self.state, self.slot);
    move || {
      let _ = state.with(|state| state.mark(slot, Some(overdue)));
    }
  }

  /// A wait ended: its overdue mark, if it took one, cleared; and, completed, a running silence heard (however late).
  fn settle<T>(&mut self, (waited, overdue): (Waited<T>, bool)) -> Result<Option<T>, Why> {
    if overdue {
      let slot = self.slot;
      let _ = self.state.with(|state| state.mark(slot, None));
    }
    match waited {
      Waited::Done(value) => {
        let now = now_ns();
        let _ = self.learning(|tracker, waits| tracker.heard(now, waits));
        Ok(Some(value))
      }
      Waited::Timer => Ok(None),
      Waited::Failed => {
        self.tracker.abandon();
        Err(Why::Failed)
      }
    }
  }

  /// Runs the connection until it ends or moves to its repository's shard (the module doc's loop).
  async fn run(&mut self) -> Exit<S::Command> {
    loop {
      if let Some(exit) = self.pass().await {
        return exit;
      }
    }
  }

  /// One pass of the loop: pending output written, or the session's end, an event, unread bytes fed, or a turn and a
  /// read; how the connection left if it did, `None` to go round again.
  async fn pass(&mut self) -> Option<Exit<S::Command>> {
    if let Some(rekeyed) = self.session.take_rekey() {
      // A-745 (main's order): every key exchange after the first is logged with what started it.
      slates_machine::log_line!(
        "slates-server: SSH key exchange begun by {:?} after {} ms of its key, {} packets, {} blocks and {} bytes \
         sealed, {} packets, {} blocks and {} bytes opened, the key time {} ms",
        rekeyed.trigger,
        rekeyed.served_ns / NS_PER_MS,
        rekeyed.sealed.packets,
        rekeyed.sealed.blocks,
        rekeyed.sealed.bytes,
        rekeyed.opened.packets,
        rekeyed.opened.blocks,
        rekeyed.opened.bytes,
        rekeyed.key_time_ns / NS_PER_MS
      );
    }
    // The session's timer (its key time) runs in every pass that finds it due, not only in a wait that races it: a
    // client that takes every write at once never parks the loop, and its keys must still be replaced on time.
    let now = now_ns();
    if self.session.next_timer_ns().is_some_and(|due| due <= now)
      && self.session.poll_timers(now).is_err()
    {
      return Some(Exit::Ended(Why::Refused));
    }
    if !self.session.pending_output().is_empty() {
      return self.write().await.err().map(Exit::Ended);
    }
    if self.session.is_closed() {
      return Some(Exit::Ended(Why::Refused));
    }
    if let Some(event) = self.session.poll_event() {
      return self.on_event(event).await;
    }
    if !self.unread.is_empty() && self.feed() {
      return None;
    }
    self.turn_and_read().await
  }

  /// The loop's turn, then a read unless the connection moved; how it left if it did.
  async fn turn_and_read(&mut self) -> Option<Exit<S::Command>> {
    match self.turn().await {
      Ok(Turn::Moved) => return None,
      Ok(Turn::Move(shard)) => {
        let Some(running) = self.running.take() else {
          return Some(Exit::Ended(Why::Failed));
        };
        return Some(Exit::Moved {
          shard,
          work: MovingWork::Running(running),
        });
      }
      Ok(Turn::Client | Turn::Idle) => {}
      Err(why) => return Some(Exit::Ended(why)),
    }
    self.read().await.err().map(Exit::Ended)
  }

  /// Writes what the kernel takes of what the session has to send, within the phase's wait: the client's room is waited
  /// for, and the session gives back exactly the bytes taken. The write is cancel-safe (`TcpStream::write_some`), so the
  /// session's timer coming due while it waits drops a write that took nothing; a write that took part of the bytes
  /// returned their count first. The edge once raced `write_all`, which loses its count when dropped: a rekey timer
  /// that came due mid-write wrote the taken part again, and the client's MAC failed (main 01a20182's order,
  /// 2026-11-21).
  async fn write(&mut self) -> Result<(), Why> {
    let (deadline_ns, overdue) = self.armed()?;
    let bytes = self.session.pending_output().to_vec();
    let marker = self.marker(overdue);
    let timer_ns = self.session.next_timer_ns();
    // A-859 part A on SSH: the write's time and whether it found the socket full, as the HTTP edge's `Socket::write`
    // says them, heard by the command it carries (`site::Command::paced`).
    let started_ns = now_ns();
    let pended = core::cell::Cell::new(false);
    let outcome = {
      let mut write = std::pin::pin!(self.stream.write_some(&bytes));
      // A-859: the write's first pend counted live, then heard by the command, where an operator and a test can see a
      // write waiting on its client; the count held until the write ends or is dropped.
      let (state, running) = (self.state, &mut self.running);
      let mut waiting = None;
      let watched = std::future::poll_fn(|cx| {
        let polled = write.as_mut().poll(cx);
        pended.set(pended.get() || polled.is_pending());
        if polled.is_pending() && waiting.is_none() {
          waiting = Some(WriteWaiting::begin(state));
          if let Some(command) = running
            .as_mut()
            .and_then(|running| running.command.as_mut())
          {
            command.write_waits();
          }
        }
        polled
      });
      awaited(watched, deadline_ns, timer_ns, marker).await
    };
    match self.settle(outcome)? {
      // A socket that takes every write at once never parks the connection, so the loop yields after each: one write
      // and one offer a poll, however fast the client reads (main 01a20182's fixture round, 2026-11-21: one poll of an
      // SSH clone ran 3.5 s in `vcs_ssh::offer`, the daemon killed mid-answer).
      Some(Ok(taken)) => {
        let sent = crate::vcs_store::upload::Sent {
          bytes: u64::try_from(taken).unwrap_or(u64::MAX),
          ns: now_ns().saturating_sub(started_ns),
          waited: pended.get(),
        };
        if let Some(command) = self
          .running
          .as_mut()
          .and_then(|running| running.command.as_mut())
        {
          command.paced(sent);
        }
        let consumed = self.session.consume_output(taken).map_err(|_| Why::Refused);
        yield_now().await;
        consumed
      }
      Some(Err(_)) => {
        self.tracker.abandon();
        Err(Why::Failed)
      }
      // The write waited for the session's timer to come due and took nothing: the timer runs, and the bytes are
      // written again.
      None => self.session.poll_timers(now_ns()).map_err(|_| Why::Refused),
    }
  }

  /// Reads whatever bytes are currently queued on the stream into `self.unread` via [`SSH_READ_SCRATCH`].
  fn read_now_into_unread(&mut self) -> Result<Option<usize>, RtError> {
    SSH_READ_SCRATCH.with(|cell| {
      let mut buf = cell.borrow_mut();
      if buf.len() < READ_BYTES {
        buf.resize(READ_BYTES, 0);
      }
      match self.stream.read_now(buf.as_mut_slice()) {
        Ok(Some(count)) => {
          if count > 0 {
            self
              .unread
              .extend_from_slice(buf.get(..count).unwrap_or_default());
          }
          Ok(Some(count))
        }
        Ok(None) => Ok(None),
        Err(error) => Err(error),
      }
    })
  }

  /// Reads the client's bytes into the session via [`SSH_READ_SCRATCH`], within the phase's wait and the session's
  /// own timer, holding zero per-connection read buffer while waiting; the client's close ends the loop.
  async fn read(&mut self) -> Result<(), Why> {
    let (deadline_ns, overdue) = self.armed()?;
    let mut marker = self.marker(overdue);
    let timer_ns = self.session.next_timer_ns();
    let mut marked = false;
    let waited = loop {
      match self.read_now_into_unread() {
        Ok(Some(count)) => break Waited::Done(Ok(count)),
        Err(error) => break Waited::Done(Err(error)),
        Ok(None) => {
          let (ready, was_overdue) = awaited(
            self.stream.wait_readable(),
            deadline_ns,
            timer_ns,
            &mut marker,
          )
          .await;
          marked |= was_overdue;
          match ready {
            Waited::Done(Ok(())) => {}
            Waited::Done(Err(error)) => break Waited::Done(Err(error)),
            Waited::Timer => break Waited::Timer,
            Waited::Failed => break Waited::Failed,
          }
        }
      }
    };
    match self.settle((waited, marked))? {
      Some(Ok(0)) => {
        // The client left: a closing connection's wait ends as it should; any other wait's true length is unknown.
        if self.phase == Phase::Closing {
          let now = now_ns();
          let _ = self.learning(|tracker, waits| tracker.end(now, waits));
        } else {
          self.tracker.abandon();
        }
        Err(Why::Closed)
      }
      Some(Ok(_)) => {
        self.feed();
        Ok(())
      }
      Some(Err(_)) => {
        self.tracker.abandon();
        Err(Why::Failed)
      }
      None => self.session.poll_timers(now_ns()).map_err(|_| Why::Refused),
    }
  }

  /// Hands the unread bytes to the session: whether it took any. The edge's own work on the handshake is counted into
  /// the connection's first measurement, and the handshake ends when the bytes established the transport.
  fn feed(&mut self) -> bool {
    let _doing = slates_rt::futures::doing("vcs_ssh::feed");
    let started_ns = now_ns();
    let taken = match self.session.receive(&self.unread, started_ns) {
      Ok(taken) => taken,
      Err(_) => {
        // The session refused the client and queued its disconnect: nothing more of the client's is read.
        self.unread.clear();
        return true;
      }
    };
    let worked_ns = now_ns().saturating_sub(started_ns);
    self.tracker.worked(worked_ns);
    self.unread.drain(..taken.min(self.unread.len()));
    if self.unread.is_empty() {
      self.unread = Vec::new();
    }
    if self.phase == Phase::Handshake && self.session.transport().is_established() {
      self.enter(Phase::Authentication);
    }
    taken > 0
  }

  /// Takes one session event: the loop's exit when it ends the connection or moves it.
  async fn on_event(&mut self, event: SessionEvent<Principal>) -> Option<Exit<S::Command>> {
    match event {
      SessionEvent::Authenticated(authenticated) => {
        self.principal = Some(authenticated.principal);
        let _ = self.learning(|tracker, waits| tracker.prove(waits));
        self.enter(Phase::Setup);
      }
      SessionEvent::KeyWanted(wanted) => {
        let holding = self
          .site
          .lookup(&wanted.user, &wanted.key, &wanted.blob)
          .await;
        if self.session.key_resolved(holding).is_err() {
          return Some(Exit::Ended(Why::Refused));
        }
      }
      SessionEvent::Exec {
        command,
        git_protocol,
      } => return self.located(command, git_protocol),
      SessionEvent::Data(run) => return self.on_data(&run).await.map(Exit::Ended),
      SessionEvent::Eof => self.on_eof(),
      SessionEvent::Writable => {
        if let Some(running) = self.running.as_mut() {
          running.held = false;
        }
      }
      SessionEvent::ChannelClosed => {
        let now = now_ns();
        let _ = self.learning(|tracker, waits| tracker.end(now, waits));
        return Some(Exit::Ended(Why::Closed));
      }
      SessionEvent::Disconnected { .. } => {
        self.tracker.abandon();
        return Some(Exit::Ended(Why::Closed));
      }
    }
    None
  }

  /// The client's `exec`, where its repository lives (the module doc): on another shard, the connection moves there with
  /// the `exec` undecided; here, it is dispatched now. Only a connection whose key proved a principal moves: an `exec`
  /// without one is refused where it came.
  fn located(&mut self, command: Asked, git_protocol: Option<Vec<u8>>) -> Option<Exit<S::Command>> {
    if self.principal.is_some()
      && let Located::Elsewhere(shard) = self.site.locate(&command)
    {
      return Some(Exit::Moved {
        shard,
        work: MovingWork::Exec(Exec {
          command,
          git_protocol,
        }),
      });
    }
    self.on_exec(&command, git_protocol.as_deref());
    None
  }

  /// The client's `exec`: dispatched by the site for the proven principal, and accepted; run, or refused as its tool
  /// refuses. The session raises none before a proof; one without a principal is refused as a failed request.
  fn on_exec(&mut self, command: &Asked, git_protocol: Option<&[u8]>) {
    // A-740: a shard stuck in a connection's step names it.
    let _doing = slates_rt::futures::doing("vcs_ssh::exec");
    let Some(principal) = self.principal.as_ref() else {
      let _ = self.session.answer_exec(false);
      return;
    };
    let dispatched = self.site.dispatch(principal, command, git_protocol);
    if self.session.answer_exec(true).is_err() {
      return;
    }
    self.running = Some(match dispatched {
      Dispatched::Run(command) => Running::started(command),
      Dispatched::Refuse(refused) => {
        let _ = self.state.with(|state| {
          state.count(|counts| counts.commands_refused = counts.commands_refused.saturating_add(1));
        });
        Running::refused(refused)
      }
    });
    self.enter(Phase::Running);
  }

  /// The client's input: held by the command until a step consumes it; given back to the client's window at once when
  /// no command takes it (a refusal, an exit), as it is dropped.
  async fn on_data(&mut self, run: &[u8]) -> Option<Why> {
    let taken = self
      .running
      .as_mut()
      .and_then(Running::taking)
      .map(|command| command.input(run));
    match taken {
      Some(Ok(())) => {
        if let Some(running) = self.running.as_mut() {
          running.next = Next::More;
        }
      }
      Some(Err(refused)) => self.fail(refused),
      None => {
        if self.session.consumed(run.len()).is_err() {
          return Some(Why::Refused);
        }
      }
    }
    yield_now().await;
    None
  }

  /// The client's input ended.
  fn on_eof(&mut self) {
    if let Some(running) = self.running.as_mut()
      && let Some(command) = running.taking()
    {
      command.input_end();
      running.next = Next::More;
    }
  }

  /// The command failed: its words are sent, and it exits with its status.
  fn fail(&mut self, refused: Refused) {
    if let Some(running) = self.running.as_mut() {
      *running = Running::refused(refused);
    }
  }

  /// One turn of the command: what it wrote handed to the channel, a step asked of it, or its exit sent. A command that
  /// says it consumed input it was never given ends the connection.
  async fn turn(&mut self) -> Result<Turn, Why> {
    let Some(running) = self.running.as_mut() else {
      return Ok(Turn::Idle);
    };
    if running.held {
      return Ok(Turn::Client);
    }
    if running.unsent() {
      return self.offer();
    }
    let next = running.next;
    match next {
      Next::Exited(status) => Ok(self.exit(status)),
      Next::Input => Ok(Turn::Client),
      Next::Move(shard) => {
        running.next = Next::More;
        Ok(Turn::Move(shard))
      }
      Next::More => self.step().await,
    }
  }

  /// Offers what the command wrote to the channel: standard error first, then standard output. A send the session
  /// refuses (its connection closed, its channel finished or never running) ends the connection refused: nothing the
  /// command wrote can reach its client, and a send read as nothing taken would hold the connection for a
  /// [`SessionEvent::Writable`] that never comes.
  fn offer(&mut self) -> Result<Turn, Why> {
    let _doing = slates_rt::futures::doing("vcs_ssh::offer");
    let Some(running) = self.running.as_mut() else {
      return Ok(Turn::Idle);
    };
    let taken = match running.command.as_mut() {
      Some(command) => {
        let (stderr, stdout) = command.output();
        let taken_stderr = self.session.send_stderr(stderr).map_err(|_| Why::Refused)?;
        let taken_stdout = if taken_stderr == stderr.len() {
          self.session.send_data(stdout).map_err(|_| Why::Refused)?
        } else {
          0
        };
        command.sent(taken_stderr, taken_stdout);
        taken_stderr.saturating_add(taken_stdout)
      }
      None => {
        let taken = self
          .session
          .send_stderr(&running.refusal)
          .map_err(|_| Why::Refused)?;
        running.refusal.drain(..taken.min(running.refusal.len()));
        taken
      }
    };
    if taken == 0 {
      running.held = true;
      return Ok(Turn::Client);
    }
    Ok(Turn::Moved)
  }

  /// Steps the command and gives the input it consumed back to the client's window, then yields: one step a turn. The
  /// step is told when its client has gone (`site::ClientGone`), the client's bytes it took meanwhile kept after those
  /// already unread, at most one read in all ([`READ_BYTES`]), and fed to the session after it as a read's are.
  async fn step(&mut self) -> Result<Turn, Why> {
    let Some(command) = self
      .running
      .as_mut()
      .and_then(|running| running.command.as_mut())
    else {
      // A command-less run (a refusal, a failure) always has its exit queued, so it is never stepped.
      return Ok(Turn::Idle);
    };
    let kept = RefCell::new(Vec::new());
    let room = READ_BYTES.saturating_sub(self.unread.len());
    let stepped = command
      .step(ClientGone::watching(&self.stream, &kept, room))
      .await;
    self.unread.append(&mut kept.into_inner());
    match stepped {
      Ok(stepped) => {
        if stepped.consumed > 0 && self.session.consumed(stepped.consumed).is_err() {
          return Err(Why::Refused);
        }
        if let Next::Move(shard) = stepped.next {
          if let Some(running) = self.running.as_mut() {
            running.next = Next::More;
          }
          return Ok(Turn::Move(shard));
        }
        if let Some(running) = self.running.as_mut() {
          running.next = stepped.next;
        }
      }
      Err(refused) => self.fail(refused),
    }
    yield_now().await;
    Ok(Turn::Moved)
  }

  /// The command exited with `status` and its output is sent: `exit-status`, EOF and close, and the connection closes.
  fn exit(&mut self, status: u32) -> Turn {
    let _doing = slates_rt::futures::doing("vcs_ssh::exit");
    if self.session.finish(status).is_err() {
      return Turn::Idle;
    }
    let refused = self
      .running
      .take()
      .is_some_and(|running| running.command.is_none());
    if !refused {
      let _ = self.state.with(|state| {
        state.count(|counts| counts.commands_run = counts.commands_run.saturating_add(1));
      });
    }
    self.enter(Phase::Closing);
    Turn::Moved
  }
}

/// Serves one connection until it ends or moves to its repository's shard (the module doc's loop), its seat here given
/// back however it leaves; `make` makes its site here, and there.
async fn drive<S, M>(stream: TcpStream, make: M, seat: Seat, tracker: Tracker)
where
  S: SshSite + 'static,
  S::Keys: Send + 'static,
  S::Command: Send + 'static,
  M: Fn() -> S + Clone + Send + 'static,
{
  let accepted_ns = now_ns();
  let mut site = make();
  let keys = site.keys();
  let Some(session) = seat
    .state
    .with(|state| state.session(keys, accepted_ns))
    .flatten()
  else {
    crate::fleet::count_refusal(NO_SESSION);
    let _ = seat
      .state
      .with(|state| state.count(|counts| counts.failed = counts.failed.saturating_add(1)));
    return;
  };
  let mut link = Link {
    stream,
    unread: Vec::new(),
    session,
    site,
    state: seat.state,
    slot: seat.slot,
    tracker,
    phase: Phase::Handshake,
    principal: None,
    running: None,
    accepted_ns,
  };
  link.enter(Phase::Handshake);
  let exit = link.run().await;
  leave(link, seat, exit, make);
}

/// A connection's loop left as `exit` (the module doc): an end counted before its socket closes and its seat comes
/// back; or a move to its repository's shard, counted here, its seat here given back before the connection leaves.
fn leave<S, M>(link: Link<S>, seat: Seat, exit: Exit<S::Command>, make: M)
where
  S: SshSite + 'static,
  S::Keys: Send + 'static,
  S::Command: Send + 'static,
  M: Fn() -> S + Clone + Send + 'static,
{
  match exit {
    Exit::Ended(why) => {
      ended(&link, why);
      drop(link);
      drop(seat);
    }
    Exit::Moved { shard, work } => {
      let Link {
        stream,
        unread,
        session,
        state,
        tracker,
        phase,
        principal,
        accepted_ns,
        ..
      } = link;
      let _ =
        state.with(|state| state.count(|counts| counts.moved = counts.moved.saturating_add(1)));
      let _ = crate::state::with_state(crate::vcs_store::svn_texts::reclaim_if_idle);
      drop(seat);
      migrate::<S, M>(
        shard,
        Moving {
          stream: stream.into_owned(),
          session,
          unread,
          tracker,
          phase,
          principal,
          accepted_ns,
          work,
          make,
        },
      );
    }
  }
}

/// A connection on its way to the shard its repository lives on (the module doc): its socket's handle, its session with
/// the client's bytes it has not taken, its waits, its phase, its principal, when it was accepted, what resumes on the
/// target shard, and what makes its site there. Each part is plain data, so it moves whole.
struct Moving<K: KeyHolders, C, M> {
  /// The socket's handle, its readiness armed on no shard between awaits.
  stream: OwnedStream,
  /// The session.
  session: Session<SystemEntropy, K>,
  /// The client's bytes read and not yet taken by the session.
  unread: Vec<u8>,
  /// Its waits.
  tracker: Tracker,
  /// The phase it is in.
  phase: Phase,
  /// The principal its key proved.
  principal: Option<Principal>,
  /// When its listener accepted it.
  accepted_ns: u64,
  /// What resumes on the target shard (`exec` or running command).
  work: MovingWork<C>,
  /// What makes its site.
  make: M,
}

/// Moves `moving` to runtime shard `shard`: one spawn on that shard's control channel carrying the connection, which
/// there is seated and served ([`arrived`]). A spawn the channel refuses dropped the socket's handle with it, so the
/// connection closed; it is counted, as the HTTP edge counts a refused move.
fn migrate<S, M>(shard: u16, moving: Moving<S::Keys, S::Command, M>)
where
  S: SshSite + 'static,
  S::Keys: Send + 'static,
  S::Command: Send + 'static,
  M: Fn() -> S + Clone + Send + 'static,
{
  let arrive = slates_rt::task::SpawnRequest::new(
    Box::pin(async move {
      arrived::<S, M>(moving);
    }),
    None,
  );
  if slates_rt::registry::send_control(shard, slates_rt::control::Control::Spawn(Box::new(arrive)))
    .is_err()
  {
    crate::fleet::count_refusal(MOVE_REFUSED);
  }
}

/// A connection arrived on this shard ([`migrate`]): served by a task of this shard's, which adopts its socket, seats
/// it ([`seat_arrival`]) and drives it on. Lost, and counted, on a shard keeping no edge state.
fn arrived<S, M>(moving: Moving<S::Keys, S::Command, M>)
where
  S: SshSite + 'static,
  S::Keys: Send + 'static,
  S::Command: Send + 'static,
  M: Fn() -> S + Clone + Send + 'static,
{
  let Some(state) = here() else {
    crate::fleet::count_refusal(ARRIVAL_LOST);
    return;
  };
  match slates_rt::futures::spawn(serve_arrival::<S, M>(state, moving)) {
    Ok(task) => {
      if detach(task).is_err() {
        crate::fleet::count_refusal(NOT_DETACHED);
      }
    }
    Err(_) => {
      crate::fleet::count_refusal(SPAWN_REFUSED);
    }
  }
}

/// Adopts the socket of a connection that moved here, seats it, resumes its work (`exec` or running command) and serves
/// it on: its task is the seat's, so a reap here cancels it. Lost, and counted, where the socket cannot be adopted;
/// closed, and counted, where no seat can be had.
async fn serve_arrival<S, M>(state: Kept<EdgeState>, moving: Moving<S::Keys, S::Command, M>)
where
  S: SshSite + 'static,
  S::Keys: Send + 'static,
  S::Command: Send + 'static,
  M: Fn() -> S + Clone + Send + 'static,
{
  let Moving {
    stream,
    session,
    unread,
    tracker,
    phase,
    principal,
    accepted_ns,
    work,
    make,
  } = moving;
  let Ok(stream) = TcpStream::from_owned(stream) else {
    crate::fleet::count_refusal(ARRIVAL_LOST);
    return;
  };
  let Some(seat) = seated(state).await else {
    return;
  };
  let mut link = Link {
    stream,
    unread,
    session,
    site: make(),
    state,
    slot: seat.slot,
    tracker,
    phase,
    principal,
    running: None,
    accepted_ns,
  };
  match work {
    MovingWork::Exec(exec) => link.on_exec(&exec.command, exec.git_protocol.as_deref()),
    MovingWork::Running(running) => link.running = Some(running),
  }
  let exit = link.run().await;
  leave(link, seat, exit, make);
}

/// A seat here for a connection that moved here, its task recorded in it and its arrival counted; none, counted by why,
/// when none can be had ([`seat_arrival`]) or the edge's state left this shard.
async fn seated(state: Kept<EdgeState>) -> Option<Seat> {
  let seat = match seat_arrival(state).await {
    Ok(seat) => seat,
    Err(ArrivalRefused::Full) => {
      let _ = state.with(|state| {
        state.count(|counts| counts.arrivals_refused = counts.arrivals_refused.saturating_add(1));
      });
      crate::fleet::count_refusal(ARRIVAL_REFUSED);
      return None;
    }
    Err(ArrivalRefused::Gone) => {
      crate::fleet::count_refusal(ARRIVAL_LOST);
      return None;
    }
  };
  let slot = seat.slot;
  let _ = state.with(|state| {
    if let Some(task) = slates_rt::futures::current_task() {
      state.set_task(slot, task);
    }
    state.count(|counts| counts.arrived = counts.arrived.saturating_add(1));
  });
  Some(seat)
}

/// Why a connection that moved here was not seated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArrivalRefused {
  /// Every seat is taken and as many arrivals already wait as the shard has seats.
  Full,
  /// The edge's state is gone.
  Gone,
}

/// A seat for a connection that moved here (the module doc): a free one at once; with every seat taken, as the listener
/// seats a new connection ([`seat_for`]: the most overdue connection's, or the next to come back), while fewer arrivals
/// wait than the shard has seats; refused past that.
async fn seat_arrival(state: Kept<EdgeState>) -> Result<Seat, ArrivalRefused> {
  if let Some(slot) = state
    .with(EdgeState::claim_free)
    .ok_or(ArrivalRefused::Gone)?
  {
    return Ok(Seat::from_claimed(state, slot));
  }
  if !state
    .with(EdgeState::admit_arrival)
    .ok_or(ArrivalRefused::Gone)?
  {
    return Err(ArrivalRefused::Full);
  }
  let _waiting = Arriving(state);
  seat_for(state).await.map_err(|_| ArrivalRefused::Gone)
}

/// A connection that moved here, counted among the arrivals waiting for a seat for as long as it waits, however its wait
/// ends: seated, refused, or cancelled with its task.
struct Arriving(Kept<EdgeState>);

impl Drop for Arriving {
  fn drop(&mut self) {
    // Off its shard (the runtime gone) no edge is left to count it in.
    let _ = self.0.with(EdgeState::arrival_seated);
  }
}

/// Counts how a connection ended. Called before its
/// socket closes, so its client cannot see the end before the count.
fn ended<S: SshSite>(link: &Link<S>, why: Why) {
  if why == Why::Failed {
    crate::fleet::count_refusal(SOCKET_FAILED);
  }
  let _ = link.state.with(|state| {
    state.count(|counts| match why {
      Why::Failed => counts.failed = counts.failed.saturating_add(1),
      Why::Refused => counts.refused = counts.refused.saturating_add(1),
      Why::Closed => {}
    });
  });
}

#[cfg(test)]
#[allow(dead_code)]
#[path = "../../ssh/src/tests/client.rs"]
mod ssh_client;

#[cfg(test)]
#[path = "vcs_ssh/tests/serve.rs"]
mod tests;

#[cfg(test)]
mod svn_reclaim_tests {
  use std::time::Duration;

  use slates_db::HostId;
  use slates_db::catalog::Principal;
  use slates_svn::report::exchange::Budget;
  use slates_svn::serve::Limits;

  use super::Running;
  use super::site::{ClientGone, Command, Next};
  use super::svn::{SvnCommand, TunnelBounds};
  use crate::vcs_http::ShardRepositories;
  use crate::vcs_store::svn_view::TunnelRecords;

  /// Shape: synthetic owner uid for the SSH reclaim test repository.
  const OWNER_UID: u32 = 1;
  /// Shape: generous hang-guard timeout for shard task completion in debug builds.
  const TEST_WAIT: Duration = Duration::from_secs(60);
  /// Shape: tunnel room large enough for ra_svn handshake and 200 KiB `get-file` reply in tests.
  const TEST_ROOM: usize = 1 << 20;
  /// Shape: step limit well past a 200 KiB `get-file` over `SvnCommand`.
  const MAX_STEPS: usize = 1 << 12;

  fn test_command(owner: &Principal) -> SvnCommand<ShardRepositories, TunnelRecords> {
    let bounds = TunnelBounds {
      limits: Limits {
        item_bytes: TEST_ROOM,
        report_room: TEST_ROOM,
        most_open: 256,
      },
      budget: Budget {
        room: TEST_ROOM,
        steps: 256,
        quantum: None,
      },
      commit_room: TEST_ROOM,
    };
    SvnCommand::new(ShardRepositories, TunnelRecords, owner, bounds).expect("svn command")
  }

  /// Drains `cmd`'s stdout/stderr into `out` and steps until `Next::Input` (or `stop_when` fires).
  async fn drive_command(
    cmd: &mut SvnCommand<ShardRepositories, TunnelRecords>,
    out: &mut Vec<u8>,
    stop_when_pinned: bool,
  ) -> (Next, usize, u64) {
    let mut peak_pinned = 0usize;
    let mut peak_retained = 0u64;
    for _ in 0..MAX_STEPS {
      let stepped = cmd.step(ClientGone::never()).await.expect("svn step");
      let (err, stdout) = cmd.output();
      assert!(
        err.is_empty(),
        "unexpected svnserve stderr: {}",
        String::from_utf8_lossy(err)
      );
      let out_len = stdout.len();
      out.extend_from_slice(stdout);
      cmd.sent(0, out_len);
      let (pinned, retained) =
        crate::state::with_state(|s| (s.vcs_stores.svn_pieces_held(), s.store.budget.retained()))
          .unwrap();
      peak_pinned = peak_pinned.max(pinned);
      peak_retained = peak_retained.max(retained);
      if stop_when_pinned && pinned > 0 {
        return (stepped.next, peak_pinned, peak_retained);
      }
      if matches!(stepped.next, Next::Input | Next::Exited(_)) {
        return (stepped.next, peak_pinned, peak_retained);
      }
    }
    panic!("SvnCommand did not settle within {MAX_STEPS} steps");
  }

  /// Sends `wire_in` (if non-empty) to `cmd`, drives to `Next::Input`, and asserts `expect` appears in stdout.
  async fn expect_round(
    cmd: &mut SvnCommand<ShardRepositories, TunnelRecords>,
    wire_in: &[u8],
    expect: &[u8],
  ) {
    if !wire_in.is_empty() {
      cmd.input(wire_in).unwrap();
    }
    let mut out = Vec::new();
    let (next, _, _) = drive_command(cmd, &mut out, false).await;
    assert!(matches!(next, Next::Input), "session must await client");
    assert!(out.windows(expect.len()).any(|w| w == expect));
  }

  /// Handshakes an open `SvnCommand` session for `svn+ssh://127.0.0.1/stored`.
  async fn handshake(cmd: &mut SvnCommand<ShardRepositories, TunnelRecords>) {
    expect_round(cmd, b"", b") ) ) ").await;
    let url = b"svn+ssh://127.0.0.1/stored";
    let hello = format!(
      "( 2 ( edit-pipeline svndiff1 absent-entries depth mergeinfo log-revprops ) {}:{} ) ",
      url.len(),
      std::str::from_utf8(url).unwrap()
    );
    expect_round(cmd, hello.as_bytes(), b"EXTERNAL").await;
    expect_round(cmd, b"( EXTERNAL ( 0: ) ) ", url).await;
  }

  /// A-955 R3 follow-up #1 (`svn+ssh` `SvnCommand` pre-drop idle reclaim + mid-read `Running::drop`
  /// reclaim): Do drive a real `SvnCommand<ShardRepositories, TunnelRecords>` through `ra_svn`
  /// handshake and `get-file` over a 200 KiB stored-only text, keeping the tunnel open in
  /// `Next::Input`; then drive a second `SvnCommand` inside `Running` until a piece is pinned and
  /// drop `Running` mid-read. Expect: non-vacuous piece fetches from disk, exact `0`-delta
  /// `ShardBudget::retained()` and `0` pinned pieces IMMEDIATELY after `get-file` finishes while
  /// the SSH tunnel remains open (pre-drop), AND exact `0`-delta reclaim when dropped mid-read.
  #[test]
  fn t_a955_ssh_svn_command_reclaims_cached_piece_pre_drop_and_on_drop() {
    let bytes = crate::test_store::noise(200 << 10);
    let owner = Principal::Uid {
      host: HostId(0),
      uid: OWNER_UID,
    };
    let (_store, daemon, _id) =
      crate::test_store::a_text_only_the_store_holds(&owner, "stored", &bytes);
    let bytes_len = bytes.len();
    let (before_ret, idle_snap, drop_snap, fetches, wire_len) = crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let before = crate::state::with_state(|s| s.store.budget.retained()).unwrap();
        let before_fetches = crate::state::with_state(|s| {
          s.refusals
            .get(crate::vcs_store::svn_texts::PIECE_FETCHED)
            .copied()
            .unwrap_or(0)
        })
        .unwrap();

        // Part 1: complete get-file while the SvnCommand stays alive & open in Next::Input.
        let mut cmd = test_command(&owner);
        handshake(&mut cmd).await;
        cmd
          .input(b"( get-file ( 11:trunk/a.bin ( 1 ) false true ) ) ")
          .unwrap();
        let mut wire = Vec::new();
        let (next, peak_pinned, peak_retained) = drive_command(&mut cmd, &mut wire, false).await;
        assert!(
          matches!(next, Next::Input),
          "tunnel must stay open in Next::Input"
        );
        let after_idle =
          crate::state::with_state(|s| (s.vcs_stores.svn_pieces_held(), s.store.budget.retained()))
            .unwrap();
        drop(cmd);

        // Part 2: drop Running<SvnCommand> mid-read while a fetched piece is actively pinned.
        let mut mid_cmd = test_command(&owner);
        handshake(&mut mid_cmd).await;
        mid_cmd
          .input(b"( get-file ( 11:trunk/a.bin ( 1 ) false true ) ) ")
          .unwrap();
        let mut partial = Vec::new();
        let (_, mid_pinned, _) = drive_command(&mut mid_cmd, &mut partial, true).await;
        let running = Running {
          command: Some(mid_cmd),
          refusal: Vec::new(),
          next: Next::More,
          held: false,
        };
        drop(running);
        let after_drop =
          crate::state::with_state(|s| (s.vcs_stores.svn_pieces_held(), s.store.budget.retained()))
            .unwrap();
        let fetches = crate::state::with_state(|s| {
          s.refusals
            .get(crate::vcs_store::svn_texts::PIECE_FETCHED)
            .copied()
            .unwrap_or(0)
        })
        .unwrap()
        .saturating_sub(before_fetches);
        (
          before,
          (peak_pinned, peak_retained, after_idle),
          (mid_pinned, after_drop),
          fetches,
          wire.len(),
        )
      },
      TEST_WAIT,
    );
    daemon.stop();
    assert!(
      fetches >= 1,
      "non-vacuity: get-file must fetch stored pieces"
    );
    assert!(
      wire_len > bytes_len,
      "get-file must stream full stored payload ({wire_len} <= {bytes_len})"
    );
    assert!(
      idle_snap.0 >= 1 && idle_snap.1 > before_ret,
      "non-vacuity: get-file must pin & retain cached bytes mid-read ({idle_snap:?} vs {before_ret})"
    );
    assert_eq!(
      idle_snap.2,
      (0, before_ret),
      "open idle SvnCommand must reclaim cached bytes to baseline immediately after get-file finishes (pre-drop)"
    );
    assert!(
      drop_snap.0 >= 1,
      "non-vacuity: second SvnCommand must hold a pinned piece before Running::drop"
    );
    assert_eq!(
      drop_snap.1,
      (0, before_ret),
      "dropping Running<SvnCommand> mid-read must unpin and reclaim cached retention to baseline"
    );
  }
}
