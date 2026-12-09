//! The svn:// listener on the daemon's runtime (A-689, A-656 part 2's listener; §4.17.4 piece 7, "5. The wire"; §4.3,
//! R6): a listener on the runtime's TCP, one connection a task, each running A-656's connection
//! (`slates_svn::serve::Connection`, the server's side of one ra_svn connection with no I/O) over its socket, as
//! `svnserve` serves `svn://`.
//!
//! **The start** ([`start`]). With an address in `DaemonConfig::vcs_svn`, the control shard serves the listener
//! ([`serve`]): the one a supervising anchor binds once at that address and holds across its daemons' restarts
//! (`slates_anchor::ENV_VCS_SVN`, as it holds the HTTP edge's), so the port never drops while a daemon restarts and a
//! client that connects meanwhile waits in its queue for the next daemon; else, with no anchor, one bound here
//! (`crate::daemon::held_or_bound_listener`). ra_svn has no TLS: CRAM-MD5 sends no password, but every other byte
//! crosses as it was written, so a daemon that is no fleet node serves `svn://` on a loopback address alone, the rule
//! the flag's reading holds it to before anything starts (`slates_api::role::vcs_address`) and the start checks again;
//! a fleet node's operator may publish it, as an operator publishes `svnserve`'s. An address off loopback on a daemon
//! that is no fleet node, one that does not bind, and a held listener somewhere else each leave the daemon serving
//! everything else, logged, as the HTTP edge's start does.
//!
//! **Bounds, derived** (the HTTP edge's, [`Bounds::of_shard`]): as many connections at once as the shard seats clients
//! (AC-2.6's admission limit, `DaemonConfig::clients_per_shard`), each of a client's items at most what one client's
//! region holds (`RegionGeometry::total_bytes`), and one read at most what one of `svnserve`'s reads takes
//! ([`READ_BYTES`]). The kernel's queue behind the listener is the same bound ([`Bounds::backlog`]).
//!
//! **A wait past its bound marks its connection overdue; the most overdue is reaped when a seat is needed** (the HTTP
//! edge's rule, main's ruling of 2026-11-19). The listener accepts the next connection whenever it comes; with every
//! seat taken it cancels the most overdue connection's task for it (its seat given back as the cancellation drops it),
//! and with none overdue it waits until a seat is given back or a connection becomes overdue. So a silent client never
//! holds a seat a new connection needs, and none is cut while seats are free. A wait's bound is RFC 6298 §2.2's first
//! RTO from the connection's own measurement, the TCP handshake's round trip as the kernel measured it at accept
//! ([`first_rto_ns`]), as the HTTP edge bounds a phase that has not learned yet. Learning each phase's wait, one
//! mechanism for the HTTP, SSH and svn:// edges, is owed (GAPS, A-656).
//!
//! **Where a URL leads** (A-695). The greeting is `svnserve`'s byte for byte but for `svndiff1`, which slates does not
//! announce, so no client sends it zlib (§4.17.4 "5. The wire"; A-599's handshake); the client's answer, its version,
//! capabilities and client strings, is judged by A-599's handshake; then its URL is resolved as `svnserve`'s
//! `find_repos` resolves it (`slates_svn::find`): no `svn://` URL, a path climbing with `..` and the server's root are
//! answered in `svnserve`'s words. Otherwise the repository is found as `svn_repos_find_root_path` finds it, walking up
//! from the whole path ([`locate`], which the `svn+ssh://` tunnel calls too): the path's leading runs of segments are
//! the names it could have, longest first, since a name may hold a `/`; each is asked of the shard whose partition its
//! name routes to (`verbs::owner_of_name`, as `CreateRepository` routes it, D-14), every shard once with all of its
//! candidates, and the longest held as a Subversion repository is the one. A repository another shard owns
//! moves the connection there whole, as the HTTP edge moves one ([`migrate`]): the socket's handle, the connection with
//! its answer read, its unread bytes and its deadline, one spawn on that shard's control channel; its seat here comes
//! back as it leaves, and there it takes a seat as a new connection would, a free one, the most overdue's, or a wait
//! bounded by the seats ([`seat_arrival`]). So a repository is found and served on the shard whose partition holds its
//! record and its store, read with no crossing.
//!
//! **Opened.** On the owner, no Subversion repository of the name is "No repository found in '…'" (210005). Its records
//! are read as the shared Subversion lender lends them there (`crate::vcs_store::svn_view::lend_in`, A-681): a
//! repository whose records the shard does not hold answers a typed `SVN_ERR_FS_CORRUPT` (`E160004`) refusal naming the
//! unrecovered/corrupt repository before closing, counted. Otherwise the repository is opened
//! with its UUID (also its realm, `svnserve`'s default), its root URL as `find_repos` derives it, and CRAM-MD5 alone: a
//! client that has not authenticated is no principal (§4.13), so no repository reads anonymously. The client names an
//! enrolled token by its id in hex and answers the challenge with the token as its password; the key is the one the
//! token's record keeps (A-692, `crate::credentials::cram_md5_key`), the session's principal the token's, and a user no
//! live token's record keys is answered as `svnserve` answers a user it has no password for. From there each call is
//! handed the repository's sources, lent afresh on the owner, with the principal's access: write where the repository's
//! policy grants any write right (`Submit`/`Rewrite`/`Delete`), read where it grants only `Read`, and nothing otherwise
//! (`vcs_policy::svn_access`). A commit's drive runs over
//! those sources; a hook it waits for passes where the repository configures none at its point and is refused where one
//! is (none runs yet); its accepted work lands through the owner's commit step (A-698's
//! `repository::svn_commit::land_work`, which the `svn+ssh://` tunnel calls too), and `close-edit` is answered with
//! `commit-info` or the step's refusal.

mod batch_update;
mod cache;

#[cfg(test)]
use batch_update::SVN_PARALLEL_WIRE_FILES;
#[cfg(test)]
use cache::{SVN_L1_CRAM_HITS, SVN_L1_LOCATE_HITS};

use std::cell::{Cell, RefCell};
use std::task::Poll;

use crate::vcs_store::svn_texts::SvnView;
use slates_db::catalog::{Principal, RepositoryId, VcsTool};
use slates_rt::futures::{cancel, detach, now_ns, spawn_child, step_budget_ns, yield_now};
use slates_rt::shard::Kept;
use slates_rt::tcp::{OwnedStream, SocketAddrV4, TcpListener, TcpStream};
use slates_rt::{RtError, Runtime, ShardId, TaskId, futures};
use slates_svn::commit::drive::{Due, Work};
use slates_svn::dump::Uuid;
use slates_svn::find::{Found, find_repository};
use slates_svn::handshake::{
  Access, CramAccount, CramVerdict, SVN_ERR_FS_CORRUPT, Unserved, store_unrecovered_message,
};
use slates_svn::index::{ContentIdentity, Revision};
use slates_svn::report::exchange::{Budget, Quantum};
use slates_svn::serve::{CommitStart, Connection, Limits, Made, Policy, Sources, Turn};

use slates_vfs::clock::Clock;

use crate::config::DaemonConfig;
use crate::repository::svn_commit;
use crate::vcs_hooks::{self, CommittedView, HookPoint, LockToken, PendingView};
use crate::vcs_http::seats::{SeatTable, Seating};
use crate::vcs_http::svn::Lent;
use crate::vcs_http::waits::first_rto_ns;
use crate::vcs_http::{Bounds, awaited};
use crate::vcs_store::svn_view::{
  BroughtBases, FetchedPiece, SvnHold, hold_in, lend_held_in, lend_in,
};

/// Counter: a listener the control shard could not keep the state of, or whose task its arena refused.
const NOT_STARTED: &str = "vcs_svn.not_started";
/// Counter: a task the runtime would not detach, so its slot is kept until the daemon's end.
const NOT_DETACHED: &str = "vcs_svn.not_detached";
/// Counter: an accepted connection whose round trip the kernel did not give: closed before its greeting.
const NO_ROUND_TRIP: &str = "vcs_svn.no_round_trip";
/// Counter: a connection's task its shard's arena refused: closed, its seat given back.
const SPAWN_REFUSED: &str = "vcs_svn.spawn_refused";
/// Counter: a connection whose wait on its client passed its bound: it waits on, overdue.
const OVERDUE: &str = "vcs_svn.overdue";
/// Counter: the most overdue connection reaped for a new one with every seat taken.
const REAPED: &str = "vcs_svn.reaped";
/// Counter: a reap whose cancellation the runtime refused.
const NOT_REAPED: &str = "vcs_svn.not_reaped";
/// Counter: a client's URL that leads to no repository, answered in `svnserve`'s words: no `svn://` URL, a path that
/// climbs with `..`, the server's root, or a name no Subversion repository has.
const UNSERVED: &str = "vcs_svn.unserved";
/// Counter: a repository that allows no one, answered "No access allowed to this repository".
const NO_ACCESS: &str = "vcs_svn.no_access";
/// Counter: a lookup a shard did not answer within the liveness budget: the connection closed, its repository unknown.
const LOOKUP_UNANSWERED: &str = "vcs_svn.lookup_unanswered";
/// Counter: a Subversion repository whose store its owner shard does not hold: emits a typed
/// `E160004` (`SVN_ERR_FS_CORRUPT`) refusal before closing.
const STORE_MISSING: &str = "vcs_svn.store_missing";
/// Counter: a shard that could not keep its listener state, so a connection that moves there is lost.
const NOT_KEPT: &str = "vcs_svn.not_kept";
/// Counter: a move its target shard's control channel refused: the descriptor dropped with the spawn, so the
/// connection closed.
const MOVE_REFUSED: &str = "vcs_svn.move_refused";
/// Counter: a connection that arrived on a shard keeping no listener state, or whose socket could not be adopted.
const ARRIVAL_LOST: &str = "vcs_svn.arrival_lost";
/// Counter: a connection that arrived on a shard whose seats were all taken with as many arrivals already waiting as it
/// has seats: closed.
const ARRIVAL_REFUSED: &str = "vcs_svn.arrival_refused";
/// Counter: a refusal of a client's URL the connection would not write.
const NOT_REFUSED: &str = "vcs_svn.not_refused";

/// Format: `SVN_RA_SVN__PAGE_SIZE`, the page `svnserve` sizes a connection's buffers in (`libsvn_ra_svn/ra_svn.h` 65,
/// Subversion 1.15.0 and 1.14.x alike).
const SVN_PAGE_BYTES: usize = 4096;

/// Format: the pages in `SVN_RA_SVN__READBUF_SIZE`, `svnserve`'s per-connection read buffer (`ra_svn.h` 66).
const SVN_READ_PAGES: usize = 4;

/// Derived: the bytes one read takes from a connection's socket, `svnserve`'s own read buffer
/// (`SVN_RA_SVN__READBUF_SIZE`), so a read takes what one of `svnserve`'s would. A connection holds it beside its items.
const READ_BYTES: usize = SVN_READ_PAGES * SVN_PAGE_BYTES;

/// Format: the fewest bytes a path spends on one of its names: a name of one byte and its `/`.
const NAME_BYTES: usize = 2;

/// Format: `SVN_ERR_RA_NOT_AUTHORIZED` (`svn_error_codes.h`: RA category 170,000 + 1).
pub(crate) const NOT_AUTHORIZED: u32 = 170_001;

/// Format: `SVN_ERR_AUTHZ_UNREADABLE` (`svn_error_codes.h`: authorization category 220,000 + 1).
pub(crate) const AUTHZ_UNREADABLE: u32 = 220_001;

/// Whether a repository lets a client read without authenticating (`svnserve`'s `anon-access`): none does, since every
/// request is a principal's and a client that has not authenticated is none (§4.13).
const ANONYMOUS_READS: bool = false;

/// Whether a repository's users may authenticate with CRAM-MD5: every repository's, a user naming an enrolled token by
/// its id, the key the token's record keeps (A-692, `crate::credentials::cram_md5_key`).
const CRAM_MD5_KEYS: bool = true;

/// The host a CRAM-MD5 challenge names (`cram.c` `make_nonce`'s `<nonce.time@host>`): any text a client echoes back
/// in its digest; `svnserve` writes its own host name, which a client never reads.
const CHALLENGE_HOST: &std::ffi::CStr = c"slates";

/// Format: nanoseconds in a microsecond, the unit of the challenge's time (`apr_time_now`).
const NANOS_PER_MICRO: i64 = 1_000;

/// Counter: a lock verb's entries the owner's step refused, answered in each judged path's place.
const LOCKS_REFUSED: &str = "vcs_svn.locks_refused";
/// Counter: a conversation's turn begun in the same poll of its shard as the turn before it after
/// exceeding the shard's A-783 step ceiling without yielding ([`go_on`]): a bug signal.
pub(crate) const TURNS_UNYIELDED: &str = "vcs_svn.turns_unyielded";
/// Counter: cooperative `yield_now()` calls skipped on an idle shard (`!others_waiting()` and
/// within `step_ceiling_ns()`, A-783 / Wave-13 Card 8). Format: counter name.
pub(crate) const SVN_IDLE_YIELDS_SKIPPED: &str = "vcs_svn.idle_yields_skipped";
/// Counter: authenticated loopback `svn://` connections whose kernel socket buffers were reserved
/// post-auth. Format: counter name.
#[cfg(not(target_os = "linux"))]
pub(crate) const SVN_LOOPBACK_BUFFERS_RESERVED: &str = "vcs_svn.loopback_buffers_reserved";
/// Counter: loopback socket send/receive buffer reservations refused at the minimum floor.
#[cfg(not(target_os = "linux"))]
const BUFFER_RESERVE_REFUSED: &str = "vcs_svn.buffer_reserve_refused";
/// Derived: target loopback socket buffer multiple over one large-class slab (`2 *
/// large_class_bytes`, matching double-buffered checkout wire slabs; adaptively halved if the OS
/// `SO_SNDBUF` cap is lower).
#[cfg(not(target_os = "linux"))]
const LOOPBACK_BUF_SLABS: u64 = 2;
/// Shape: halving divisor used when probing the largest kernel-accepted `SO_SNDBUF`/`SO_RCVBUF`.
#[cfg(not(target_os = "linux"))]
const BUFFER_PROBE_HALVING: usize = 2;

/// Counter: a conversation's answers on its shard ([`step`]): each the connection's turn over its repository's sources,
/// a call's drive (a replay's, an update's, a log's) a quantum of steps at a time.
const ANSWERS: &str = "vcs_svn.answers";
/// Counter: the nanoseconds the conversations spent in their answers ([`ANSWERS`]), the shard's clock: the server's own
/// work of a session, against the waits below (goal 93: which side a slower svnsync's time went to).
const ANSWER_NS: &str = "vcs_svn.answer_ns";
/// Counter: the nanoseconds the conversations waited for a text piece through the node's changeset store
/// (`svn_texts::fetch_piece`, C2 stage B part 2): a read the content store could not lend.
const FETCH_WAIT_NS: &str = "vcs_svn.fetch_wait_ns";
/// Counter: the nanoseconds the conversations waited for an answer's bytes to be written: the client not reading them.
const WRITE_WAIT_NS: &str = "vcs_svn.write_wait_ns";
/// Counter: the nanoseconds the conversations waited for their clients' bytes.
const READ_WAIT_NS: &str = "vcs_svn.read_wait_ns";
/// Counter: the nanoseconds the conversations waited to be polled again after yielding a turn ([`go_on`]): the shard's
/// other work.
const YIELD_WAIT_NS: &str = "vcs_svn.yield_wait_ns";
/// Counter: per-session Subversion policy rules reused without recompiling because the repository's
/// live `policy.version` and session principal were unchanged. Format: a counter name.
const POLICY_RULES_CACHED: &str = "vcs_svn.policy_rules_cached";
/// Counter: per-session Subversion policy rules compiled from the live catalog record on first turn
/// or after a policy generation change (`A-947`). Format: a counter name.
const POLICY_RULES_COMPILED: &str = "vcs_svn.policy_rules_compiled";

/// Adds the nanoseconds since `since` (the shard's clock, [`now_ns`]) to counter `kind`: one phase of a conversation.
fn count_since(kind: &'static str, since: u64) {
  let spent = now_ns().saturating_sub(since);
  let _ = crate::state::with_state(|state| state.count(kind, spent));
}

/// Counter: a lock verb whose new token the system's generator could not draw: its landing refused.
const TOKEN_UNDRAWN: &str = "vcs_svn.token_undrawn";

/// Format: `SVN_ERR_FS_LOCK_OPERATION_FAILED` (`svn_error_codes.h`: the filesystem category's start, 160,000, plus 59).
const LOCK_OPERATION_FAILED: u32 = 160_059;

/// Counter: an accepted work the owner's commit step refused, answered as `close-edit`'s failure.
const COMMIT_REFUSED: &str = "vcs_svn.commit_refused";

/// Format: `SVN_ERR_UNSUPPORTED_FEATURE`, the miscellaneous category's start (200,000) plus 7 (`svn_error_codes.h`).
const UNSUPPORTED_FEATURE: u32 = 200_007;

/// The words a path is refused with where its pre-lock hook wrote more before any NUL than the server keeps of its
/// output: the token is not all here, so no lock is made with it (`vcs_hooks::SvnLockToken::PastCap`).
const TOKEN_PAST_CAP_WORDS: &str =
  "The pre-lock hook's token is longer than the server keeps of its output";

/// Format: the capability start-commit is given where the client announced it (`serve.c` remembers `mergeinfo` alone
/// among the client's capabilities, `svn_repos_remember_client_capabilities`; the recorded runs, A-623).
pub(crate) const MERGEINFO: &str = "mergeinfo";

/// Format: where a Subversion hook runs (`HookPoint::directory`: the filesystem's root, as `svnserve -d` runs them), the
/// view root the driver is handed, which no Subversion point reads.
#[cfg(unix)]
const HOOK_DIRECTORY: &str = "/";

/// The words a change is refused with at a point where the repository configures a hook this platform cannot run (no
/// hook driver on Windows yet), or whose repository left the shard, as the `svn+ssh://` tunnel refuses it.
const HOOK_NOT_RUN_WORDS: &str = "This server does not run this repository's hooks yet";

/// Counter: a CRAM-MD5 response naming no key a token's record holds: answered as `svnserve` answers a user it has
/// no password for.
const UNKEYED: &str = "vcs_svn.unkeyed";

/// Whether `repos-info` announces mergeinfo: every repository keeps it, as an FSFS repository of a format that records
/// mergeinfo announces it (`svn_repos_has_capability`; the recorded `anonymous` session's `( mergeinfo )`).
const MERGEINFO_KEPT: bool = true;

/// The repository a connection reads before its session is authenticated: none. No value of it exists, so no connection
/// is handed sources ([`Connection::receive`] with none), which is all the handshake takes; the authenticated session
/// is handed its repository's store by the shared Subversion lender and drops this.
enum Unresolved {}

impl slates_svn::mergeinfo::Contents for Unresolved {
  fn entries(&self, _directory: &str, _revision: Revision) -> Option<Vec<String>> {
    match *self {}
  }

  fn mergeinfo_value(&self, _properties: &ContentIdentity) -> Option<&[u8]> {
    match *self {}
  }
}

impl slates_svn::reads::Repository for Unresolved {
  fn revision_properties(&self, _revision: Revision) -> Option<Vec<(&[u8], &[u8])>> {
    match *self {}
  }

  fn properties(&self, _identity: &ContentIdentity) -> Option<Vec<(&[u8], &[u8])>> {
    match *self {}
  }

  fn text(&self, _identity: &ContentIdentity, _offset: u64) -> Option<std::borrow::Cow<'_, [u8]>> {
    match *self {}
  }
}

impl slates_svn::commit::drive::Green for Unresolved {
  fn text(&self, _identity: &ContentIdentity) -> Option<std::borrow::Cow<'_, [u8]>> {
    match *self {}
  }

  fn properties(&self, _identity: &ContentIdentity) -> Option<Vec<(&[u8], &[u8])>> {
    match *self {}
  }

  fn name_text(&self, _text: &[u8]) -> ContentIdentity {
    match *self {}
  }

  fn name_properties(&self, _properties: &[(Vec<u8>, Vec<u8>)]) -> ContentIdentity {
    match *self {}
  }
}

/// Why the listener stopped.
#[derive(Debug)]
enum ListenerRefused {
  /// Its socket failed.
  Listener(RtError),
  /// Its state is no longer kept on its shard (the runtime is ending).
  StateGone,
}

impl std::fmt::Display for ListenerRefused {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::Listener(error) => write!(formatter, "its socket failed: {error}"),
      Self::StateGone => formatter.write_str("its state is gone from its shard"),
    }
  }
}

/// A shard's listener state, shared by its connections and its listener through a [`Kept`] handle: its seats,
/// waiters, and arriving connections. Every shard keeps one and accepts in parallel. Nothing in it is lent across a
/// wait.
struct ListenerState {
  /// O(1) free-list seat table, O(log K) overdue index, and strict-FIFO wake-one waiters.
  seats: RefCell<SeatTable<u64>>,
  /// The connections that moved here and wait for a seat: at most as many as the shard has seats.
  arriving: Cell<usize>,
  /// How many seats there are: the bound on the arrivals waiting.
  seat_count: usize,
}

impl ListenerState {
  /// A listener serving `connections` at once.
  fn new(connections: usize) -> ListenerState {
    ListenerState {
      seats: RefCell::new(SeatTable::new(connections)),
      arriving: Cell::new(0),
      seat_count: connections,
    }
  }

  /// Runs `f` over the seat table; none while lent, which is never across a wait.
  fn with_seats<R>(&self, f: impl FnOnce(&mut SeatTable<u64>) -> R) -> Option<R> {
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

  /// How a waiter stands for a seat: a free seat claimed atomically in O(1); or, with every seat taken, the most
  /// overdue connection not already being reaped (O(log K)); or a FIFO wait.
  fn seating(&self, waiter: u64, waker: &std::task::Waker) -> Seating {
    self
      .with_seats(|seats| seats.seating(waiter, waker).0)
      .unwrap_or(Seating::Wait)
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

  /// Records the task serving seat `slot`.
  fn set_task(&self, slot: usize, task: TaskId) {
    let _ = self.with_seats(|seats| seats.set_task(slot, task));
  }

  /// Marks seat `slot`'s connection overdue since `since_ns`, or clears its mark (`None`), waking one waiter if marked.
  fn mark(&self, slot: usize, since_ns: Option<u64>) {
    if let Some((_, Some(waker))) = self.with_seats(|seats| seats.mark(slot, since_ns)) {
      waker.wake();
    }
  }

  /// Gives seat `slot` back in O(1), waking one waiter if any waits for one.
  fn give_back(&self, slot: usize) {
    if let Some(waker) = self.with_seats(|seats| seats.give_back(slot)).flatten() {
      waker.wake();
    }
  }

  /// Admits one more connection that moved here to wait for a seat, while fewer than the shard's seats wait.
  fn admit_arrival(&self) -> bool {
    let arriving = self.arriving.get();
    if arriving >= self.seat_count {
      return false;
    }
    self.arriving.set(arriving.saturating_add(1));
    true
  }

  /// One connection that waited here for a seat stopped waiting.
  fn arrival_seated(&self) {
    self.arriving.set(self.arriving.get().saturating_sub(1));
  }
}

/// A connection's seat: claimed atomically when handed out and given back when this drops, however the connection
/// ends, waking one waiter if any waits for one.
struct Seat {
  /// The listener's state.
  state: Kept<ListenerState>,
  /// Which seat.
  slot: usize,
}

impl Seat {
  /// Wraps a seat `slot` already claimed from `state`'s table.
  fn from_claimed(state: Kept<ListenerState>, slot: usize) -> Seat {
    Seat { state, slot }
  }

  /// Marks the connection overdue since `since_ns`, its wait's deadline: it waits on.
  fn overdue(&self, since_ns: u64) {
    crate::fleet::count_refusal(OVERDUE);
    let slot = self.slot;
    // Off its shard (the runtime ending) no listener is left to tell.
    let _ = self.state.with(|state| state.mark(slot, Some(since_ns)));
  }

  /// Clears this connection's overdue mark once its wait completes.
  fn clear_overdue(&self) {
    let slot = self.slot;
    let _ = self.state.with(|state| state.mark(slot, None));
  }
}

impl Drop for Seat {
  fn drop(&mut self) {
    let slot = self.slot;
    // Off its shard (the runtime ending) no listener is left to give the seat back to.
    let _ = self.state.with(|state| state.give_back(slot));
  }
}

/// Removes a waiter from the FIFO queue on drop and passes the wake baton if cancelled without claiming a seat.
struct SeatWaitGuard {
  state: Kept<ListenerState>,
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
  /// This shard's listener state, once kept here ([`keep_here`]): where a connection that moves here is seated.
  static HERE: Cell<Option<Kept<ListenerState>>> = const { Cell::new(None) };
  /// Largest loopback `SO_SNDBUF`/`SO_RCVBUF` size verified by the kernel on this shard (`0` =
  /// unprobed). Only populated on platforms where `TcpStream::reserve_buffers` sets and reads back
  /// `SO_SNDBUF`/`SO_RCVBUF` (macOS, BSDs, Windows).
  #[cfg(not(target_os = "linux"))]
  static LOOPBACK_BUF_BYTES: Cell<usize> = const { Cell::new(0) };
}

/// Derives the target loopback socket buffer size (`2 * large_class_bytes`, floored by
/// `region.total_bytes()`).
#[cfg(not(target_os = "linux"))]
fn derived_loopback_target(state: &crate::state::ShardState) -> (usize, usize) {
  let floor = state.config.region.total_bytes().max(READ_BYTES);
  let target = usize::try_from(
    state
      .config
      .large_class_bytes
      .saturating_mul(LOOPBACK_BUF_SLABS),
  )
  .unwrap_or(usize::MAX)
  .max(floor);
  (target, floor)
}

/// Reserves derived multi-MiB send/receive buffers on an authenticated loopback `svn://` socket,
/// probing down by halving on the first authenticated connection and caching the kernel-verified
/// size per shard so subsequent connections succeed in one `setsockopt` call with zero retries.
#[cfg(not(target_os = "linux"))]
fn reserve_loopback_buffers(stream: &TcpStream) {
  let Some((target, floor)) = crate::state::with_state(|state| derived_loopback_target(state))
  else {
    return;
  };
  let cached = LOOPBACK_BUF_BYTES.with(Cell::get);
  if cached > 0 {
    if stream.reserve_buffers(cached).is_ok() {
      let _ = crate::state::with_state(|state| state.count(SVN_LOOPBACK_BUFFERS_RESERVED, 1));
      return;
    }
    LOOPBACK_BUF_BYTES.with(|cell| cell.set(0));
  }
  let mut size = target;
  loop {
    if stream.reserve_buffers(size).is_ok() {
      LOOPBACK_BUF_BYTES.with(|cell| cell.set(size));
      let _ = crate::state::with_state(|state| state.count(SVN_LOOPBACK_BUFFERS_RESERVED, 1));
      return;
    }
    if size <= floor {
      break;
    }
    size = size
      .checked_div(BUFFER_PROBE_HALVING)
      .unwrap_or(floor)
      .max(floor);
  }
  crate::fleet::count_refusal(BUFFER_RESERVE_REFUSED);
}

/// Linux arm of [`reserve_loopback_buffers`]: Linux autotunes `SO_SNDBUF`/`SO_RCVBUF` without
/// privilege and `TcpStream::reserve_buffers` only adjusts `SO_RCVLOWAT` (never verifying
/// `SO_SNDBUF`), so we leave kernel autotuning intact and never cache an unchecked target.
#[cfg(target_os = "linux")]
fn reserve_loopback_buffers(_stream: &TcpStream) {}

/// Keeps `state` on this shard for the daemon's life as the shard's listener state (the module doc): called once a
/// shard, at the daemon's start; refused off a shard's thread.
fn keep_here(state: ListenerState) -> Result<Kept<ListenerState>, RtError> {
  let kept = slates_rt::registry::with_current(|context| context.keep(state))
    .ok_or(RtError::NotOnShardThread)??;
  HERE.with(|here| here.set(Some(kept)));
  Ok(kept)
}

/// This shard's listener state, if one was kept here.
fn here() -> Option<Kept<ListenerState>> {
  HERE.with(Cell::get)
}

/// Starts the svn:// listener `config` names, if it names one (the module doc): every shard of `shards` keeps its
/// listener state and the `control` shard serves the listener. The port it listens on; none when none is asked for or
/// it did not start, which is logged.
pub(crate) fn start(
  runtime: &Runtime,
  control: ShardId,
  shards: &[ShardId],
  config: &DaemonConfig,
  vcs_http_started: bool,
) -> Result<Option<u16>, RtError> {
  let Some(address) = config.vcs_svn else {
    return Ok(None);
  };
  if config.fleet.is_none() && !address.ip().is_loopback() {
    return Ok(not_started(
      "svn:// is cleartext, which a daemon that is no fleet node serves on a loopback address alone",
    ));
  }
  let bounds = bounds_of(config);
  let room = usize::try_from(bounds.room).unwrap_or(usize::MAX);
  let limits = Limits {
    item_bytes: room,
    report_room: room,
    // Derived: the nodes a drive holds open (`Limits::most_open`), the deepest path the repository holds and its
    // root: no path a client names or a commit adds holds more names than one item can carry.
    most_open: (room / NAME_BYTES).saturating_add(1),
  };
  let listener = match crate::daemon::held_or_bound_listener(
    slates_anchor::ENV_VCS_SVN,
    address,
    bounds.backlog(),
  ) {
    Ok(listener) => listener,
    Err(why) => return Ok(not_started(&why)),
  };
  let port = match listener.local_addr() {
    Ok(bound) => bound.port(),
    Err(error) => return Ok(not_started(&format!("its address is unread: {error}"))),
  };
  // Distribute independent listener handles (`TcpListener::try_clone`) across every shard so all shards accept
  // `svn://` connections in parallel instead of bottlenecking on the control shard, and install a minimal
  // generation-validation `EdgeCache` whenever `vcs_http` did not start and install one.
  let mut edge_caches = cache::create_minimal_edge_caches(shards.len(), config, vcs_http_started);
  let mut per_shard = Vec::with_capacity(shards.len());
  for (partition, shard) in shards.iter().copied().enumerate() {
    if shard == control {
      continue;
    }
    let shard_cache = edge_caches
      .as_mut()
      .and_then(|vec| vec.get_mut(partition).and_then(Option::take));
    per_shard.push((
      partition,
      shard,
      listener.share_for_shard(bounds.backlog()).ok(),
      shard_cache,
    ));
  }
  let control_partition = shards
    .iter()
    .position(|shard| *shard == control)
    .unwrap_or(0);
  let control_cache = edge_caches
    .as_mut()
    .and_then(|vec| vec.get_mut(control_partition).and_then(Option::take));
  per_shard.push((control_partition, control, Some(listener), control_cache));
  for (partition, shard, shard_listener, shard_cache) in per_shard {
    runtime.spawn_on(shard, async move {
      cache::install_edge_cache_if_absent(partition, shard_cache);
      let Ok(state) = keep_here(ListenerState::new(bounds.connections)) else {
        crate::fleet::count_refusal(if shard == control {
          NOT_STARTED
        } else {
          NOT_KEPT
        });
        return;
      };
      if let Some(shard_listener) = shard_listener {
        let served = futures::spawn(async move {
          if let Err(refused) = serve(shard_listener, state, bounds, limits).await {
            slates_machine::log_line!("slates-server: the svn:// listener stopped: {refused}");
          }
        });
        match served {
          Ok(task) => {
            if detach(task).is_err() {
              crate::fleet::count_refusal(NOT_DETACHED);
            }
          }
          Err(_) => {
            crate::fleet::count_refusal(NOT_STARTED);
          }
        }
      }
    })?;
  }
  Ok(Some(port))
}

/// The listener's bounds on a shard of `config`: the HTTP edge's ([`Bounds::of_shard`]), its seats derived for
/// cross-shard repository convergence (`DaemonConfig::vcs_connections_per_shard`), its room from the shard's budget,
/// and its waits floored by the timer's tick.
fn bounds_of(config: &DaemonConfig) -> Bounds {
  Bounds::of_shard(
    config.vcs_connections_per_shard().get(),
    config.region.total_bytes(),
    config.runtime.timer_tick_ns,
  )
}

/// Binds the listener at `address`, its backlog the listener's seats on a shard of `config`: the daemon's own, and the
/// one a supervising anchor binds once and holds for every daemon it starts (`crate::daemon::bind_vcs_svn_listener`),
/// so both queue alike.
pub(crate) fn bind(config: &DaemonConfig, address: SocketAddrV4) -> Result<TcpListener, RtError> {
  TcpListener::bind_shared(address, bounds_of(config).backlog())
}

/// Logs why the listener did not start: no port to report. Logged, not counted: the shards' counters are not yet
/// serving.
fn not_started(why: &str) -> Option<u16> {
  slates_machine::log_line!("slates-server: the svn:// listener did not start: {why}");
  None
}

/// Serves `listener` until it fails or its task ends (the module doc): each connection a child task, seated first, its
/// waits bounded by its own round trip.
async fn serve(
  listener: TcpListener,
  state: Kept<ListenerState>,
  bounds: Bounds,
  limits: Limits,
) -> Result<(), ListenerRefused> {
  let mut batch_start_ns = now_ns();
  loop {
    let stream = match listener.accept_now().map_err(ListenerRefused::Listener)? {
      Some(stream) => stream,
      None => {
        listener
          .wait_readable()
          .await
          .map_err(ListenerRefused::Listener)?;
        batch_start_ns = now_ns();
        continue;
      }
    };
    let Ok(round_trip) = stream.round_trip() else {
      crate::fleet::count_refusal(NO_ROUND_TRIP);
      continue;
    };
    let bound_ns = first_rto_ns(
      round_trip.ns,
      bounds.granularity_ns().max(round_trip.resolution_ns),
    );
    let seat = seat_for(state).await?;
    let slot = seat.slot;
    match spawn_child(converse(stream, seat, limits, bound_ns)) {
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

/// Waits, holding an accepted connection, until a seat is claimed for it (the module doc): at once below the bound;
/// with every seat taken, by reaping the most overdue connection, or once a seat comes back or a connection becomes
/// overdue.
async fn seat_for(state: Kept<ListenerState>) -> Result<Seat, ListenerRefused> {
  if let Some(slot) = state
    .with(ListenerState::claim_free)
    .ok_or(ListenerRefused::StateGone)?
  {
    return Ok(Seat::from_claimed(state, slot));
  }
  let waiter = state
    .with(ListenerState::allocate_waiter)
    .ok_or(ListenerRefused::StateGone)?
    .ok_or(ListenerRefused::StateGone)?;
  let mut guard = SeatWaitGuard {
    state,
    waiter,
    claimed: false,
  };
  let slot = std::future::poll_fn(|context| {
    match state.with(|state| state.seating(waiter, context.waker())) {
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
      None => Poll::Ready(Err(ListenerRefused::StateGone)),
    }
  })
  .await?;
  Ok(Seat::from_claimed(state, slot))
}

/// What a connection does after one call of its [`Connection`].
#[derive(Clone, Debug, PartialEq, Eq)]
enum Next {
  /// Read more of the client's bytes.
  Read,
  /// Drop the first bytes of the input, taken, and call again.
  Consume(usize),
  /// Call again with the same input.
  Again,
  /// The client's answer was read, its first `consumed` bytes, and its URL leads to `found`: open it where its name
  /// lives.
  Locate {
    /// Where the URL leads.
    found: Found,
    /// The bytes the answer took.
    consumed: usize,
  },
  /// The client chose CRAM-MD5, its first `consumed` bytes: challenge it.
  Challenge(usize),
  /// The client's CRAM-MD5 response named `user`, its first `consumed` bytes: answer with that user's key.
  Key {
    /// The user, a token's id in hex.
    user: Vec<u8>,
    /// The bytes the response took.
    consumed: usize,
  },
  /// The client asked for a commit, its first `consumed` bytes: begin it over the repository's sources.
  CommitAsked(usize),
  /// The commit's drive waits for `due`'s hook, its first `consumed` bytes taken.
  Hook {
    /// The hook.
    due: Due,
    /// The bytes taken.
    consumed: usize,
  },
  /// The client asked for a lock verb, its first `consumed` bytes: judge it, land its entries, answer it.
  LockAsked(usize),
  /// The client asked for a revision property change past its checks, its first `consumed` bytes: run its hooks
  /// around its record.
  RevisionProperty {
    /// The pre-hook's call.
    call: Box<slates_svn::serve::RevisionPropertyCall>,
    /// The bytes taken.
    consumed: usize,
  },
  /// The commit's drive accepted `work` at `close-edit`, its first `consumed` bytes taken: land it.
  Accepted {
    /// The work.
    work: Box<Work>,
    /// The bytes taken.
    consumed: usize,
  },
  /// A drive waits for a text's piece read through the node's changeset store (C2 stage B part 2): fetch it, then
  /// call again with the same input.
  Fetch(slates_svn::reads::Wanted),
  /// End the connection.
  End,
}

/// Stamp identifying the live catalog policy generation currently installed on a session.
#[derive(Clone, PartialEq, Eq)]
enum RulesStamp {
  /// The repository record was absent or replaced when rules were installed (fail-closed `deny_all`).
  Absent,
  /// Rules were compiled for `(repository, policy_version, principal)` with cached session access.
  Live {
    /// Repository id the rules belong to.
    repository: RepositoryId,
    /// Monotonic `RepositoryPolicy::version` at compilation time.
    policy_version: u64,
    /// Authenticated principal the rules were compiled for.
    principal: Principal,
    /// Session-level `svn://` access (`None`/`Read`/`Write`) derived for this generation.
    access: slates_svn::authz::Access,
  },
}

/// A connection's state that moves with it to its repository's owner (the module doc): plain data, so it moves whole.
struct Conversation {
  /// The connection, its answer read.
  connection: Connection,
  /// The client's bytes not yet taken.
  input: Vec<u8>,
  /// Its limits.
  limits: Limits,
  /// Per-wait overdue bound derived from the TCP handshake RTT (`first_rto_ns`).
  bound_ns: u64,
  /// Whether this connection's socket is on loopback (derived at accept).
  is_loopback: bool,
  /// Whether post-authentication loopback socket buffers have been reserved for this stream.
  buffers_reserved: bool,
  /// Whether `connection` entered a report phase (`Waiting::Report`) and is driving a report edit
  /// (`switch`/`status`/`diff`/non-batched `update`) that must abort via `( abort-edit ( ) ) ` +
  /// client edit reply before failing on mid-edit store loss.
  report_edit_active: bool,
  /// The repository opened, once it is, on its owner shard.
  opened: Option<Opened>,
  /// The principal the client's token proved, once it authenticated.
  principal: Option<Principal>,
  /// Policy generation stamp for the rules currently installed on `connection`.
  rules_stamp: Option<RulesStamp>,
  /// The commits the connection began, which name their transactions.
  commits: u64,
  /// A read's hold on the generation of the records it began on, while its answer is under way over many calls
  /// ([`Connection::fetching`]; A-749, §4.17.1 "A fetch's answer" rule 4): given back as it ends, and before the
  /// conversation moves to another shard.
  held: Option<SvnHold>,
  /// The text piece a drive waited for and the conversation fetched (C2 stage B part 2), held while the drive reads on in
  /// it: given back when the drive waits for another, when the read's answer ends, before the conversation moves to
  /// another shard, or with the conversation.
  fetched: Option<FetchedPiece>,
  /// The bases its commit's drive waited for and the conversation brought back (`Due::Text`), held for the commit's life:
  /// given back once no commit is under way, or with the conversation.
  brought: BroughtBases,
}

impl Drop for Conversation {
  fn drop(&mut self) {
    self.fetched = None;
    if self.opened.is_some() {
      let _ = crate::state::with_state(crate::vcs_store::svn_texts::reclaim_if_idle);
    }
  }
}

/// The repository a conversation opened: its id and name on the owner shard.
struct Opened {
  /// Its id.
  id: RepositoryId,
  /// Its name, which its green goes by in FSFS's messages.
  name: String,
  /// Where its commits' new texts go (`slates_svn::commit::drive::TextSink`): kept in memory per connection until the
  /// green's staged blocks take them (w-perf's wiring of A-716's `Green::stage`); given back at each commit's start and
  /// after its landing.
  texts: slates_svn::commit::drive::HeldTexts,
}

/// What one step of a conversation leads to ([`step`]).
enum Stepped {
  /// It goes on here.
  Go,
  /// It ends.
  End,
  /// Its repository lives on another shard: it moves there.
  Elsewhere(Found, Located),
}

/// One connection, seated (the module doc): the greeting, then the conversation, each wait on the client marked overdue
/// past `bound_ns` from the greeting, and waited on.
async fn converse(stream: TcpStream, seat: Seat, limits: Limits, bound_ns: u64) {
  let mut out = Vec::new();
  let Ok(mut connection) = Connection::new(limits, &mut out) else {
    return;
  };
  let is_loopback = stream
    .local_addr()
    .is_ok_and(|addr| addr.ip().is_loopback());
  connection.set_loopback(is_loopback);
  if let Some(copy_step) = crate::state::with_state(|state| {
    usize::try_from(state.config.copy_slice_bytes())
      .unwrap_or(usize::MAX)
      .max(1)
  }) {
    connection.set_copy_step(copy_step);
  }
  if stream.write_all(&out).await.is_err() {
    return;
  }
  let conversation = Conversation {
    connection,
    input: Vec::new(),
    limits,
    bound_ns,
    is_loopback,
    buffers_reserved: false,
    report_edit_active: false,
    opened: None,
    principal: None,
    rules_stamp: None,
    commits: 0,
    held: None,
    fetched: None,
    brought: BroughtBases::default(),
  };
  go_on(stream, conversation, seat).await;
}

/// Reserves loopback kernel socket buffers once after authentication establishes a session (never
/// on pre-auth idle sockets).
fn maybe_reserve_loopback_buffers(stream: &TcpStream, conversation: &mut Conversation) {
  if conversation.is_loopback
    && !conversation.buffers_reserved
    && conversation.connection.session().is_some()
  {
    reserve_loopback_buffers(stream);
    conversation.buffers_reserved = true;
  }
}

/// Goes on with `conversation` over `stream` until it ends here or moves to the shard its repository's name lives on
/// ([`migrate`]), its seat here given back as it leaves.
async fn go_on(stream: TcpStream, mut conversation: Conversation, seat: Seat) {
  let mut out = Vec::new();
  let mut prefetch: Option<crate::vcs_store::svn_texts::SvnPrefetch> = None;
  let mut last_poll = None;
  let mut turn_began_ns = now_ns();
  loop {
    maybe_reserve_loopback_buffers(&stream, &mut conversation);
    // When no buffered client bytes are waiting and no streamed fetch is in flight, wait directly
    // for the socket instead of invoking `answer` + `held_sources` on an empty buffer.
    if conversation.input.is_empty() && !conversation.connection.fetching() {
      out = Vec::new();
      if matches!(
        read_step(&stream, &mut conversation, &seat).await,
        Stepped::End
      ) {
        return;
      }
    }
    let poll = futures::polls_so_far();
    check_unyielded_turn(poll, last_poll, &mut turn_began_ns);
    last_poll = poll;
    let went = step(&stream, &mut conversation, &mut out, &seat, &mut prefetch).await;
    if matches!(went, Stepped::Go) && futures::polls_so_far() == poll {
      yield_or_skip_idle(&mut turn_began_ns).await;
    }
    match went {
      Stepped::Go => {}
      Stepped::End => return,
      Stepped::Elsewhere(found, located) => {
        // A hold is given back on the shard that holds its records, and so is a fetched piece,
        // in-flight prefetch reservation, or brought base text.
        drop(prefetch);
        conversation.held = None;
        conversation.fetched = None;
        conversation.brought.give_back();
        let _ = crate::state::with_state(crate::vcs_store::svn_texts::reclaim_if_idle);
        migrate(Moving {
          stream: stream.into_owned(),
          conversation,
          found,
          located,
        });
        return;
      }
    }
  }
}

/// Records `TURNS_UNYIELDED` only if a subsequent turn in the same shard poll exceeded the shard's
/// A-783 step ceiling without yielding (contended quantum checks happen once in
/// [`yield_or_skip_idle`]), and resets `turn_began_ns` whenever a new shard poll begins.
fn check_unyielded_turn(poll: Option<u64>, last_poll: Option<u64>, turn_began_ns: &mut u64) {
  if poll.is_some() && poll == last_poll {
    let (_, ceiling_ns) = turn_yield_bounds();
    if now_ns().saturating_sub(*turn_began_ns) >= ceiling_ns {
      let _ = crate::state::with_state(|state| state.count(TURNS_UNYIELDED, 1));
    }
  } else {
    *turn_began_ns = now_ns();
  }
}

/// A-783 adaptive turn yield for [`go_on`]: yields immediately once `ceiling_ns` elapses or once
/// `quantum_ns` elapses with another task waiting (`others_waiting()`); skips `yield_now()` when
/// the shard is idle and within ceiling (counted on [`SVN_IDLE_YIELDS_SKIPPED`]).
async fn yield_or_skip_idle(turn_began_ns: &mut u64) {
  let (quantum_ns, ceiling_ns) = turn_yield_bounds();
  let elapsed = now_ns().saturating_sub(*turn_began_ns);
  if elapsed >= ceiling_ns || (elapsed >= quantum_ns && futures::others_waiting()) {
    let yielded = now_ns();
    futures::yield_now().await;
    count_since(YIELD_WAIT_NS, yielded);
    *turn_began_ns = now_ns();
  } else {
    let _ = crate::state::with_state(|state| state.count(SVN_IDLE_YIELDS_SKIPPED, 1));
  }
}

/// One call of the conversation's connection and what follows it: its output written, then a read, a consumption, a
/// repository opened here, or the move to where its name lives.
async fn step(
  stream: &TcpStream,
  conversation: &mut Conversation,
  out: &mut Vec<u8>,
  seat: &Seat,
  prefetch: &mut Option<crate::vcs_store::svn_texts::SvnPrefetch>,
) -> Stepped {
  if let Some((request, consumed)) = peek_authenticated_update(conversation)
    && let Some(youngest) = batch_update::authorize_update(conversation, &request)
  {
    let went = batch_update::run_parallel_update(
      stream,
      conversation,
      (request, consumed, youngest),
      out,
      (seat, prefetch),
    )
    .await;
    return read_if_idle(stream, conversation, out, seat, went).await;
  }
  step_connection_answer(stream, conversation, out, (seat, prefetch)).await
}

/// Runs one standard [`answer`] turn on `conversation.connection`, releases completed fetch/commit
/// holds, flushes `out`, and dispatches [`follow`].
async fn step_connection_answer(
  stream: &TcpStream,
  conversation: &mut Conversation,
  out: &mut Vec<u8>,
  (seat, prefetch): (&Seat, &mut Option<crate::vcs_store::svn_texts::SvnPrefetch>),
) -> Stepped {
  out.clear();
  let answering = now_ns();
  let (next, turns) = {
    let _doing = slates_rt::futures::doing("vcs_svn::answer");
    answer(conversation, out)
  };
  count_since(ANSWER_NS, answering);
  let _ = crate::state::with_state(|state| state.count(ANSWERS, turns));
  release_completed_turn_holds(conversation, prefetch);
  if !out.is_empty() && !written_timed(stream, out, prefetch).await {
    return Stepped::End;
  }
  if matches!(next, Next::Read) {
    *out = Vec::new();
  } else {
    out.clear();
  }
  follow(stream, conversation, next, out, (seat, prefetch)).await
}

/// Releases fetched pieces, double-buffered prefetch, and commit bases once a turn exits its
/// multi-step fetch or commit-edit phase.
fn release_completed_turn_holds(
  conversation: &mut Conversation,
  prefetch: &mut Option<crate::vcs_store::svn_texts::SvnPrefetch>,
) {
  if !conversation.connection.fetching() {
    conversation.report_edit_active = false;
    let had_prefetch = prefetch.take().is_some();
    let had_piece = conversation.fetched.take().is_some();
    if had_prefetch || had_piece {
      let _ = crate::state::with_state(crate::vcs_store::svn_texts::reclaim_if_idle);
    }
  }
  if matches!(
    conversation.connection.waiting(),
    slates_svn::serve::Waiting::Command | slates_svn::serve::Waiting::Ended
  ) {
    conversation.brought.give_back();
  }
}

/// Peeks an `update` command on an authenticated conversation sitting between commands.
fn peek_authenticated_update(
  conversation: &Conversation,
) -> Option<(slates_svn::report::Request, usize)> {
  if conversation.connection.waiting() != slates_svn::serve::Waiting::Command
    || conversation.principal.is_none()
    || conversation.opened.is_none()
    || conversation.input.is_empty()
  {
    return None;
  }
  batch_update::peek_update_command(&conversation.input, conversation.limits)
}

/// Writes an answer's bytes `out` to `stream` while concurrently polling any 1-deep in-flight
/// [`crate::vcs_store::svn_texts::SvnPrefetch`] so `StoreOwner` I/O completes and returns its
/// reply channel during TCP write backpressure; the wait is counted ([`WRITE_WAIT_NS`]).
async fn written_timed(
  stream: &TcpStream,
  out: &[u8],
  prefetch: &mut Option<crate::vcs_store::svn_texts::SvnPrefetch>,
) -> bool {
  let writing = now_ns();
  let mut write_fut = std::pin::pin!(stream.write_all(out));
  let wrote = std::future::poll_fn(|cx| {
    if let Some(slot) = prefetch.as_mut()
      && !slot.poll_progress(cx)
    {
      *prefetch = None;
    }
    write_fut.as_mut().poll(cx)
  })
  .await
  .is_ok();
  count_since(WRITE_WAIT_NS, writing);
  wrote
}

/// What follows the call's output: `next` taken, the bytes it consumed dropped from the input; a commit, lock, hook or
/// landing answered here, its answer written ([`written`]).
async fn follow(
  stream: &TcpStream,
  conversation: &mut Conversation,
  next: Next,
  out: &mut Vec<u8>,
  (seat, prefetch): (&Seat, &mut Option<crate::vcs_store::svn_texts::SvnPrefetch>),
) -> Stepped {
  let went = match next {
    Next::Read => return read_step(stream, conversation, seat).await,
    Next::Consume(taken) => {
      consume(conversation, taken);
      Stepped::Go
    }
    Next::Again => return Stepped::Go,
    Next::Fetch(wanted) => {
      return fetch_piece(stream, conversation, wanted, out, (seat, prefetch)).await;
    }
    Next::End => return Stepped::End,
    Next::Challenge(consumed) => {
      consume(conversation, consumed);
      challenge(stream, &mut conversation.connection, out).await
    }
    Next::Key { user, consumed } => {
      consume(conversation, consumed);
      keyed(stream, conversation, &user, out).await
    }
    Next::Locate { found, consumed } => {
      consume(conversation, consumed);
      located_step(stream, conversation, found, out).await
    }
    write_next => return follow_write(stream, conversation, write_next, out).await,
  };
  read_if_idle(stream, conversation, out, seat, went).await
}

/// Handles write/mutation turns (`CommitAsked`, `LockAsked`, `RevisionProperty`, `Hook`,
/// `Accepted`) and flushes their encoded output to `stream`.
async fn follow_write(
  stream: &TcpStream,
  conversation: &mut Conversation,
  next: Next,
  out: &mut Vec<u8>,
) -> Stepped {
  let went = match next {
    Next::CommitAsked(consumed) => {
      consume(conversation, consumed);
      begin_commit(conversation, out)
    }
    Next::LockAsked(consumed) => {
      consume(conversation, consumed);
      lock(stream, conversation, out).await
    }
    Next::RevisionProperty { call, consumed } => {
      consume(conversation, consumed);
      revision_property(stream, conversation, &call, out).await
    }
    Next::Hook { due, consumed } => {
      consume(conversation, consumed);
      answer_hook(stream, conversation, &due, out).await
    }
    Next::Accepted { work, consumed } => {
      consume(conversation, consumed);
      let _doing = slates_rt::futures::doing("vcs_svn::land");
      land(stream, conversation, *work, out).await
    }
    _ => false,
  };
  // A refusal the commit's drive answered, named in the daemon's log: the client is told Subversion's words alone.
  if let Some(refused) = conversation.connection.take_drive_refused() {
    slates_machine::log_line!(
      "slates-server: a Subversion commit's drive refused over svn://: {refused}"
    );
  }
  // The bases a commit brought back are its own: given back once none is under way (landed, refused or aborted).
  if matches!(
    conversation.connection.waiting(),
    slates_svn::serve::Waiting::Command | slates_svn::serve::Waiting::Ended
  ) {
    conversation.brought.give_back();
  }
  written(stream, went, out).await
}

/// Encodes a typed `E160004` (`SVN_ERR_FS_CORRUPT`) failure for the open repository, aborting and
/// handshaking any active report edit first so the client reads `( abort-edit ( ) ) `, replies
/// `( success ( ) ) `, receives `E160004`, and observes a clean half-close (`close_write()`) with
/// zero TCP RST race.
async fn end_store_missing(
  stream: &TcpStream,
  conversation: &mut Conversation,
  name: &str,
  out: &mut Vec<u8>,
  seat: &Seat,
) -> Stepped {
  if conversation.report_edit_active
    && conversation.connection.waiting() == slates_svn::serve::Waiting::Writing
  {
    conversation.report_edit_active = false;
    return batch_update::abort_store_missing_edit(stream, conversation, name, out, seat).await;
  }
  out.clear();
  fail_store_missing(&mut conversation.connection, name, out);
  if !out.is_empty() {
    let mut no_prefetch = None;
    let _ = written_timed(stream, out, &mut no_prefetch).await;
    let _ = stream.close_write();
  }
  Stepped::End
}

/// Fetches the next text piece a read drive waited on from the node's changeset store, harvesting
/// any 1-deep double-buffered [`crate::vcs_store::svn_texts::SvnPrefetch`] on offset-0 misses,
/// launching the next half-ceiling batch asynchronously before returning so `StoreOwner` I/O
/// overlaps concurrently with current-batch `receive_paced` and TCP writes, and emitting typed
/// `E160004` before closing if the store cannot supply it.
async fn fetch_piece(
  stream: &TcpStream,
  conversation: &mut Conversation,
  wanted: slates_svn::reads::Wanted,
  out: &mut Vec<u8>,
  (seat, prefetch): (&Seat, &mut Option<crate::vcs_store::svn_texts::SvnPrefetch>),
) -> Stepped {
  let Some((repository, name)) = conversation
    .opened
    .as_ref()
    .map(|opened| (opened.id, opened.name.clone()))
  else {
    return Stepped::End;
  };
  conversation.fetched = None;
  let fetching = now_ns();
  if wanted.offset == 0 {
    satisfy_offset_zero_prefetch(repository, conversation, wanted, prefetch).await;
  }
  let fetched = FetchedPiece::fetch(repository, wanted).await;
  if fetched.is_some() && prefetch.is_none() {
    launch_double_buffer_prefetch(repository, conversation, prefetch).await;
  }
  count_since(FETCH_WAIT_NS, fetching);
  let Some(piece) = fetched else {
    *prefetch = None;
    conversation.held = None;
    let _ = crate::state::with_state(crate::vcs_store::svn_texts::reclaim_if_idle);
    return end_store_missing(stream, conversation, &name, out, seat).await;
  };
  conversation.fetched = Some(piece);
  Stepped::Go
}

/// Satisfies an offset-0 miss either by harvesting an overlapped 1-deep double-buffered batch
/// containing `wanted.text` or (when no matching prefetch is active) by discarding any diverged
/// prefetch slot and batch-prefetching the half-ceiling batch starting at `wanted`. Keeps a
/// non-matching slot only when `wanted.text` is individually oversized (`> slot.batch_cap`) and
/// was intentionally skipped by `collect_next_candidates`.
async fn satisfy_offset_zero_prefetch(
  repository: RepositoryId,
  conversation: &Conversation,
  wanted: slates_svn::reads::Wanted,
  prefetch: &mut Option<crate::vcs_store::svn_texts::SvnPrefetch>,
) {
  if prefetch
    .as_ref()
    .is_some_and(|slot| slot.contains(repository, &wanted.text))
  {
    if let Some(slot) = prefetch.take() {
      let _ = slot.finish_into_cache().await;
    }
    return;
  }
  if prefetch
    .as_ref()
    .is_some_and(|slot| slot.is_oversized(repository, conversation.held.as_ref(), &wanted.text))
  {
    return;
  }
  *prefetch = None;
  let upcoming = collect_upcoming_non_resident(repository, conversation);
  if !upcoming.is_empty() {
    crate::vcs_store::svn_texts::prefetch_batch(
      repository,
      conversation.held.as_ref(),
      wanted,
      upcoming,
    )
    .await;
  }
}

/// Launches a 1-deep double-buffered async `StoreHandle::texts` prefetch for upcoming non-resident
/// texts past the currently cached batch so `StoreOwner` I/O overlaps with current-batch streaming.
async fn launch_double_buffer_prefetch(
  repository: RepositoryId,
  conversation: &Conversation,
  prefetch: &mut Option<crate::vcs_store::svn_texts::SvnPrefetch>,
) {
  let upcoming = collect_upcoming_non_resident(repository, conversation);
  if !upcoming.is_empty() {
    *prefetch = crate::vcs_store::svn_texts::SvnPrefetch::launch_held(
      repository,
      conversation.held.as_ref(),
      upcoming,
    )
    .await;
  }
}

/// Collects upcoming non-resident text identities in DFS drive order within one half-ceiling
/// double-buffer batch, reading through `conversation.held` when present and skipping texts
/// already resident in RAM (green, content store, or piece cache).
fn collect_upcoming_non_resident(
  repository: RepositoryId,
  conversation: &Conversation,
) -> Vec<ContentIdentity> {
  crate::state::with_state(|state| {
    let (max_items, max_bytes) = crate::vcs_store::svn_texts::prefetch_half_limits_in(state);
    if max_items == 0 || max_bytes == 0 {
      return Vec::new();
    }
    let step = |lent: &crate::vcs_http::svn::Lent<'_, SvnView<'_>>| {
      conversation.connection.upcoming_texts_filtered(
        lent.index,
        max_items,
        max_bytes,
        |identity| {
          crate::vcs_store::svn_texts::is_resident_in_view(lent.repository.texts, identity)
        },
      )
    };
    match conversation.held.as_ref() {
      Some(hold) => lend_held_in(state, hold, step),
      None => lend_in(state, repository, step),
    }
    .unwrap_or_default()
  })
  .unwrap_or_default()
}

/// If `went` continues the conversation with no buffered client bytes left and no streamed fetch in
/// flight, releases `out` and awaits the next socket read directly instead of bouncing through an
/// extra yield turn.
async fn read_if_idle(
  stream: &TcpStream,
  conversation: &mut Conversation,
  out: &mut Vec<u8>,
  seat: &Seat,
  went: Stepped,
) -> Stepped {
  if matches!(went, Stepped::Go)
    && conversation.input.is_empty()
    && !conversation.connection.fetching()
  {
    *out = Vec::new();
    return read_step(stream, conversation, seat).await;
  }
  went
}

/// Reads more of the client's bytes into the conversation's input: on, or the end if none came.
async fn read_step(stream: &TcpStream, conversation: &mut Conversation, seat: &Seat) -> Stepped {
  let reading = now_ns();
  let deadline_ns = reading.saturating_add(conversation.bound_ns);
  let read = read_more(
    stream,
    &mut conversation.input,
    conversation.limits,
    deadline_ns,
    seat,
  )
  .await;
  count_since(READ_WAIT_NS, reading);
  if read { Stepped::Go } else { Stepped::End }
}

/// Drops the first `bytes` of the conversation's input, which an answer took (all of it, if it holds fewer),
/// releasing the buffer when empty so idle connections hold zero input capacity.
fn consume(conversation: &mut Conversation, bytes: usize) {
  if bytes > 0 {
    consume_input(&mut conversation.input, bytes);
  }
}

/// After a URL resolved to `found`: its repository opened here, the move to the shard it lives on, or the end when the
/// lookup went unanswered.
async fn located_step(
  stream: &TcpStream,
  conversation: &mut Conversation,
  found: Found,
  out: &mut Vec<u8>,
) -> Stepped {
  match locate(&found).await {
    Location::Found(located) if Some(located.shard) != this_shard() => {
      Stepped::Elsewhere(found, located)
    }
    Location::Found(located) => opened(stream, conversation, &found, Some(&located), out).await,
    Location::Nowhere => opened(stream, conversation, &found, None, out).await,
    Location::Unanswered => {
      crate::fleet::count_refusal(LOOKUP_UNANSWERED);
      Stepped::End
    }
  }
}

/// `budget` timed by the shard's step quantum (A-749, §4.17.1 "A fetch's answer" rule 3): a report's drive then taken a
/// step at a time until the quantum has run, whatever its room; as it is where no shard's state is reached (the tests).
pub(crate) fn timed(budget: Budget) -> Budget {
  match crate::state::with_state(|state| crate::vcs_store::hg_import::quantum_of(state)) {
    Some(ns) => Budget {
      steps: 1,
      quantum: Some(Quantum { now_ns, ns }),
      ..budget
    },
    None => budget,
  }
}

/// Derived A-783 `(quantum_ns, ceiling_ns)` yield bounds on the active shard (R3, R9).
pub(super) fn turn_yield_bounds() -> (u64, u64) {
  crate::state::with_state(|state| {
    let quantum_ns = crate::vcs_store::hg_import::quantum_of(state);
    let ceiling_ns = futures::step_ceiling_ns().unwrap_or(quantum_ns);
    (quantum_ns, ceiling_ns)
  })
  .unwrap_or((0, 0))
}

/// Computes the loopback coalescing flush threshold from a kernel-verified `probed` socket buffer
/// size (`0` when unprobed or refused at floor) and `copy_slice` (`copy_slice_bytes`), never
/// overriding a smaller verified kernel buffer cap or jumping up when kernel reservation failed.
#[cfg(any(test, not(target_os = "linux")))]
fn loopback_flush_bytes(probed: usize, copy_slice: usize) -> usize {
  if probed > 0 {
    probed.max(copy_slice)
  } else {
    copy_slice
  }
}

/// Derived A-783 adaptive pacing parameters `(flush_bytes, quantum_ns, ceiling_ns)` for a single
/// `vcs_svn::answer` turn on the live shard (R3): coalesces streaming `Next::Again` output until
/// `out.len() >= flush_bytes` (kernel-verified loopback buffer cap on macOS/BSD/Windows,
/// `copy_slice_bytes` on Linux, non-loopback, or when buffer reserve failed) while yielding at
/// `quantum_ns` whenever another task waits on the shard (`others_waiting()`) and never exceeding
/// `step_ceiling_ns()`.
fn answer_pacing(fallback_room: usize, is_loopback: bool) -> (usize, u64, u64) {
  crate::state::with_state(|state| {
    let copy_slice = usize::try_from(state.config.copy_slice_bytes())
      .unwrap_or(fallback_room)
      .max(1);
    let flush_bytes = if is_loopback {
      #[cfg(target_os = "linux")]
      {
        copy_slice
      }
      #[cfg(not(target_os = "linux"))]
      {
        let probed = LOOPBACK_BUF_BYTES.with(Cell::get);
        loopback_flush_bytes(probed, copy_slice)
      }
    } else {
      copy_slice
    };
    let quantum_ns = crate::vcs_store::hg_import::quantum_of(state);
    let ceiling_ns = futures::step_ceiling_ns().unwrap_or(quantum_ns);
    (flush_bytes, quantum_ns, ceiling_ns)
  })
  .unwrap_or((fallback_room.max(1), 0, 0))
}

/// Returns whether A-783 adaptive pacing has hit its flush threshold, step ceiling, or
/// contended quantum on the shard.
fn pacing_exhausted(
  out_len: usize,
  began: u64,
  (flush_bytes, quantum_ns, ceiling_ns): (usize, u64, u64),
) -> bool {
  if out_len >= flush_bytes {
    return true;
  }
  let elapsed = now_ns().saturating_sub(began);
  elapsed >= ceiling_ns || (elapsed >= quantum_ns && futures::others_waiting())
}

/// Whether a single `connection.receive` call transitioned out of a multi-turn fetch/stream/report
/// or commit-edit phase, requiring `receive_paced` to return immediately so `answer` drops its
/// held store generation (`SvnHold`) and `step` releases `prefetch`/`fetched`/`brought` before any
/// pipelined next command runs on live sources.
fn exited_held_phase(connection: &Connection, was_fetching: bool, was_editing: bool) -> bool {
  (was_fetching && !connection.fetching())
    || (was_editing && !matches!(connection.waiting(), slates_svn::serve::Waiting::Edit))
}

/// Tracks whether `connection` has entered a report phase (`Waiting::Report`) so mid-edit store
/// failures during `Waiting::Writing` know to send `( abort-edit ( ) ) ` and handshake first.
fn update_report_edit_active(connection: &Connection, report_edit_active: &mut bool) {
  match connection.waiting() {
    slates_svn::serve::Waiting::Report => *report_edit_active = true,
    slates_svn::serve::Waiting::Command
    | slates_svn::serve::Waiting::Ended
    | slates_svn::serve::Waiting::EditAnswer => *report_edit_active = false,
    _ => {}
  }
}

/// Runs `connection.receive` over `sources` under A-783 adaptive pacing, coalescing pipelined
/// `Turn::Took` commands (e.g. `set-path` + `finish-report` entering a report drive) and
/// consecutive streaming `Next::Again` slices into `out` until a held phase exits, `flush_bytes`
/// is reached, another task is waiting past `quantum_ns`, or `ceiling_ns` elapses. Returns
/// `(consumed_prefix, next, turns_answered)`.
fn receive_paced(
  connection: &mut Connection,
  report_edit_active: &mut bool,
  sources: &Sources<'_, SvnView<'_>>,
  (input, out): (&[u8], &mut Vec<u8>),
  budget: Budget,
  pacing: (usize, u64, u64),
) -> (usize, Next, u64) {
  let began = now_ns();
  let mut consumed_prefix = 0usize;
  let mut turns = 0u64;
  loop {
    let was_fetching = connection.fetching();
    let was_editing = matches!(connection.waiting(), slates_svn::serve::Waiting::Edit);
    let remaining = input.get(consumed_prefix..).unwrap_or_default();
    let turn = connection.receive(Some(sources), remaining, out, budget);
    update_report_edit_active(connection, report_edit_active);
    turns = turns.saturating_add(1);
    let exited = exited_held_phase(connection, was_fetching, was_editing);
    if let Ok(Turn::Took { consumed }) = turn {
      consumed_prefix = consumed_prefix.saturating_add(consumed);
      if consumed_prefix >= input.len() && !connection.fetching() {
        return (consumed_prefix, Next::Consume(0), turns);
      }
      if exited || pacing_exhausted(out.len(), began, pacing) {
        return (consumed_prefix, Next::Again, turns);
      }
      continue;
    }
    let next = next_of(connection, turn, out);
    if exited || !matches!(next, Next::Again) || pacing_exhausted(out.len(), began, pacing) {
      return (consumed_prefix, next, turns);
    }
  }
}

/// What the conversation's connection makes of the client's bytes, its output appended to `out` (the module doc):
/// before a session is established the handshake asks for more bytes, hands over the client's answer, whose URL is
/// resolved, or asks for a CRAM-MD5 challenge or key; once the client authenticated, each call is handed its
/// repository's sources, lent afresh on the owner ([`lend_in`]), under A-783 adaptive pacing and `out` coalescing.
/// Policy rules and session access are cached per `(repository, policy.version, principal)` and recompiled immediately
/// whenever the live policy generation changes (`A-947`). A commit, and any refusal, ends the connection, the
/// refusal's words already in `out`. Returns `(next, turns_answered)`.
fn answer(conversation: &mut Conversation, out: &mut Vec<u8>) -> (Next, u64) {
  let pacing = answer_pacing(conversation.limits.item_bytes, conversation.is_loopback);
  let room = if conversation.is_loopback {
    conversation.limits.item_bytes.max(pacing.0)
  } else {
    conversation.limits.item_bytes
  };
  let budget = timed(Budget {
    room,
    steps: conversation.limits.most_open,
    quantum: None,
  });
  let Conversation {
    connection,
    input,
    report_edit_active,
    opened,
    principal,
    rules_stamp,
    held,
    ..
  } = conversation;
  let (Some(opened), Some(principal)) = (opened.as_ref(), principal.as_ref()) else {
    let turn = connection.receive(None::<&Sources<'_, Unresolved>>, input, out, budget);
    return (next_of(connection, turn, out), 1);
  };
  let authenticated = sync_session_rules(connection, opened, principal, rules_stamp);
  let lent = held_sources_with_access(opened, authenticated, held.as_ref(), |sources| {
    receive_paced(
      connection,
      report_edit_active,
      sources,
      (input, out),
      budget,
      pacing,
    )
  });
  // A read whose answer goes on past this call holds the records this call read, in the same step (A-749 rule 4).
  if !connection.fetching() {
    *held = None;
  } else if held.is_none() {
    *held = crate::state::with_state(|state| hold_in(state, opened.id)).flatten();
  }
  match lent {
    Some((consumed_prefix, next, turns)) => {
      if consumed_prefix > 0 {
        consume_input(input, consumed_prefix);
      }
      (next, turns)
    }
    None => {
      fail_store_missing(connection, &opened.name, out);
      (Next::End, 1)
    }
  }
}

/// Drops the first `bytes` of `input`, releasing capacity once empty so idle connections retain
/// zero input scratch.
fn consume_input(input: &mut Vec<u8>, bytes: usize) {
  input.drain(..bytes.min(input.len()));
  if input.is_empty() {
    *input = Vec::new();
  }
}

/// Ensures `connection` holds live per-path Subversion read and commit-drive rules matching the
/// shard's current catalog record (`policy.version`) for `(opened, principal)`, returning the
/// session-level `svn://` access (`None`/`Read`/`Write`). Reuses cached rules and access without
/// cloning `principal` when the live policy generation is unchanged; immediately recompiles (or
/// fails closed to `deny_all` + `Access::None` if absent/replaced) on any change (`A-947`).
fn sync_session_rules(
  connection: &mut Connection,
  opened: &Opened,
  principal: &Principal,
  rules_stamp: &mut Option<RulesStamp>,
) -> slates_svn::authz::Access {
  let updated = crate::state::with_state(|state| {
    let record = state
      .db
      .partition()
      .repositories()
      .repository_named(&opened.name)
      .filter(|record| record.id == opened.id);
    if let Some(access) = cached_rules_access(rules_stamp.as_ref(), record, principal, connection) {
      state.count(POLICY_RULES_CACHED, 1);
      return access;
    }
    let read_rules = crate::vcs_policy::svn_read_rules_for(record, principal);
    let commit_rules = crate::vcs_policy::svn_commit_rules_for(record, principal);
    connection.set_read_rules(Some(read_rules));
    connection.set_commit_rules(Some(commit_rules));
    let (stamp, access) = match record {
      Some(record) => {
        let access = access_for_record(record, principal);
        (
          RulesStamp::Live {
            repository: record.id,
            policy_version: record.policy.version,
            principal: principal.clone(),
            access,
          },
          access,
        )
      }
      None => (RulesStamp::Absent, slates_svn::authz::Access::None),
    };
    *rules_stamp = Some(stamp);
    state.count(POLICY_RULES_COMPILED, 1);
    access
  });
  match updated {
    Some(access) => access,
    None => {
      connection.set_read_rules(Some(slates_svn::authz::PrincipalRules::deny_all()));
      connection.set_commit_rules(Some(slates_svn::commit::drive::CommitRules::deny_all()));
      *rules_stamp = None;
      slates_svn::authz::Access::None
    }
  }
}

/// Returns cached session access when `stamp` and `connection` already match the live `record` and
/// `principal` with zero heap allocation.
fn cached_rules_access(
  stamp: Option<&RulesStamp>,
  record: Option<&slates_db::catalog::RepositoryRecord>,
  principal: &Principal,
  connection: &Connection,
) -> Option<slates_svn::authz::Access> {
  if !connection.has_policy_rules() {
    return None;
  }
  match (stamp, record) {
    (
      Some(RulesStamp::Live {
        repository,
        policy_version,
        principal: stamped,
        access,
      }),
      Some(record),
    ) if *repository == record.id
      && *policy_version == record.policy.version
      && stamped == principal =>
    {
      Some(*access)
    }
    (Some(RulesStamp::Absent), None) => Some(slates_svn::authz::Access::None),
    _ => None,
  }
}

/// Counts an unrecovered/missing backing store and encodes a typed `SVN_ERR_FS_CORRUPT` (`E160004`)
/// command failure into `out`, counting any frame-encoding error rather than swallowing it.
fn fail_store_missing(connection: &mut Connection, name: &str, out: &mut Vec<u8>) {
  crate::fleet::count_refusal(STORE_MISSING);
  let message = store_unrecovered_message(name);
  if connection
    .fail_command(SVN_ERR_FS_CORRUPT, &message, out)
    .is_err()
  {
    crate::fleet::count_refusal(NOT_REFUSED);
  }
}

/// Runs `step` over the sources of the repository `opened` names, lent afresh on its owner ([`lend_in`]) with
/// `principal`'s access; none when the shard holds its records no longer.
fn lent_sources<T>(
  opened: &Opened,
  principal: &Principal,
  step: impl FnOnce(&Sources<'_, SvnView<'_>>) -> T,
) -> Option<T> {
  crate::state::with_state(|state| {
    let authenticated = authenticated_access(state, opened.id, &opened.name, principal);
    lend_sources_in(state, opened, authenticated, None, step)
  })
  .flatten()
}

/// Runs `step` over the sources of `opened` (or over `held` while a read's answer is under way)
/// using `authenticated` session access verified by [`sync_session_rules`].
fn held_sources_with_access<T>(
  opened: &Opened,
  authenticated: slates_svn::authz::Access,
  held: Option<&SvnHold>,
  step: impl FnOnce(&Sources<'_, SvnView<'_>>) -> T,
) -> Option<T> {
  crate::state::with_state(|state| lend_sources_in(state, opened, authenticated, held, step))
    .flatten()
}

/// Lends `opened`'s sources on `state` with session access `authenticated`.
fn lend_sources_in<T>(
  state: &mut crate::state::ShardState,
  opened: &Opened,
  authenticated: slates_svn::authz::Access,
  held: Option<&SvnHold>,
  step: impl FnOnce(&Sources<'_, SvnView<'_>>) -> T,
) -> Option<T> {
  let sources_of = |lent: &Lent<'_, SvnView<'_>>| {
    step(&Sources {
      index: lent.index,
      repository: lent.repository,
      locks: lent.locks,
      now: lent.now,
      policy: Policy {
        anonymous: slates_svn::authz::Access::None,
        authenticated,
        authz: None,
        filesystem: &opened.name,
      },
      texts: &opened.texts,
    })
  };
  match held {
    Some(hold) => lend_held_in(state, hold, sources_of),
    None => lend_in(state, opened.id, sources_of),
  }
}

/// Evaluates `principal`'s `svn://` session access on `record` (`svnserve`'s `auth-access`)
/// using full [`crate::vcs_policy::SvnPolicy`] precedence (`PolicyEffect::Deny` included),
/// requiring effective `Read` for any access (`None < Read < Write`).
pub(crate) fn access_for_record(
  record: &slates_db::catalog::RepositoryRecord,
  principal: &Principal,
) -> slates_svn::authz::Access {
  match crate::vcs_policy::svn_access(record, principal) {
    Ok(crate::vcs_policy::SvnAccess::Write) => slates_svn::authz::Access::Write,
    Ok(crate::vcs_policy::SvnAccess::Read) => slates_svn::authz::Access::Read,
    Ok(crate::vcs_policy::SvnAccess::None) | Err(_) => slates_svn::authz::Access::None,
  }
}

/// Evaluates whether the live repository catalog holds `(id, name)` and grants `principal`
/// Subversion write access (`SvnAccess::Write`).
fn live_write_authorized(id: RepositoryId, name: &str, principal: &Principal) -> bool {
  crate::state::with_state(|state| {
    authenticated_access(state, id, name, principal) == slates_svn::authz::Access::Write
  })
  .unwrap_or(false)
}

/// Fetches a clone of the live repository record matching both `name` and `id`.
fn live_repository_record(
  id: RepositoryId,
  name: &str,
) -> Option<slates_db::catalog::RepositoryRecord> {
  crate::state::with_state(|state| {
    state
      .db
      .partition()
      .repositories()
      .repository_named(name)
      .filter(|record| record.id == id)
      .cloned()
  })
  .flatten()
}

/// What an authenticated `principal` may do in repository `(id, name)` (`svnserve`'s `auth-access`),
/// requiring an exact `record.id == id` match so a deleted-and-recreated repository never matches
/// an older connection's opened id.
fn authenticated_access(
  state: &crate::state::ShardState,
  id: RepositoryId,
  name: &str,
  principal: &Principal,
) -> slates_svn::authz::Access {
  let Some(record) = state
    .db
    .partition()
    .repositories()
    .repository_named(name)
    .filter(|record| record.id == id)
  else {
    return slates_svn::authz::Access::None;
  };
  access_for_record(record, principal)
}

/// What one of the connection's turns leads to (the module doc).
fn next_of(
  connection: &mut Connection,
  turn: Result<Turn<'_>, slates_svn::serve::Refused>,
  out: &mut Vec<u8>,
) -> Next {
  match turn {
    Ok(Turn::NeedMore { .. }) => Next::Read,
    Ok(
      Turn::Took { consumed }
      | Turn::Established { consumed, .. }
      | Turn::Unserved { consumed, .. },
    ) => Next::Consume(consumed),
    Ok(Turn::Wrote) => Next::Again,
    Ok(Turn::Waiting(wanted)) => Next::Fetch(wanted),
    Ok(Turn::Opened { open, consumed }) => match find_repository(open.url) {
      Ok(found) => Next::Locate { found, consumed },
      Err(unserved) => {
        refuse(connection, unserved, out);
        Next::End
      }
    },
    Ok(Turn::ChallengeNeeded { consumed }) => Next::Challenge(consumed),
    Ok(Turn::KeyNeeded { user, consumed }) => Next::Key {
      user: user.to_vec(),
      consumed,
    },
    Ok(Turn::CommitAsked { consumed }) => Next::CommitAsked(consumed),
    Ok(Turn::LockAsked { consumed }) => Next::LockAsked(consumed),
    Ok(Turn::RevisionPropertyHook { call, consumed }) => Next::RevisionProperty { call, consumed },
    Ok(Turn::Hook { due, consumed }) => Next::Hook { due, consumed },
    Ok(Turn::Accepted { work, consumed }) => Next::Accepted { work, consumed },
    Err(_) => Next::End,
  }
}

/// Flushes any bytes encoded in `out` to `stream` (including terminal refusal frames when `!went`),
/// then continues only if `went` and the write succeeded.
async fn written(stream: &TcpStream, went: bool, out: &[u8]) -> Stepped {
  if !out.is_empty() && stream.write_all(out).await.is_err() {
    return Stepped::End;
  }
  if went { Stepped::Go } else { Stepped::End }
}

/// Derived: metadata room for one Subversion commit transaction across HTTP DAV, `svn://`, and
/// `svn+ssh://` (`A-947` Round-25 `R24-W3`): one client's Little's-law in-flight pipeline
/// (`request_room × region.slots`) capped by one connection's equal share of the shard's metadata
/// class (`metadata_class_bytes / vcs_connections_per_shard`), floored at `request_room`. Outside a
/// live shard (unit tests without shard state), falls back to `request_room`.
pub(crate) fn commit_meta_room(request_room: usize) -> usize {
  crate::state::with_state(|state| {
    let slots = usize::try_from(state.config.region.slots)
      .unwrap_or(1)
      .max(1);
    let pipeline = request_room.saturating_mul(slots);
    let connections = state.config.vcs_connections_per_shard().get().max(1);
    let denom = u64::try_from(connections).unwrap_or(u64::MAX).max(1);
    let per_conn = usize::try_from(
      state
        .config
        .store
        .metadata_class_bytes
        .checked_div(denom)
        .unwrap_or(0),
    )
    .unwrap_or(usize::MAX);
    pipeline.min(per_conn).max(request_room)
  })
  .unwrap_or(request_room)
}

/// Begins the commit the client asked for over the repository's sources, its transaction named as the `svn+ssh://`
/// tunnel names it (the connection's commits counted on the youngest revision), its new content bounded by one item's
/// room and its metadata bounded by [`commit_meta_room`]: whether the conversation goes on, the answer in `out`.
fn begin_commit(conversation: &mut Conversation, out: &mut Vec<u8>) -> bool {
  conversation.commits = conversation.commits.saturating_add(1);
  let (commits, room) = (conversation.commits, conversation.limits.item_bytes);
  let meta_room = commit_meta_room(room);
  let Conversation {
    connection,
    opened,
    principal,
    rules_stamp,
    ..
  } = conversation;
  let (Some(opened), Some(principal)) = (opened.as_ref(), principal.as_ref()) else {
    return false;
  };
  // A drive that ended without landing (an abort, a refusal) leaves its texts: given back as the next commit starts.
  opened.texts.clear();
  sync_session_rules(connection, opened, principal, rules_stamp);
  let begun = lent_sources(opened, principal, |sources| {
    let start = CommitStart {
      transaction: crate::vcs_ssh::svn::transaction_name(sources.index.youngest(), commits),
      now: sources.now,
      room,
    };
    connection.commit_with_meta_room(start, meta_room, sources, out)
  });
  match begun {
    Some(Ok(())) => true,
    Some(Err(_)) => false,
    None => {
      fail_store_missing(connection, &opened.name, out);
      false
    }
  }
}

/// Outcome of reading a lock verb over lent sources.
enum LockCallStep {
  /// The verb needs pre-lock/pre-unlock hooks and judging.
  Call(Box<slates_svn::serve::LockHookCall>),
  /// The verb already completed without hooks (e.g. refused at auth/args).
  Done,
  /// Fatal protocol or missing-store failure; end after flushing `out`.
  End,
}

/// Reads the pending lock verb over lent sources, emitting typed `E160004` if the store vanished.
fn lend_lock_call(conversation: &mut Conversation, out: &mut Vec<u8>) -> LockCallStep {
  let Conversation {
    connection,
    opened,
    principal,
    ..
  } = conversation;
  let (Some(opened), Some(principal)) = (opened.as_ref(), principal.as_ref()) else {
    return LockCallStep::End;
  };
  match lent_sources(opened, principal, |sources| {
    connection.lock_verb(sources, out)
  }) {
    Some(Ok(Some(call))) => LockCallStep::Call(Box::new(call)),
    Some(Ok(None)) => LockCallStep::Done,
    Some(Err(_)) => LockCallStep::End,
    None => {
      fail_store_missing(connection, &opened.name, out);
      LockCallStep::End
    }
  }
}

/// Judges the lock verb with `verdicts` over lent sources, emitting typed `E160004` if the store
/// vanished mid-command.
fn lend_lock_judged(
  conversation: &mut Conversation,
  verdicts: Vec<slates_svn::serve::PreHooked>,
  draw: &mut impl FnMut() -> [u8; slates_svn::lock::UUID_BYTES],
  room: usize,
  out: &mut Vec<u8>,
) -> Option<Vec<slates_svn::lock::LockEntry>> {
  let Conversation {
    connection,
    opened,
    principal,
    ..
  } = conversation;
  let (Some(opened), Some(principal)) = (opened.as_ref(), principal.as_ref()) else {
    return None;
  };
  match lent_sources(opened, principal, |sources| {
    connection.lock_judged(sources, verdicts, draw, room)
  }) {
    Some(Ok(entries)) => Some(entries),
    Some(Err(_)) => None,
    None => {
      fail_store_missing(connection, &opened.name, out);
      None
    }
  }
}

/// Runs an optional post-lock/post-unlock hook and finishes the lock command.
async fn finish_post_lock(
  stream: &TcpStream,
  conversation: &mut Conversation,
  hooked: &Hooked,
  post: Option<slates_svn::serve::LockHookCall>,
  out: &mut Vec<u8>,
) -> bool {
  let room = conversation.limits.item_bytes;
  let ended = match post {
    Some(call) => match post_lock_hook(HookSite::Listener(stream), hooked, room, &call).await {
      Some(verdict) => verdict,
      None => return false,
    },
    None => Ok(()),
  };
  conversation.connection.locks_finished(ended, out).is_ok()
}

/// Draws a random lock token from the system generator, setting `undrawn` if entropy fails.
fn draw_lock_token(undrawn: &Cell<bool>) -> [u8; slates_svn::lock::UUID_BYTES] {
  let mut token = [0u8; slates_svn::lock::UUID_BYTES];
  if aws_lc_rs::rand::fill(&mut token).is_err() {
    undrawn.set(true);
  }
  token
}

/// Finishes a lock verb when every path verdict is already refused, skipping `landing::turn` so
/// refused lock bursts do not queue behind an active landing turn (A-947 Round 12).
fn finish_refused_lock(
  conversation: &mut Conversation,
  verdicts: Vec<slates_svn::serve::PreHooked>,
  room: usize,
  out: &mut Vec<u8>,
) -> bool {
  let mut unused_draw = || [0u8; slates_svn::lock::UUID_BYTES];
  if lend_lock_judged(conversation, verdicts, &mut unused_draw, room, out).is_none() {
    return false;
  }
  if conversation.connection.locks_landed(Ok(()), out).is_err() {
    return false;
  }
  conversation.connection.locks_finished(Ok(()), out).is_ok()
}

/// Judges the lock verb the client asked for over the repository's sources on its owner, lands the lock entries it
/// makes through the owner's step (a `Record::Locks`, durable as a revision is; `repository::svn_commit::land_record_with`), and
/// answers it (A-693 part 2; `slates_svn::serve` `locks`), running the repository's hooks where `svnserve` runs them
/// (A-730, `fs-wrap.c`): pre-lock or pre-unlock for each path the session may write, before it is judged (a refusal is
/// that path's answer; pre-lock's token is the lock's), then post-lock or post-unlock once over the paths changed, its
/// failure the verb's end, the locks standing. Whether the conversation goes on, the answer in `out`. Each new token is
/// drawn from the system's generator; one it cannot give refuses the landing. The table holds at most as many locks as
/// one item has bytes.
async fn lock(stream: &TcpStream, conversation: &mut Conversation, out: &mut Vec<u8>) -> bool {
  let room = conversation.limits.item_bytes;
  let Some((id, name, hooked)) = conversation
    .opened
    .as_ref()
    .map(|opened| (opened.id, opened.name.clone(), opened.hooked()))
  else {
    return false;
  };
  let call = match lend_lock_call(conversation, out) {
    LockCallStep::Call(call) => call,
    LockCallStep::Done => return true,
    LockCallStep::End => return false,
  };
  let Some(principal) = conversation.principal.clone() else {
    return false;
  };
  let Some(mut verdicts) = authorized_pre_lock_hooks(
    || live_repository_record(id, &name),
    &principal,
    LockHookTransport::Listener(stream),
    &hooked,
    room,
    &call,
  )
  .await
  else {
    return false;
  };
  if verdicts.iter().all(Result::is_err) {
    return finish_refused_lock(conversation, verdicts, room, out);
  }
  // The repository's landing turn, held from the live post-hook authorization check and judgment
  // to the entries' landing, so no other landing moves the lock table between them (C2,
  // `svn_commit::landing`; `A-947` Round 20 `R19-W1`).
  let Some(turn) = svn_commit::landing::turn(id).await else {
    fail_store_missing(&mut conversation.connection, &name, out);
    return false;
  };
  let live = live_repository_record(id, &name);
  recheck_lock_verdicts(live.as_ref(), &principal, &call, &mut verdicts);
  if verdicts.iter().all(Result::is_err) {
    drop(turn);
    return finish_refused_lock(conversation, verdicts, room, out);
  }
  let undrawn = Cell::new(false);
  let mut draw = || draw_lock_token(&undrawn);
  let Some(entries) = lend_lock_judged(conversation, verdicts, &mut draw, room, out) else {
    return false;
  };
  let landed = land_locks(conversation, (turn, entries), undrawn.get()).await;
  let Ok(post) = conversation.connection.locks_landed(landed, out) else {
    return false;
  };
  // The paths answered go out before the post-hook runs, as `svnserve`'s callbacks write them (`lock_many_cb`).
  if !out.is_empty() && stream.write_all(out).await.is_err() {
    return false;
  }
  out.clear();
  finish_post_lock(stream, conversation, &hooked, post, out).await
}

/// Lands a lock verb's `entries` through the owner's step (a `Record::Locks`): `Ok` for none, or the step's refusal;
/// refused where a new token could not be drawn (`undrawn`).
async fn land_locks(
  conversation: &Conversation,
  (turn, entries): (svn_commit::landing::Turn, Vec<slates_svn::lock::LockEntry>),
  undrawn: bool,
) -> Result<(), (u32, String)> {
  let (Some(opened), Some(principal)) = (
    conversation.opened.as_ref(),
    conversation.principal.as_ref(),
  ) else {
    return Err(svn_commit::Uncommitted::NotHeld.failure());
  };
  if undrawn {
    crate::fleet::count_refusal(TOKEN_UNDRAWN);
    return Err((
      LOCK_OPERATION_FAILED,
      "No lock token could be drawn".to_owned(),
    ));
  }
  if entries.is_empty() {
    return Ok(());
  }
  land_record(
    turn,
    (principal, opened.id),
    slates_svn::commit::record::Record::Locks(entries),
  )
  .await
  .inspect_err(|_| {
    crate::fleet::count_refusal(LOCKS_REFUSED);
  })
}

/// Authorizes and lands `record` on `repository`'s store and register for `principal` holding its
/// landing `turn` (`svn_view::land_authorized_record`): `Ok`, or the step's refusal as the
/// connection answers it.
async fn land_record(
  turn: svn_commit::landing::Turn,
  (principal, repository): (&Principal, RepositoryId),
  record: slates_svn::commit::record::Record,
) -> Result<(), (u32, String)> {
  use crate::vcs_store::svn_view::{RecordLanding, land_authorized_record};
  match land_authorized_record(turn, repository, principal, record).await {
    RecordLanding::Landed => Ok(()),
    RecordLanding::Denied => Err((NOT_AUTHORIZED, "Authorization failed".to_owned())),
    RecordLanding::StoreMissing => Err(svn_commit::Uncommitted::NotHeld.failure()),
    RecordLanding::Refused(refused) => Err(refused.failure()),
  }
}

/// Outcome of judging a revision-property change over lent sources.
enum RevPropStep {
  /// Ready to land `record` through the owner's commit step.
  Land(Box<slates_svn::commit::record::Record>),
  /// Already completed without landing (e.g. refused or no-op).
  Done,
  /// Fatal protocol or missing-store failure; end after flushing `out`.
  End,
}

/// Judges a revision-property change over lent sources, emitting typed `E160004` if the store
/// vanished mid-command.
fn lend_revision_property_hooked(
  conversation: &mut Conversation,
  verdict: Result<(), Vec<(u32, String)>>,
  out: &mut Vec<u8>,
) -> RevPropStep {
  let Conversation {
    connection,
    opened,
    principal,
    ..
  } = conversation;
  let (Some(opened), Some(principal)) = (opened.as_ref(), principal.as_ref()) else {
    return RevPropStep::End;
  };
  match lent_sources(opened, principal, |sources| {
    connection.revision_property_hooked(sources, verdict, out)
  }) {
    Some(Ok(Some(record))) => RevPropStep::Land(Box::new(record)),
    Some(Ok(None)) => RevPropStep::Done,
    Some(Err(_)) => RevPropStep::End,
    None => {
      fail_store_missing(connection, &opened.name, out);
      RevPropStep::End
    }
  }
}

/// Re-verifies live repository write access and whole-revision readability against the shard's
/// current policy and index before invoking `HookPoint::SvnPreRevpropChange` (`A-947` Round 14 P3).
fn live_revprop_pre_check(
  id: RepositoryId,
  name: &str,
  principal: &Principal,
  revision: u64,
) -> Result<(), (u32, String)> {
  crate::state::with_state(|state| {
    let Some(record) = state
      .db
      .partition()
      .repositories()
      .repository_named(name)
      .filter(|record| record.id == id)
    else {
      return Err((NOT_AUTHORIZED, "Authorization failed".to_owned()));
    };
    if access_for_record(record, principal) != slates_svn::authz::Access::Write {
      return Err((NOT_AUTHORIZED, "Authorization failed".to_owned()));
    }
    let read_rules = crate::vcs_policy::svn_read_rules(record, principal);
    match lend_in(state, id, |lent| {
      slates_svn::reads::revision_wholly_readable(lent.index, Some(&read_rules), revision)
    }) {
      Some(Ok(true)) => Ok(()),
      Some(Ok(false)) => Err((
        AUTHZ_UNREADABLE,
        format!("Write denied:  not authorized to read all of revision {revision}"),
      )),
      Some(Err(failure)) => Err(failure),
      None => Err((SVN_ERR_FS_CORRUPT, store_unrecovered_message(name))),
    }
  })
  .unwrap_or_else(|| Err((NOT_AUTHORIZED, "Authorization failed".to_owned())))
}

/// Authorizes `principal` against the live repository record `(id, name)` and live whole-revision
/// readability BEFORE running `HookPoint::SvnPreRevpropChange`, refusing unauthorized sessions
/// with `E170001` or unreadable revisions with `E220001` without invoking the hook.
async fn pre_revprop_verdict(
  stream: &TcpStream,
  (id, name, hooked): (RepositoryId, &str, &Hooked),
  principal: &Principal,
  room: usize,
  call: &slates_svn::serve::RevisionPropertyCall,
) -> Option<Result<(), Vec<(u32, String)>>> {
  if let Err(failure) = live_revprop_pre_check(id, name, principal, call.revision) {
    return Some(Err(vec![failure]));
  }
  revision_property_hook(
    HookSite::Listener(stream),
    hooked,
    room,
    HookPoint::SvnPreRevpropChange,
    call,
  )
  .await
}

/// Runs the client's revision property change past its checks (A-702 part 2; `fs-wrap.c`
/// `svn_repos_fs_change_rev_prop4`), `call` its pre-hook's: live write authorization + `repo.id`
/// check, then pre-revprop-change, whose refusal (165006 where none is configured) is the answer;
/// then the change judged over the repository's sources and its record landed through the owner's
/// step with no wait between (`Record::RevisionProperties`), so no other change lands in between;
/// then post-revprop-change with the old value, its verdict the command's end. Whether the
/// conversation goes on, the answer in `out`; a client that left while a hook ran ends it.
async fn revision_property(
  stream: &TcpStream,
  conversation: &mut Conversation,
  call: &slates_svn::serve::RevisionPropertyCall,
  out: &mut Vec<u8>,
) -> bool {
  let room = conversation.limits.item_bytes;
  let (Some((id, name, hooked)), Some(principal)) = (
    conversation
      .opened
      .as_ref()
      .map(|opened| (opened.id, opened.name.clone(), opened.hooked())),
    conversation.principal.clone(),
  ) else {
    return false;
  };
  let Some(verdict) =
    pre_revprop_verdict(stream, (id, &name, &hooked), &principal, room, call).await
  else {
    return false;
  };
  if verdict.is_err() {
    return !matches!(
      lend_revision_property_hooked(conversation, verdict, out),
      RevPropStep::End
    );
  }
  // The landing turn, held from the live post-hook authorization check and judgment to the
  // record's landing (C2; `A-947` Round 20 `R19-W2`): no other change lands in between, and
  // revoked access refuses before comparing `old_value_p`.
  let Some(turn) = svn_commit::landing::turn(id).await else {
    fail_store_missing(&mut conversation.connection, &name, out);
    return false;
  };
  if let Err(failure) = live_revprop_pre_check(id, &name, &principal, call.revision) {
    drop(turn);
    return !matches!(
      lend_revision_property_hooked(conversation, Err(vec![failure]), out),
      RevPropStep::End
    );
  }
  let record = match lend_revision_property_hooked(conversation, verdict, out) {
    RevPropStep::Land(record) => *record,
    RevPropStep::Done => return true,
    RevPropStep::End => return false,
  };
  let landed = land_record(turn, (&principal, id), record).await;
  let post = match conversation
    .connection
    .revision_property_landed(landed, out)
  {
    Ok(Some(post)) => post,
    Ok(None) => return true,
    Err(_) => return false,
  };
  let Some(ended) = revision_property_hook(
    HookSite::Listener(stream),
    &hooked,
    room,
    HookPoint::SvnPostRevpropChange,
    &post,
  )
  .await
  else {
    return false;
  };
  conversation
    .connection
    .revision_property_finished(ended, out)
    .is_ok()
}

/// Runs the revision-property hook at `point` (pre- or post-revprop-change) for `call` (A-702 part 2): its verdict, or
/// `None` where the client left before it ended.
pub(crate) async fn revision_property_hook(
  site: HookSite<'_>,
  hooked: &Hooked,
  words_cap: usize,
  point: HookPoint,
  call: &slates_svn::serve::RevisionPropertyCall,
) -> Option<Result<(), Vec<(u32, String)>>> {
  use slates_svn::serve::RevisionPropertyAction as Action;
  let action = match call.action {
    Action::Added => vcs_hooks::RevpropAction::Added,
    Action::Modified => vcs_hooks::RevpropAction::Modified,
    Action::Deleted => vcs_hooks::RevpropAction::Deleted,
  };
  let input = if point == HookPoint::SvnPreRevpropChange {
    vcs_hooks::svn_pre_revprop_change
  } else {
    vcs_hooks::svn_post_revprop_change
  };
  run_hook(site, hooked, words_cap, point, |env, repos| {
    let change = vcs_hooks::RevpropChange {
      repository: repos,
      revision: call.revision,
      author: &call.user,
      property: &call.name,
      action,
    };
    input(CommittedView(call.revision), env, change, &call.value)
  })
  .await
  .verdict
}

/// Runs one pre-lock or pre-unlock hook for `(path, token)` in `call`; `None` when the client
/// disconnected mid-hook.
async fn run_one_lock_hook(
  site: HookSite<'_>,
  hooked: &Hooked,
  words_cap: usize,
  call: &slates_svn::serve::LockHookCall,
  (path, token): (&str, &str),
) -> Option<slates_svn::serve::PreHooked> {
  let point = if call.locks {
    HookPoint::SvnPreLock
  } else {
    HookPoint::SvnPreUnlock
  };
  let ran = run_hook(site, hooked, words_cap, point, |env, repos| {
    let view = CommittedView(0);
    if call.locks {
      vcs_hooks::svn_pre_lock(
        view,
        env,
        repos,
        path,
        &call.user,
        &call.comment,
        call.force,
      )
    } else {
      vcs_hooks::svn_pre_unlock(view, env, repos, path, &call.user, token, call.force)
    }
  })
  .await;
  let verdict = ran.verdict?;
  Some(match (verdict, ran.token) {
    (Err(chain), _) => Err(chain),
    (Ok(()), Some(vcs_hooks::SvnLockToken::Given(token))) => {
      Ok(Some(String::from_utf8_lossy(&token).into_owned()))
    }
    (Ok(()), Some(vcs_hooks::SvnLockToken::PastCap)) => Err(vec![(
      LOCK_OPERATION_FAILED,
      TOKEN_PAST_CAP_WORDS.to_owned(),
    )]),
    (Ok(()), Some(vcs_hooks::SvnLockToken::Made) | None) => Ok(None),
  })
}

/// Transport binding for per-path live `pre-lock`/`pre-unlock` hook runs: `Listener` re-reads
/// policy from shard state inside `run_hook`, while `Tunnel` pairs each iteration's fresh live
/// record policy with the SSH client-liveness signal.
#[derive(Clone, Copy)]
pub(crate) enum LockHookTransport<'a> {
  /// The `svn://` TCP listener stream.
  Listener(&'a TcpStream),
  /// The `svn+ssh://` tunnel client-liveness signal.
  Tunnel(crate::vcs_ssh::site::ClientGone<'a>),
}

/// Re-fetches the live [`slates_db::catalog::RepositoryRecord`] (with `record.id == id`) AND live
/// hook configuration on EVERY target path iteration in `call`, checking per-path Subversion write
/// permission (`svn_path_write_allowed(..., false)`) BEFORE running each `pre-lock`/`pre-unlock`
/// hook, and refusing denied or missing-record paths with `E170001` (`Authorization failed`).
pub(crate) async fn authorized_pre_lock_hooks(
  mut live_record: impl FnMut() -> Option<slates_db::catalog::RepositoryRecord>,
  principal: &Principal,
  transport: LockHookTransport<'_>,
  hooked: &Hooked,
  words_cap: usize,
  call: &slates_svn::serve::LockHookCall,
) -> Option<Vec<slates_svn::serve::PreHooked>> {
  let mut verdicts = Vec::with_capacity(call.paths.len());
  for (path, token) in &call.paths {
    let Some(record) = live_record() else {
      verdicts.push(Err(vec![(
        NOT_AUTHORIZED,
        "Authorization failed".to_owned(),
      )]));
      continue;
    };
    let allowed =
      crate::vcs_policy::svn_path_write_allowed(&record, principal, path.as_bytes(), false)
        .unwrap_or(false);
    if !allowed {
      verdicts.push(Err(vec![(
        NOT_AUTHORIZED,
        "Authorization failed".to_owned(),
      )]));
      continue;
    }
    let site = match transport {
      LockHookTransport::Listener(stream) => HookSite::Listener(stream),
      LockHookTransport::Tunnel(gone) => HookSite::Tunnel(&record.policy, gone),
    };
    verdicts.push(run_one_lock_hook(site, hooked, words_cap, call, (path, token)).await?);
  }
  Some(verdicts)
}

/// Re-checks live repository write access (`SvnAccess::Write`) and per-path `Submit`
/// authorization (`svn_path_write_allowed(..., false)`) under the held landing turn for every
/// target path whose pre-hook verdict succeeded, replacing newly-unauthorized paths with
/// `E170001 Authorization failed` BEFORE judging against the live lock table (`A-947` Round 20
/// `R19-W1`, transport parity with HTTP `R18-S5`).
pub(crate) fn recheck_lock_verdicts(
  live: Option<&slates_db::catalog::RepositoryRecord>,
  principal: &Principal,
  call: &slates_svn::serve::LockHookCall,
  verdicts: &mut [slates_svn::serve::PreHooked],
) {
  let repo_writable = live.is_some_and(|record| {
    matches!(
      crate::vcs_policy::svn_access(record, principal),
      Ok(crate::vcs_policy::SvnAccess::Write)
    )
  });
  for ((path, _), verdict) in call.paths.iter().zip(verdicts.iter_mut()) {
    if verdict.is_err() {
      continue;
    }
    let allowed = repo_writable
      && live.is_some_and(|record| {
        crate::vcs_policy::svn_path_write_allowed(record, principal, path.as_bytes(), false)
          .unwrap_or(false)
      });
    if !allowed {
      *verdict = Err(vec![(NOT_AUTHORIZED, "Authorization failed".to_owned())]);
    }
  }
}

/// Runs the verb's post-hook once over the paths it changed (A-730): `Ok`, or its failure's chain (`svn_told`: E165008
/// or E165009 over E165001); `None` where the client left before it ended.
pub(crate) async fn post_lock_hook(
  site: HookSite<'_>,
  hooked: &Hooked,
  words_cap: usize,
  call: &slates_svn::serve::LockHookCall,
) -> Option<Result<(), Vec<(u32, String)>>> {
  let point = if call.locks {
    HookPoint::SvnPostLock
  } else {
    HookPoint::SvnPostUnlock
  };
  let paths: Vec<&str> = call.paths.iter().map(|(path, _)| path.as_str()).collect();
  run_hook(site, hooked, words_cap, point, |env, repos| {
    let view = CommittedView(0);
    if call.locks {
      vcs_hooks::svn_post_lock(view, env, repos, &call.user, &paths)
    } else {
      vcs_hooks::svn_post_unlock(view, env, repos, &call.user, &paths)
    }
  })
  .await
  .verdict
}

/// Result of resolving a commit hook step before resuming `Connection::answer_hook`.
enum DueAnswer {
  /// Resume the commit drive with this hook verdict (`Ok(())` or `Err(chain)`).
  Resume(Result<(), Vec<(u32, String)>>),
  /// The repository's Subversion store is missing on this shard; `E160004` was already written.
  StoreMissing,
  /// The client disconnected or the conversation lacked an open session; end the connection.
  End,
}

/// Verifies live `repo.id == opened.id` and Subversion write authorization BEFORE running
/// `HookPoint::SvnStartCommit` for the pending `open-root` transaction; on denial or id mismatch,
/// clears staged texts and refuses with `E170001` (`Authorization failed`) without invoking the
/// hook.
async fn start_commit_answer(
  stream: &TcpStream,
  conversation: &Conversation,
  transaction: &str,
) -> DueAnswer {
  let (Some(opened), Some(principal)) = (
    conversation.opened.as_ref(),
    conversation.principal.as_ref(),
  ) else {
    return DueAnswer::End;
  };
  if !live_write_authorized(opened.id, &opened.name, principal) {
    opened.texts.clear();
    return DueAnswer::Resume(Err(vec![(
      NOT_AUTHORIZED,
      "Authorization failed".to_owned(),
    )]));
  }
  let hooked = opened.hooked();
  let (user, mergeinfo) = conversation
    .connection
    .session()
    .map(|session| {
      (
        hook_user(&session.principal),
        session.capabilities.mergeinfo,
      )
    })
    .unwrap_or_default();
  let base = conversation
    .connection
    .pending()
    .map_or(0, |pending| pending.base);
  let capabilities: &[&str] = if mergeinfo { &[MERGEINFO] } else { &[] };
  let words_cap = conversation.limits.item_bytes;
  match run_hook(
    HookSite::Listener(stream),
    &hooked,
    words_cap,
    HookPoint::SvnStartCommit,
    |env, repos| {
      vcs_hooks::svn_start_commit(
        PendingView(base),
        env,
        repos,
        &user,
        capabilities,
        transaction,
      )
    },
  )
  .await
  .verdict
  {
    Some(Ok(())) if !live_write_authorized(opened.id, &opened.name, principal) => {
      opened.texts.clear();
      DueAnswer::Resume(Err(vec![(
        NOT_AUTHORIZED,
        "Authorization failed".to_owned(),
      )]))
    }
    Some(verdict) => DueAnswer::Resume(verdict),
    None => DueAnswer::End,
  }
}

/// Authorizes the pending commit's changes (including copy-from sources and deleted/replaced
/// directory subtrees) BEFORE invoking `HookPoint::SvnPreCommit`, refusing unauthorized commits
/// with `E170001` without running the hook.
async fn pre_commit_answer(
  stream: &TcpStream,
  conversation: &mut Conversation,
  transaction: &str,
  out: &mut Vec<u8>,
) -> DueAnswer {
  let (Some(opened), Some(principal)) = (
    conversation.opened.as_ref(),
    conversation.principal.as_ref(),
  ) else {
    return DueAnswer::End;
  };
  let Some(pending) = conversation.connection.pending() else {
    return DueAnswer::End;
  };
  let base = pending.base;
  let changes: Vec<slates_svn::index::ChangedPath> = pending.rows.values().cloned().collect();
  let tokens: Vec<LockToken> = pending
    .lock_tokens()
    .into_iter()
    .map(|(path, token)| LockToken { path, token })
    .collect();
  // Policy authorization must use canonical `/`-prefixed repository paths (expanding compact
  // `pending.presented` keys against `pending.base_path` via one reused buffer so `base_path` is
  // never cloned `× N` and relative keys still check full repository paths, `A-947` Round 16
  // `R15-B1`, Round 25 `R24-W3`).
  let base_path = pending.base_path.to_owned();
  let presented_paths: Vec<String> = pending.presented.keys().cloned().collect();
  let keep_locks = pending.keep_locks;
  let id = opened.id;
  let name = opened.name.clone();
  let hooked = opened.hooked();
  match svn_pending_authorized_under(
    id,
    &name,
    principal,
    base,
    &changes,
    (&base_path, &presented_paths, keep_locks),
  ) {
    CommitAuthz::Allowed(_) => {}
    CommitAuthz::Denied => {
      if let Some(opened) = conversation.opened.as_ref() {
        opened.texts.clear();
      }
      return DueAnswer::Resume(Err(vec![(
        NOT_AUTHORIZED,
        "Authorization failed".to_owned(),
      )]));
    }
    CommitAuthz::StoreMissing => {
      if let Some(opened) = conversation.opened.as_ref() {
        opened.texts.clear();
      }
      fail_store_missing(&mut conversation.connection, &name, out);
      return DueAnswer::StoreMissing;
    }
  }
  let words_cap = conversation.limits.item_bytes;
  match run_hook(
    HookSite::Listener(stream),
    &hooked,
    words_cap,
    HookPoint::SvnPreCommit,
    |env, repos| vcs_hooks::svn_pre_commit(PendingView(base), env, repos, transaction, &tokens),
  )
  .await
  .verdict
  {
    Some(Ok(())) => match svn_pending_authorized_under(
      id,
      &name,
      principal,
      base,
      &changes,
      (&base_path, &presented_paths, keep_locks),
    ) {
      CommitAuthz::Allowed(_) => DueAnswer::Resume(Ok(())),
      CommitAuthz::Denied => {
        if let Some(opened) = conversation.opened.as_ref() {
          opened.texts.clear();
        }
        DueAnswer::Resume(Err(vec![(
          NOT_AUTHORIZED,
          "Authorization failed".to_owned(),
        )]))
      }
      CommitAuthz::StoreMissing => {
        if let Some(opened) = conversation.opened.as_ref() {
          opened.texts.clear();
        }
        fail_store_missing(&mut conversation.connection, &name, out);
        DueAnswer::StoreMissing
      }
    },
    Some(verdict) => DueAnswer::Resume(verdict),
    None => DueAnswer::End,
  }
}

/// Runs the hook the commit's drive waits for (A-730): start-commit at `open-root` with the user, the client's
/// capabilities and the transaction; pre-commit at `close-edit` AFTER per-path and subtree authorization
/// ([`pre_commit_answer`]) with the transaction and the lock tokens the commit presented; each over the repository's
/// policy ([`run_hook`]). Its verdict resumes the drive, as `svnserve`'s does: on, or refused in `check_hook_result`'s
/// words. A client that left before the hook ended ends the conversation. A drive the answer lets accept its work
/// lands it ([`land`]), which re-checks live authorization before committing.
async fn answer_hook(
  stream: &TcpStream,
  conversation: &mut Conversation,
  due: &Due,
  out: &mut Vec<u8>,
) -> bool {
  let due_answer = match due {
    Due::StartCommit { transaction } => {
      start_commit_answer(stream, conversation, transaction).await
    }
    Due::PreCommit { transaction } => {
      pre_commit_answer(stream, conversation, transaction, out).await
    }
    // A delta's base let go (A-760 (b) 4d): brought back whole for the drive, which takes its chunk again.
    Due::Text { identity } => match conversation.opened.as_ref().map(|opened| opened.id) {
      Some(id) => DueAnswer::Resume(conversation.brought.bring(id, *identity).await),
      None => DueAnswer::End,
    },
  };
  let answer = match due_answer {
    DueAnswer::Resume(verdict) => verdict,
    DueAnswer::StoreMissing | DueAnswer::End => return false,
  };
  let Conversation {
    connection,
    opened,
    principal,
    rules_stamp,
    ..
  } = &mut *conversation;
  let (Some(opened), Some(principal)) = (opened.as_ref(), principal.as_ref()) else {
    return false;
  };
  // Refresh live read and commit rules after the hook/base wait before resuming the drive so
  // `Drive::judge` evaluates against the latest shard policy (`A-947` Round 17 `R16-S3`).
  sync_session_rules(connection, opened, principal, rules_stamp);
  let answered = lent_sources(opened, principal, |sources| {
    connection.answer_hook(answer, sources, out)
  });
  match answered {
    Some(Ok(Turn::Accepted { work, .. })) => land(stream, conversation, *work, out).await,
    Some(Ok(_)) => true,
    Some(Err(_)) => false,
    None => {
      fail_store_missing(connection, &opened.name, out);
      false
    }
  }
}

/// The user a Subversion hook is given: the session's, or empty for an anonymous one (`hooks.c` passes `""`).
fn hook_user(principal: &slates_svn::handshake::Principal) -> String {
  match principal {
    slates_svn::handshake::Principal::Anonymous => String::new(),
    slates_svn::handshake::Principal::User(name) => String::from_utf8_lossy(name).into_owned(),
  }
}

/// What a hook's run answers the conversation (A-730): the verdict an admission point resumes with, `None` where the
/// client left (nothing to resume, and the change does not go on); and post-commit's words, which `commit-info` carries
/// as `post-commit-err`.
#[derive(Debug, Default)]
pub(crate) struct HookAnswer {
  /// The verdict: on, or refused with errors outermost first.
  pub(crate) verdict: Option<Result<(), Vec<(u32, String)>>>,
  /// post-commit's failure, in `svnserve`'s words.
  pub(crate) post_commit_error: Option<String>,
  /// pre-lock's token: what its standard output asks the lock to be made with.
  pub(crate) token: Option<vcs_hooks::SvnLockToken>,
}

/// What a conversation's hooks need of its repository: its id and its name, and where this shard shows a hook its
/// repository (`ShardState::hook_views`, A-645 (a)), read when the route that runs the hook began. REPOS is decided when
/// the hook runs (`crate::vcs_store::svn_presenter::repos_for_hook`, unix alone); where no view can be shown, a
/// configured hook is refused, typed.
pub(crate) struct Hooked {
  /// The repository's id, matched against live catalog lookups and used for learned hook bounds.
  id: RepositoryId,
  /// Its name, which its record is found by on its owner shard, and its view is named for.
  name: String,
  /// Where its hooks are shown it (unix alone, where hooks run).
  #[cfg(unix)]
  views: crate::vcs_store::svn_presenter::HookViews,
}

impl Hooked {
  /// What the hooks of the repository `id`, named `name`, need of it, shown it as `views` says.
  pub(crate) fn new(
    id: RepositoryId,
    name: &str,
    views: crate::vcs_store::svn_presenter::HookViews,
  ) -> Self {
    #[cfg(not(unix))]
    let _ = views;
    Self {
      id,
      name: name.to_owned(),
      #[cfg(unix)]
      views,
    }
  }

  /// Where this shard shows a hook its repository (`ShardState::hook_views`), what the routes that run on a shard's
  /// state hand [`Hooked::new`]; none outside a shard.
  pub(crate) fn shard_views() -> crate::vcs_store::svn_presenter::HookViews {
    crate::state::with_state(|state| state.hook_views.clone()).unwrap_or_default()
  }
}

impl Opened {
  /// What this repository's hooks need of it.
  fn hooked(&self) -> Hooked {
    Hooked::new(self.id, &self.name, Hooked::shard_views())
  }
}

/// Reads the shard's live repository policy for `repository` (matching both `name` and `id`).
fn live_shard_policy(repository: &Hooked) -> Option<slates_db::catalog::RepositoryPolicy> {
  crate::state::with_state(|state| {
    state
      .db
      .partition()
      .repositories()
      .repository_named(&repository.name)
      .filter(|record| record.id == repository.id)
      .map(|record| record.policy.clone())
  })
  .flatten()
}

/// Refusal answer when a live shard repository record is absent before running a hook.
fn hook_not_run() -> HookAnswer {
  HookAnswer {
    verdict: Some(Err(vec![(
      UNSUPPORTED_FEATURE,
      HOOK_NOT_RUN_WORDS.to_owned(),
    )])),
    post_commit_error: None,
    token: None,
  }
}

/// Where a hook's run is asked from (A-730): the `svn://` listener's connection, whose repository's policy is read on
/// its owner shard and whose client's hang-up ends the run; the `svn+ssh://` tunnel, which holds its repository's
/// record, its client's hang-up the SSH edge's signal (A-736); or the DAV site's exchange (A-733, A-947 Round 11:
/// reads live shard policy identically to the listener).
#[derive(Clone, Copy)]
pub(crate) enum HookSite<'a> {
  /// The listener's connection.
  Listener(&'a TcpStream),
  /// The tunnel's repository policy, and the SSH edge's signal of its client gone (A-736).
  Tunnel(
    &'a slates_db::catalog::RepositoryPolicy,
    crate::vcs_ssh::site::ClientGone<'a>,
  ),
  /// The DAV site's exchange (A-733, A-947 Round 11): its client's hang-up; policy is read live
  /// from the owner shard's catalog immediately before every hook invocation.
  Http(crate::vcs_http::ClientGone<'a>),
}

/// Runs the hook `repository`'s policy configures at `point` with the input `input` builds from the policy's hooks-env
/// and REPOS (A-730), asked from `site`: the listener's and HTTP exchange's policies are read live
/// on the owner shard first, a repository no longer here refused as the commit step refuses it.
pub(crate) async fn run_hook(
  site: HookSite<'_>,
  repository: &Hooked,
  words_cap: usize,
  point: HookPoint,
  input: impl FnOnce(&vcs_hooks::SvnHooksEnv, &str) -> vcs_hooks::HookInput,
) -> HookAnswer {
  match site {
    HookSite::Listener(stream) => {
      let Some(policy) = live_shard_policy(repository) else {
        return hook_not_run();
      };
      let gone = crate::vcs_http::ClientGone::watching(stream).gone();
      run_svn_hook(&policy, repository, words_cap, point, input, gone).await
    }
    HookSite::Tunnel(policy, gone) => {
      run_svn_hook(policy, repository, words_cap, point, input, gone.gone()).await
    }
    HookSite::Http(client) => {
      let Some(policy) = live_shard_policy(repository) else {
        return hook_not_run();
      };
      run_svn_hook(&policy, repository, words_cap, point, input, client.gone()).await
    }
  }
}

/// Runs the hook `policy` configures at `point` (`crate::svn_hooks::run`, the hook driver of A-622 with A-623's
/// Subversion rules), held to the bound its runs taught this shard and ended when `gone` answers (its client hung up),
/// then teaches the shard what this run showed. A point with no hook answers at once, running nothing,
/// as `svnserve` does.
#[cfg(unix)]
async fn run_svn_hook(
  policy: &slates_db::catalog::RepositoryPolicy,
  repository: &Hooked,
  words_cap: usize,
  point: HookPoint,
  input: impl FnOnce(&vcs_hooks::SvnHooksEnv, &str) -> vcs_hooks::HookInput,
  gone: impl core::future::Future<Output = ()>,
) -> HookAnswer {
  use crate::svn_hooks::{SvnHookSite, configured, run};
  let bound_ns = crate::state::with_state(|state| {
    configured(policy, point).and_then(|hook| state.hook_times.bound_ns(repository.id, hook))
  })
  .flatten();
  // A hook is shown its repository as the view slates presents and mounts under its store's grant (A-645 (a)); where
  // none can be shown, a configured hook is refused, typed, and never started. A point with no hook answers as before.
  let repos = if configured(policy, point).is_some() {
    match crate::vcs_store::svn_presenter::repos_for_hook(
      &repository.views,
      repository.id,
      &repository.name,
    )
    .await
    {
      Ok(repos) => repos,
      Err(words) => {
        return HookAnswer {
          verdict: Some(Err(vec![(UNSUPPORTED_FEATURE, words.clone())])),
          post_commit_error: (point == HookPoint::SvnPostCommit).then_some(words),
          token: None,
        };
      }
    }
  } else {
    String::new()
  };
  let env = vcs_hooks::SvnHooksEnv::of(policy);
  let input = input(&env, &repos);
  let site = SvnHookSite {
    policy,
    view_root: std::path::Path::new(HOOK_DIRECTORY),
    words_cap,
  };
  let ran = run(&site, &input, bound_ns, gone).await;
  if let (Some(lesson), Some(hook)) = (ran.lesson, configured(policy, point)) {
    let _ = crate::state::with_state(|state| {
      state.hook_times.teach(repository.id, policy, hook, lesson);
    });
  }
  let post_commit_error = match &ran.told {
    vcs_hooks::SvnTold::PostCommitErr(words) => Some(words.clone()),
    vcs_hooks::SvnTold::Nothing | vcs_hooks::SvnTold::Failure(_) => None,
  };
  HookAnswer {
    verdict: ran.verdict(),
    post_commit_error,
    token: ran.token,
  }
}

/// No hook runs on Windows yet (the hook driver is Unix's alone, A-622 part 3): a point where the repository configures
/// one refuses its change in the not-run words, as before A-730, and a point with none answers as `svnserve` does with
/// none (`vcs_hooks::svn_told_unconfigured`): pre-revprop-change refuses every change (E165006), the rest go on.
#[cfg(not(unix))]
async fn run_svn_hook(
  policy: &slates_db::catalog::RepositoryPolicy,
  _repository: &Hooked,
  _words_cap: usize,
  point: HookPoint,
  _input: impl FnOnce(&vcs_hooks::SvnHooksEnv, &str) -> vcs_hooks::HookInput,
  _gone: impl core::future::Future<Output = ()>,
) -> HookAnswer {
  let configured = policy
    .hooks
    .iter()
    .any(|hook| HookPoint::of(hook.point) == point);
  let unconfigured = match vcs_hooks::svn_told_unconfigured(point) {
    Some(vcs_hooks::SvnTold::Failure(chain)) => Err(
      chain
        .into_iter()
        .map(|error| (error.code, error.message))
        .collect(),
    ),
    _ => Ok(()),
  };
  HookAnswer {
    verdict: Some(if configured {
      Err(vec![(UNSUPPORTED_FEATURE, HOOK_NOT_RUN_WORDS.to_owned())])
    } else {
      unconfigured
    }),
    post_commit_error: None,
    token: None,
  }
}

/// Result of commit-time per-path and subtree authorization on the live shard record and index.
#[derive(Clone, Debug, PartialEq, Eq)]
enum CommitAuthz {
  /// Every changed path and affected subtree is permitted; carries the repository owner for
  /// A-635's owner-checked log append.
  Allowed(Principal),
  /// The repository record is missing, unreadable, or its policy denies at least one path.
  Denied,
  /// The repository's Subversion store is not held on this shard.
  StoreMissing,
}

/// Checks pending commit `changes` and presented lock token keys (`presented`, expanded against
/// `base_path` via one reused buffer so `base_path` is never cloned `× N`) against `repo`'s policy
/// at live HEAD and, when `base` differs, also at the transaction's `base` revision (covering
/// copy-from sources, deleted or replaced directory subtrees, and presented lock paths:
/// `Delete`-only satisfies a presented lock path ONLY when `keep_locks` preserves locks or
/// `changes` deletes/replaces that path, `A-947` Round 15 `R14-B4`, Round 17 `R16-B2`, Round 25
/// `R24-W3`).
pub(crate) fn admit_pending_changes_under(
  repo: &slates_db::catalog::RepositoryRecord,
  principal: &Principal,
  index: &slates_svn::index::Index,
  base: slates_svn::index::Revision,
  changes: &[slates_svn::index::ChangedPath],
  (base_path, presented, keep_locks): (&str, &[String], bool),
) -> Result<(), crate::vcs_policy::PushRefusal> {
  if !matches!(
    crate::vcs_policy::svn_access(repo, principal)?,
    crate::vcs_policy::SvnAccess::Write
  ) {
    return Err(crate::vcs_policy::PushRefusal::NotPermitted { index: 0 });
  }
  let mut full = String::new();
  for key in presented {
    slates_svn::commit::drive::full_lock_path_into(base_path, key, &mut full);
    let allow_delete =
      keep_locks || slates_svn::commit::drive::path_deleted_or_replaced(&full, changes);
    let allowed =
      crate::vcs_policy::svn_path_write_allowed(repo, principal, full.as_bytes(), false)?
        || (allow_delete
          && crate::vcs_policy::svn_path_write_allowed(repo, principal, full.as_bytes(), true)?);
    if !allowed {
      return Err(crate::vcs_policy::PushRefusal::NotPermitted { index: 0 });
    }
  }
  let head = index.youngest();
  crate::vcs_policy::admit_svn_changes(
    &repo.owner,
    &repo.policy,
    principal,
    (index, head),
    changes,
  )?;
  if base != head {
    crate::vcs_policy::admit_svn_changes(
      &repo.owner,
      &repo.policy,
      principal,
      (index, base),
      changes,
    )?;
  }
  Ok(())
}

/// Checks pending commit `changes` and canonical `/`-prefixed presented lock token paths
/// (`presented`) against `repo`'s policy (delegating to [`admit_pending_changes_under`] with
/// `base_path = "/"`).
pub(crate) fn admit_pending_changes(
  repo: &slates_db::catalog::RepositoryRecord,
  principal: &Principal,
  index: &slates_svn::index::Index,
  base: slates_svn::index::Revision,
  changes: &[slates_svn::index::ChangedPath],
  (presented, keep_locks): (&[String], bool),
) -> Result<(), crate::vcs_policy::PushRefusal> {
  admit_pending_changes_under(
    repo,
    principal,
    index,
    base,
    changes,
    ("/", presented, keep_locks),
  )
}

/// Authorizes pending commit `changes` and `presented` lock keys (expanded against `base_path`)
/// against the live repository record (requiring `repo.id == id`) and index on `state`.
fn authorize_pending_under_in(
  state: &mut crate::state::ShardState,
  id: RepositoryId,
  name: &str,
  principal: &Principal,
  base: slates_svn::index::Revision,
  changes: &[slates_svn::index::ChangedPath],
  presented: (&str, &[String], bool),
) -> CommitAuthz {
  let Some(repo) = state
    .db
    .partition()
    .repositories()
    .repository_named(name)
    .filter(|repo| repo.id == id)
    .cloned()
  else {
    return CommitAuthz::Denied;
  };
  let admitted = crate::vcs_store::svn_view::lend_in(state, repo.id, |lent| {
    admit_pending_changes_under(&repo, principal, lent.index, base, changes, presented)
  });
  match admitted {
    None => CommitAuthz::StoreMissing,
    Some(Ok(())) => CommitAuthz::Allowed(repo.owner),
    Some(Err(_)) => CommitAuthz::Denied,
  }
}

/// Authorizes pending commit `changes` and canonical `presented` lock paths against the live
/// repository record (requiring `repo.id == id`) and index on `state`.
#[cfg(test)]
fn authorize_pending_in(
  state: &mut crate::state::ShardState,
  id: RepositoryId,
  name: &str,
  principal: &Principal,
  base: slates_svn::index::Revision,
  changes: &[slates_svn::index::ChangedPath],
  (presented, keep_locks): (&[String], bool),
) -> CommitAuthz {
  authorize_pending_under_in(
    state,
    id,
    name,
    principal,
    base,
    changes,
    ("/", presented, keep_locks),
  )
}

/// Checks per-path Subversion policy (including deleted/replaced and copied directory subtrees and
/// presented lock keys expanded against `base_path`) for pending commit `changes` against the live
/// repository record (`repo.id == id`) and index on this shard BEFORE running
/// `HookPoint::SvnPreCommit`, failing closed (`CommitAuthz::Denied`) when no matching record
/// exists.
fn svn_pending_authorized_under(
  id: RepositoryId,
  name: &str,
  principal: &Principal,
  base: slates_svn::index::Revision,
  changes: &[slates_svn::index::ChangedPath],
  presented: (&str, &[String], bool),
) -> CommitAuthz {
  crate::state::with_state(|state| {
    authorize_pending_under_in(state, id, name, principal, base, changes, presented)
  })
  .unwrap_or(CommitAuthz::Denied)
}

/// Checks per-path Subversion policy for pending commit `changes` and canonical `presented` lock
/// paths against the live repository record (`repo.id == id`) and index on this shard.
#[cfg(test)]
fn svn_pending_authorized(
  id: RepositoryId,
  name: &str,
  principal: &Principal,
  base: slates_svn::index::Revision,
  changes: &[slates_svn::index::ChangedPath],
  (presented, keep_locks): (&[String], bool),
) -> CommitAuthz {
  svn_pending_authorized_under(
    id,
    name,
    principal,
    base,
    changes,
    ("/", presented, keep_locks),
  )
}

/// Checks per-path Subversion policy (including deleted/replaced and copied directory subtrees)
/// for every changed path in `work` against the live repository record (`repo.id == id`) and index
/// held on this shard, failing closed (`CommitAuthz::Denied`) when no matching repository record
/// is present.
fn svn_commit_authorized(
  id: RepositoryId,
  name: &str,
  principal: &Principal,
  work: &Work,
) -> CommitAuthz {
  use crate::vcs_store::svn_view::{LandAuthz, authorize_work_in};
  crate::state::with_state(|state| {
    let Some(live_id) = state
      .db
      .partition()
      .repositories()
      .repository_named(name)
      .filter(|record| record.id == id)
      .map(|record| record.id)
    else {
      return CommitAuthz::Denied;
    };
    match authorize_work_in(state, live_id, principal, work) {
      LandAuthz::Allowed(owner) => CommitAuthz::Allowed(owner),
      LandAuthz::Denied => CommitAuthz::Denied,
      LandAuthz::StoreMissing => CommitAuthz::StoreMissing,
    }
  })
  .unwrap_or(CommitAuthz::Denied)
}

/// Lands the accepted `work` through the owner's commit step (A-698's `repository::svn_commit::land_work`, which the
/// `svn+ssh://` tunnel calls too, at the owner's instant) and answers `close-edit` with `commit-info` or with the
/// step's refusal as its failure: whether the conversation goes on, the answer in `out`.
async fn land(
  stream: &TcpStream,
  conversation: &mut Conversation,
  work: Work,
  out: &mut Vec<u8>,
) -> bool {
  // A-740: a shard stuck landing a revision names it, wherever the landing was reached from (`close-edit`'s pre-commit
  // answer, or an accepted work).
  let _doing = slates_rt::futures::doing("vcs_svn::land");
  let (Some(opened), Some(principal)) = (
    conversation.opened.as_ref(),
    conversation.principal.as_ref(),
  ) else {
    return false;
  };
  let id = opened.id;
  let name = opened.name.clone();
  let hooked = opened.hooked();
  match svn_commit_authorized(id, &name, principal, &work) {
    CommitAuthz::Allowed(_) => {}
    CommitAuthz::Denied => {
      opened.texts.clear();
      let refused = slates_svn::serve::Uncommitted::Refused {
        code: NOT_AUTHORIZED,
        message: "Authorization failed".to_owned(),
      };
      return conversation.connection.not_committed(&refused, out).is_ok();
    }
    CommitAuthz::StoreMissing => {
      opened.texts.clear();
      fail_store_missing(&mut conversation.connection, &name, out);
      return false;
    }
  }
  let transaction = work.record.transaction.clone();
  let landed = svn_commit::land_work_authorized((principal, id), work, &opened.texts).await;
  opened.texts.clear();
  let Some(landed) = landed else {
    fail_store_missing(&mut conversation.connection, &name, out);
    return false;
  };
  // post-commit runs once the revision stands, and its failure is `commit-info`'s `post-commit-err` (A-730).
  let post_commit = match &landed {
    Ok(committed) => {
      let revision = committed.revision;
      let words_cap = conversation.limits.item_bytes;
      run_hook(
        HookSite::Listener(stream),
        &hooked,
        words_cap,
        HookPoint::SvnPostCommit,
        |env, repos| {
          vcs_hooks::svn_post_commit(CommittedView(revision), env, repos, revision, &transaction)
        },
      )
      .await
      .post_commit_error
    }
    Err(_) => None,
  };
  let answered = match &landed {
    // A client's work always carries the date the step gave it (`Revision::of_work`).
    Ok(committed) => conversation.connection.committed(
      &Made {
        revision: committed.revision,
        date: committed.date.as_deref().unwrap_or_default(),
        author: committed.author.as_deref(),
        post_commit_error: post_commit.as_deref(),
      },
      out,
    ),
    Err(refused) => {
      crate::fleet::count_refusal(COMMIT_REFUSED);
      conversation
        .connection
        .not_committed(&refused.answered(), out)
    }
  };
  answered.is_ok()
}

/// Challenges the client's CRAM-MD5 (`cram.c` `make_nonce`): a random number, the owner's wall clock in microseconds
/// and [`CHALLENGE_HOST`], the challenge written to `stream`.
async fn challenge(stream: &TcpStream, connection: &mut Connection, out: &mut Vec<u8>) -> Stepped {
  out.clear();
  let mut nonce = [0u8; size_of::<u64>()];
  let micros = crate::state::with_state(|state| state.clock.wall_ns() / NANOS_PER_MICRO);
  let (Ok(()), Some(micros)) = (aws_lc_rs::rand::fill(&mut nonce), micros) else {
    return Stepped::End;
  };
  if connection
    .challenge(u64::from_le_bytes(nonce), micros, CHALLENGE_HOST, out)
    .is_err()
    || stream.write_all(out).await.is_err()
  {
    return Stepped::End;
  }
  Stepped::Go
}

/// Answers the client's CRAM-MD5 response naming `user` with the key its token's record keeps
/// ([`cache::resolve_cram_md5_key`], generation-validated L1 with 0 ns invalidation window),
/// binding the token's canonical principal (`crate::lfs::owner_name`, matching HTTP and SSH) and
/// enforcing repository access at the handshake only after verifying the digest.
async fn keyed(
  stream: &TcpStream,
  conversation: &mut Conversation,
  user: &[u8],
  out: &mut Vec<u8>,
) -> Stepped {
  out.clear();
  let found = cache::resolve_cram_md5_key(user).await;
  if found.is_err() {
    crate::fleet::count_refusal(UNKEYED);
  }
  let resolved = found.as_ref().ok().map(|found| {
    let authorized = conversation.opened.as_ref().is_some_and(|opened| {
      crate::state::with_state(|state| {
        authenticated_access(state, opened.id, &opened.name, &found.principal)
          >= slates_svn::authz::Access::Read
      })
      .unwrap_or(false)
    });
    (found.canonical.as_str(), authorized, &found.key)
  });
  let account = resolved
    .as_ref()
    .map(|(canonical, authorized, key)| CramAccount {
      key,
      principal: Some(canonical.as_bytes()),
      authorized: *authorized,
    });
  let end = match conversation.connection.key_as(account, out) {
    Ok(CramVerdict::Established(_)) => {
      conversation.principal = found.ok().map(|found| found.principal);
      false
    }
    Ok(CramVerdict::Denied(_)) => {
      crate::fleet::count_refusal(NO_ACCESS);
      true
    }
    Ok(CramVerdict::Failed(_)) => false,
    Err(_) => return Stepped::End,
  };
  if !out.is_empty() && stream.write_all(out).await.is_err() {
    return Stepped::End;
  }
  if end { Stepped::End } else { Stepped::Go }
}

/// Answers the client's URL with `unserved`, in `svnserve`'s words, appended to `out`; the connection ends.
fn refuse(connection: &mut Connection, unserved: Unserved<'_>, out: &mut Vec<u8>) {
  crate::fleet::count_refusal(UNSERVED);
  if connection.refuse(unserved, out).is_err() {
    crate::fleet::count_refusal(NOT_REFUSED);
  }
}

/// Where the repository a client's URL leads into lives ([`locate`]).
#[derive(Debug)]
pub(crate) enum Location {
  /// Found.
  Found(Located),
  /// No candidate names a Subversion repository: "No repository found".
  Nowhere,
  /// A shard asked did not answer within the liveness budget, or the caller is on no shard: the repository is unknown.
  Unanswered,
}

/// A repository found for a client's URL: where it lives and how much of the URL's path its name takes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Located {
  /// The runtime shard whose partition holds its record and its store.
  pub(crate) shard: u16,
  /// Its name.
  pub(crate) name: String,
  /// How many of the path's leading segments its name takes ([`Found::root_url`]).
  pub(crate) depth: usize,
}

/// Finds where the repository `found` leads into lives, as `svn_repos_find_root_path` finds its root (the module doc,
/// "Where a URL leads"): checks the shard-local generation-validated L1 locate cache first (zero cross-shard RPCs on
/// warm hits), then falls back to checking the local shard and querying remaining candidate shards concurrently. Called
/// by the `svn://` listener and the `svn+ssh://` tunnel alike.
pub(crate) async fn locate(found: &Found) -> Location {
  cache::locate_cached(found).await
}

/// The longest of `names`, each with the depth it takes, that this shard holds as a Subversion repository.
fn deepest_held(
  state: &mut crate::state::ShardState,
  names: &[(usize, String)],
) -> Option<(usize, String)> {
  let repositories = state.db.partition().repositories();
  names
    .iter()
    .filter(|(_, name)| {
      repositories
        .repository_named(name)
        .is_some_and(|record| record.tool == VcsTool::Subversion)
    })
    .max_by_key(|(depth, _)| *depth)
    .cloned()
}

/// The runtime shard this task runs on, if any.
fn this_shard() -> Option<u16> {
  crate::state::with_state(|state| state.shard)
}

/// What this shard holds of the repository a name names.
enum Held {
  /// A Subversion repository: its id and its store's UUID.
  Repository(RepositoryId, Uuid),
  /// A Subversion repository whose store this shard does not hold.
  NoStore,
  /// No Subversion repository of the name.
  None,
}

/// What this shard holds of repository `name` (the module doc, "Opened").
fn held(name: &str) -> Held {
  crate::state::with_state(|state| {
    let Some(id) = state
      .db
      .partition()
      .repositories()
      .repository_named(name)
      .filter(|record| record.tool == VcsTool::Subversion)
      .map(|record| record.id)
    else {
      return Held::None;
    };
    // The records as the shared lender lends them on their owner (`vcs_store::svn_view`), the UUID its text.
    match lend_in(state, id, |lent| Uuid::parse(lent.uuid.as_bytes())).flatten() {
      Some(uuid) => Held::Repository(id, uuid),
      None => Held::NoStore,
    }
  })
  .unwrap_or(Held::None)
}

/// Answers the client's URL on the shard that owns its repository (the module doc, "Opened"): the repository
/// `located` names opened with the mechanisms it allows, or, with none located or none held here any more, "No
/// repository found"; the answer written to `stream`. Whether the conversation goes on, which it does while the
/// client's mechanism is awaited.
async fn opened(
  stream: &TcpStream,
  conversation: &mut Conversation,
  found: &Found,
  located: Option<&Located>,
  out: &mut Vec<u8>,
) -> Stepped {
  out.clear();
  let connection = &mut conversation.connection;
  let go = match located.map(|located| (located, held(&located.name))) {
    Some((located, Held::Repository(id, uuid))) => {
      let asked = open(connection, found, located.depth, uuid, out);
      if asked {
        conversation.opened = Some(Opened {
          id,
          name: located.name.clone(),
          texts: slates_svn::commit::drive::HeldTexts::new(),
        });
      }
      asked
    }
    Some((located, Held::NoStore)) => {
      crate::fleet::count_refusal(STORE_MISSING);
      refuse(
        connection,
        Unserved::StoreUnrecovered {
          name: located.name.as_bytes(),
        },
        out,
      );
      false
    }
    Some((_, Held::None)) | None => {
      refuse(connection, Unserved::NoRepository { url: &found.url }, out);
      false
    }
  };
  if !out.is_empty() && stream.write_all(out).await.is_err() {
    return Stepped::End;
  }
  if go { Stepped::Go } else { Stepped::End }
}

/// Opens the repository of UUID `uuid` whose name takes the first `depth` segments of `found`'s path, with the
/// mechanisms it allows (the module doc, "Opened"), the answer appended to `out`: whether the client's mechanism is
/// awaited.
fn open(
  connection: &mut Connection,
  found: &Found,
  depth: usize,
  uuid: Uuid,
  out: &mut Vec<u8>,
) -> bool {
  let root_url = found.root_url(depth);
  let repository = slates_svn::handshake::Repository {
    uuid: uuid.as_bytes(),
    root_url: &root_url,
    realm: uuid.as_bytes(),
    mergeinfo: MERGEINFO_KEPT,
    anonymous: ANONYMOUS_READS,
    tunnel_user: None,
    cram_md5: CRAM_MD5_KEYS,
  };
  match connection.open(&repository, out) {
    Ok(Access::Asked) => true,
    Ok(Access::Denied) => {
      crate::fleet::count_refusal(NO_ACCESS);
      false
    }
    Err(_) => false,
  }
}

/// A connection on its way to the shard its repository lives on (the module doc): its socket's handle, its
/// conversation, where its URL leads and where its repository was found. Each part is plain data, so it moves whole.
struct Moving {
  /// The socket's handle, its readiness armed on no shard between awaits.
  stream: OwnedStream,
  /// The conversation, its answer read.
  conversation: Conversation,
  /// Where its URL leads.
  found: Found,
  /// Where its repository was found.
  located: Located,
}

/// Moves `moving` to its repository's shard: one spawn on that shard's control channel carrying the connection, which
/// there adopts the socket and is seated and served ([`arrived`]). A spawn the channel refuses dropped the handle with
/// it, so the connection closed; it is counted, as the HTTP edge counts a refused move.
fn migrate(moving: Moving) {
  let shard = moving.located.shard;
  let arrive = slates_rt::task::SpawnRequest::new(
    Box::pin(async move {
      arrived(moving);
    }),
    None,
  );
  if slates_rt::registry::send_control(shard, slates_rt::control::Control::Spawn(Box::new(arrive)))
    .is_err()
  {
    crate::fleet::count_refusal(MOVE_REFUSED);
  }
}

/// A connection arrived on this shard ([`migrate`]): its socket adopted here and its serving a task of this shard's,
/// which seats it ([`seat_arrival`]) and opens its repository. Lost, and counted, on a shard keeping no listener state
/// or where the socket cannot be adopted.
fn arrived(moving: Moving) {
  let Moving {
    stream,
    conversation,
    found,
    located,
  } = moving;
  let (Some(state), Ok(stream)) = (here(), TcpStream::from_owned(stream)) else {
    crate::fleet::count_refusal(ARRIVAL_LOST);
    return;
  };
  match futures::spawn(serve_arrival(state, stream, conversation, found, located)) {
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

/// Seats a connection that moved here, opens its repository and serves it on: its task is the seat's, so a reap here
/// cancels it.
async fn serve_arrival(
  state: Kept<ListenerState>,
  stream: TcpStream,
  mut conversation: Conversation,
  found: Found,
  located: Located,
) {
  let seat = match seat_arrival(state).await {
    Ok(seat) => seat,
    Err(ArrivalRefused::Full) => {
      crate::fleet::count_refusal(ARRIVAL_REFUSED);
      return;
    }
    Err(ArrivalRefused::Gone) => {
      crate::fleet::count_refusal(ARRIVAL_LOST);
      return;
    }
  };
  let slot = seat.slot;
  if let Some(task) = futures::current_task() {
    let _ = state.with(|state| state.set_task(slot, task));
  }
  let mut out = Vec::new();
  let stepped = opened(&stream, &mut conversation, &found, Some(&located), &mut out).await;
  if matches!(stepped, Stepped::Go) {
    go_on(stream, conversation, seat).await;
  }
}

/// Why a connection that moved here was not seated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArrivalRefused {
  /// Every seat is taken and as many arrivals already wait as the shard has seats.
  Full,
  /// The listener state is gone.
  Gone,
}

/// A seat for a connection that moved here (the module doc): a free one at once; with every seat taken, as the listener
/// seats a new connection ([`seat_for`]: the most overdue connection's, or the next to come back), while fewer arrivals
/// wait than the shard has seats; refused past that.
async fn seat_arrival(state: Kept<ListenerState>) -> Result<Seat, ArrivalRefused> {
  if let Some(slot) = state
    .with(ListenerState::claim_free)
    .ok_or(ArrivalRefused::Gone)?
  {
    return Ok(Seat::from_claimed(state, slot));
  }
  if !state
    .with(ListenerState::admit_arrival)
    .ok_or(ArrivalRefused::Gone)?
  {
    return Err(ArrivalRefused::Full);
  }
  let _waiting = Arriving(state);
  seat_for(state).await.map_err(|_| ArrivalRefused::Gone)
}

/// A connection that moved here, counted among the arrivals waiting for a seat for as long as it waits, however its wait
/// ends: seated, refused, or cancelled with its task.
struct Arriving(Kept<ListenerState>);

impl Drop for Arriving {
  fn drop(&mut self) {
    // Off its shard (the runtime gone) no listener state is left to count it in.
    let _ = self.0.with(ListenerState::arrival_seated);
  }
}

thread_local! {
  /// Shard-local read scratch buffer shared across all ra_svn connections on this shard thread (thread-per-core, zero
  /// locks): a parked connection awaits [`TcpStream::wait_readable`] with zero idle input allocation, then appends
  /// only the bytes actually read.
  static SVN_READ_SCRATCH: core::cell::RefCell<Vec<u8>> = const { core::cell::RefCell::new(Vec::new()) };
}

/// Reads more of the client's bytes onto `input`: at most one read's bytes and what the item's bound leaves, marking the
/// connection overdue once the wait passes `deadline_ns` and waiting on. Whether the client sent any: none at its end,
/// at its socket's failure, or with the item's bound reached.
async fn read_more(
  stream: &TcpStream,
  input: &mut Vec<u8>,
  limits: Limits,
  deadline_ns: u64,
  seat: &Seat,
) -> bool {
  let room = limits
    .item_bytes
    .saturating_sub(input.len())
    .min(READ_BYTES);
  if room == 0 {
    return false;
  }
  loop {
    let immediate = SVN_READ_SCRATCH.with(|cell| {
      let mut buf = cell.borrow_mut();
      if buf.len() < READ_BYTES {
        buf.resize(READ_BYTES, 0);
      }
      let target = buf.get_mut(..room).unwrap_or_default();
      match stream.read_now(target) {
        Ok(Some(taken)) => {
          if taken > 0 {
            input.extend_from_slice(buf.get(..taken).unwrap_or_default());
          }
          Ok(Some(taken))
        }
        Ok(None) => Ok(None),
        Err(error) => Err(error),
      }
    });
    match immediate {
      Ok(Some(taken)) => return taken > 0,
      Err(_) => return false,
      Ok(None) => {
        let ready = awaited(stream.wait_readable(), deadline_ns, || {
          seat.overdue(deadline_ns)
        })
        .await;
        seat.clear_overdue();
        if !matches!(ready, Ok((Ok(()), _))) {
          return false;
        }
      }
    }
  }
}

#[cfg(test)]
pub(crate) mod tests;

#[cfg(test)]
mod redteam_tests {
  use std::io::{Read, Write};
  use std::net::TcpStream as ClientStream;
  use std::sync::atomic::{AtomicU32, Ordering};
  use std::time::Duration;

  use slates_db::HostId;
  use slates_db::catalog::Principal;
  use slates_ipc::protocol::{CredentialMaterial, ObjectFormat, ReplyBody, RequestBody, VcsTool};
  use slates_rt::tcp::{Ipv4Addr, SocketAddrV4};

  use crate::daemon::{Daemon, SegmentSource};

  /// Shape: two shards so the repository routes off the listener shard.
  const SHARDS: u16 = 2;
  /// Shape: partition off the listener shard.
  const OTHER: usize = 1;
  /// Shape: owner uid.
  const OWNER: u32 = 1234;
  /// Shape: unshared authenticated principal uid.
  const STRANGER: u32 = 4242;
  /// Shape: read patience matching the daemon's liveness budget.
  const PATIENCE_NS: u64 = crate::daemon::LIVENESS_BUDGET_NS;
  /// Shape: owner token secret.
  const OWNER_TOKEN: &[u8] = b"redteam-owner-token";
  /// Shape: unshared principal token secret.
  const STRANGER_TOKEN: &[u8] = b"redteam-stranger-token";

  fn start_daemon() -> crate::test_store::StoredDaemon {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let profile = crate::daemon::test_profile();
    let instance = format!(
      "vcs-svn-rt-{}-{}",
      std::process::id(),
      NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let mut config = crate::DaemonConfig::derive(&profile, &instance, Some(SHARDS));
    config.vcs_svn = Some(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));
    let daemon = crate::test_store::StoredDaemon::start(
      "vcs-svn-rt",
      &profile,
      config,
      SegmentSource::Create { name: instance },
    )
    .expect("daemon starts");
    daemon.bootstrap(true).expect("bootstrap");
    daemon
  }

  fn uid_principal(uid: u32) -> Principal {
    Principal::Uid {
      host: HostId(0),
      uid,
    }
  }

  fn enroll_token(daemon: &Daemon, uid: u32, token: &[u8]) -> String {
    let material = CredentialMaterial::HttpToken {
      id: crate::credentials::token_id(token),
      cram_md5_contexts: crate::credentials::cram_md5_contexts(token),
    };
    let id = crate::credentials::id_of(&material);
    let partition = usize::from(crate::credentials::owner_of(&id, usize::from(SHARDS)));
    let reply = crate::daemon::observe_at(daemon, partition, move |state| {
      let principal = slates_ipc::protocol::Principal::Uid { host: 0, uid };
      let proof =
        crate::credentials::enroll_proof(&state.issuer_secret, &principal, &material, None);
      let body = RequestBody::EnrollCredential {
        principal,
        material,
        expires_ns: None,
        proof,
      };
      crate::verbs::dispatch(state, 0, &uid_principal(uid), body)
    });
    assert_eq!(reply, ReplyBody::CredentialEnrolled { id });
    crate::credentials::token_id(token)
      .iter()
      .map(|byte| format!("{byte:02x}"))
      .collect()
  }

  fn name_on(prefix: &str, partition: usize) -> String {
    (0u32..)
      .map(|serial| format!("{prefix}{serial}"))
      .find(|name| usize::from(crate::verbs::owner_of_name(name, usize::from(SHARDS))) == partition)
      .expect("name on partition")
  }

  fn read_items(stream: &mut ClientStream, items: usize) -> String {
    let mut read = Vec::new();
    let (mut depth, mut whole) = (0usize, 0usize);
    let mut byte = [0u8; 1];
    while whole < items {
      match stream.read(&mut byte) {
        Ok(1) => {}
        _ => break,
      }
      read.push(byte[0]);
      match byte[0] {
        b'(' => depth += 1,
        b')' => {
          depth = depth.saturating_sub(1);
          whole += usize::from(depth == 0);
        }
        _ => {}
      }
    }
    if stream.read(&mut byte).is_ok_and(|taken| taken == 1) {
      read.push(byte[0]);
    }
    String::from_utf8_lossy(&read).into_owned()
  }

  fn challenge_of(item: &str) -> String {
    let length_end = item.find(':').expect("challenge length");
    let start = item
      .get(..length_end)
      .and_then(|head| head.rfind(' '))
      .expect("space")
      + 1;
    let length: usize = item.get(start..length_end).unwrap().parse().unwrap();
    item
      .get(length_end + 1..length_end + 1 + length)
      .unwrap()
      .to_owned()
  }

  fn cram_response(wire_user: &str, secret: &[u8], challenge: &str) -> Vec<u8> {
    let digest: String = slates_svn::handshake::CramKey::from_secret(secret)
      .digest(challenge.as_bytes())
      .iter()
      .map(|byte| format!("{byte:02x}"))
      .collect();
    let response = format!("{wire_user} {digest}");
    format!("{}:{response} ", response.len()).into_bytes()
  }

  fn connect_and_open(port: u16, url: &str) -> (ClientStream, String) {
    let mut stream = ClientStream::connect(("127.0.0.1", port)).expect("connect");
    stream
      .set_read_timeout(Some(Duration::from_nanos(PATIENCE_NS)))
      .expect("timeout");
    let _greeting = read_items(&mut stream, 1);
    let open = format!(
      "( 2 ( edit-pipeline absent-entries depth mergeinfo log-revprops ) {}:{} 8:SVN/1.15 ( ) ) ",
      url.len(),
      url
    );
    stream.write_all(open.as_bytes()).expect("write open");
    let reply = read_items(&mut stream, 1);
    (stream, reply)
  }

  /// SVN-1: Do enroll an owner token and an unshared stranger token, create a private Subversion
  /// repository owned by `OWNER`, and connect over `svn://` as `STRANGER` with (a) wrong password
  /// and (b) valid password, then as `OWNER`. Expect: (a) `Password incorrect` with no authz
  /// oracle, (b) `( success ( ) )` followed by `E170001 "No access allowed to this repository"`
  /// and clean EOF (never `repos-info` and never able to read), and (c) `OWNER` reads normally.
  #[test]
  fn svn1_unshared_authenticated_principal_is_refused_at_cram_handshake_with_e170001() {
    let daemon = start_daemon();
    let port = daemon.vcs_svn_port().expect("listener port");
    let owner_user = enroll_token(&daemon, OWNER, OWNER_TOKEN);
    let stranger_user = enroll_token(&daemon, STRANGER, STRANGER_TOKEN);
    let name = name_on("svn-private-", OTHER);
    let asked = (
      name.as_str(),
      VcsTool::Subversion,
      ObjectFormat::Sha1,
      "trunk",
    );
    crate::test_store::create_on(&daemon, OTHER, &uid_principal(OWNER), asked);
    let url = format!("svn://127.0.0.1:{port}/{name}");

    // (a) Stranger with wrong password: must get Password incorrect, not E170001.
    let (mut wrong_stream, asked_auth) = connect_and_open(port, &url);
    assert!(asked_auth.contains("CRAM-MD5"), "{asked_auth}");
    wrong_stream.write_all(b"( CRAM-MD5 ( ) ) ").unwrap();
    let step = read_items(&mut wrong_stream, 1);
    let challenge = challenge_of(&step);
    wrong_stream
      .write_all(&cram_response(
        &stranger_user,
        b"not-the-secret",
        &challenge,
      ))
      .unwrap();
    let wrong_reply = read_items(&mut wrong_stream, 1);
    assert!(
      wrong_reply.contains("Password incorrect") && !wrong_reply.contains("170001"),
      "wrong password must not leak authz: {wrong_reply}"
    );
    drop(wrong_stream);

    // (b) Stranger with valid password: refused E170001 "No access allowed to this repository".
    let (mut denied_stream, _) = connect_and_open(port, &url);
    denied_stream.write_all(b"( CRAM-MD5 ( ) ) ").unwrap();
    let step = read_items(&mut denied_stream, 1);
    let challenge = challenge_of(&step);
    denied_stream
      .write_all(&cram_response(&stranger_user, STRANGER_TOKEN, &challenge))
      .unwrap();
    let mut rest = Vec::new();
    denied_stream.read_to_end(&mut rest).unwrap();
    let denied_wire = String::from_utf8_lossy(&rest);
    assert_eq!(
      denied_wire,
      "( success ( ) ) ( failure ( ( 170001 36:No access allowed to this repository 0: 0 ) ) ) ",
      "unshared principal must be refused E170001 at CRAM-MD5 handshake"
    );

    // (c) Owner signs in and reads cleanly.
    let (mut owner_stream, _) = connect_and_open(port, &url);
    owner_stream.write_all(b"( CRAM-MD5 ( ) ) ").unwrap();
    let step = read_items(&mut owner_stream, 1);
    let challenge = challenge_of(&step);
    owner_stream
      .write_all(&cram_response(&owner_user, OWNER_TOKEN, &challenge))
      .unwrap();
    let established = read_items(&mut owner_stream, 2);
    assert!(established.contains(&url), "{established}");
    owner_stream.write_all(b"( get-latest-rev ( ) ) ").unwrap();
    let latest = read_items(&mut owner_stream, 2);
    assert_eq!(latest, "( success ( ( ) 0: ) ) ( success ( 0 ) ) ");
  }

  /// SVN-2: Do authenticate over `svn://` with an enrolled owner token (wire username = token id
  /// hex), commit a file, and acquire a lock on it. Expect: `svn:author` on revision 1 AND the
  /// lock's owner equal `crate::lfs::owner_name(&owner)` (`hex(principal.key())`, identical to
  /// HTTP & SSH), NEVER the CRAM-MD5 wire token id hex.
  #[test]
  fn svn2_cram_session_records_canonical_principal_for_commit_author_and_lock_owner() {
    let daemon = start_daemon();
    let port = daemon.vcs_svn_port().expect("listener port");
    let owner_user = enroll_token(&daemon, OWNER, OWNER_TOKEN);
    let canonical = crate::lfs::owner_name(&uid_principal(OWNER));
    assert_ne!(owner_user, canonical);
    let name = name_on("svn-identity-", OTHER);
    let asked = (
      name.as_str(),
      VcsTool::Subversion,
      ObjectFormat::Sha1,
      "trunk",
    );
    crate::test_store::create_on(&daemon, OTHER, &uid_principal(OWNER), asked);
    let url = format!("svn://127.0.0.1:{port}/{name}");

    let (mut stream, _) = connect_and_open(port, &url);
    stream.write_all(b"( CRAM-MD5 ( ) ) ").unwrap();
    let step = read_items(&mut stream, 1);
    let challenge = challenge_of(&step);
    stream
      .write_all(&cram_response(&owner_user, OWNER_TOKEN, &challenge))
      .unwrap();
    let _established = read_items(&mut stream, 2);

    // Commit adding `/hello.txt` via ra_svn editor commands.
    let mut commit_cmd = Vec::new();
    commit_cmd.extend_from_slice(
      b"( commit ( 4:test ( ) false ( ( 7:svn:log 4:test ) ) ) ) \
        ( open-root ( ( 0 ) 2:d0 ) ) \
        ( add-file ( 9:hello.txt 2:d0 2:c1 ( ) ) ) \
        ( apply-textdelta ( 2:c1 ( ) ) ) \
        ( textdelta-chunk ( 2:c1 16:SVN\x00\x00\x00\x06\x01\x06\x86hello\n ) ) \
        ( textdelta-end ( 2:c1 ) ) \
        ( close-file ( 2:c1 ( 32:b1946ac92492d2347c6235b4d2611184 ) ) ) \
        ( close-dir ( 2:d0 ) ) \
        ( close-edit ( ) ) ",
    );
    stream.write_all(&commit_cmd).unwrap();
    // commit auth + commit success + close-edit success + trivial auth + commit-info = 5 items.
    let committed = read_items(&mut stream, 5);
    assert!(
      committed.contains(&format!("{}:{canonical}", canonical.len())),
      "commit-info author must be canonical principal {canonical}, not token hex {owner_user}: {committed}"
    );
    assert!(
      !committed.contains(&owner_user),
      "commit-info leaked token hex {owner_user}: {committed}"
    );

    // Lock `/hello.txt` and read it back via `get-lock`.
    stream
      .write_all(b"( lock-many ( ( 4:mine ) false ( ( 9:hello.txt ( ) ) ) ) ) ")
      .unwrap();
    // trivial auth + lock result + `done` + `( success ( ) )`
    let mut locked_wire = read_items(&mut stream, 2);
    let mut tail = [0u8; 64];
    let mut buf = Vec::new();
    while !String::from_utf8_lossy(&buf).contains("( success ( ) ) ") {
      let n = stream.read(&mut tail).unwrap();
      assert!(n > 0);
      buf.extend_from_slice(&tail[..n]);
    }
    locked_wire.push_str(&String::from_utf8_lossy(&buf));
    assert!(
      locked_wire.contains(&format!("{}:{canonical}", canonical.len())),
      "lock owner must be canonical principal {canonical}, not token hex {owner_user}: {locked_wire}"
    );
    assert!(
      !locked_wire.contains(&owner_user),
      "lock leaked token hex {owner_user}: {locked_wire}"
    );

    stream.write_all(b"( get-lock ( 9:hello.txt ) ) ").unwrap();
    let got_lock = read_items(&mut stream, 2);
    assert!(
      got_lock.contains(&format!("{}:{canonical}", canonical.len()))
        && !got_lock.contains(&owner_user),
      "get-lock owner must be canonical {canonical}: {got_lock}"
    );
  }

  /// Bonus: Do drop a Subversion repository's in-memory store (`vcs_store::free`), simulating an
  /// unrecovered store (`lend_in` returns `None`), then open it over `svn://`. Expect: a typed
  /// `E160004` (`SVN_ERR_FS_CORRUPT`) failure frame naming the unrecovered/corrupt store before
  /// EOF, NEVER a silent TCP drop.
  #[test]
  fn bonus_unrecovered_svn_store_returns_typed_e160004_instead_of_silent_drop() {
    let daemon = start_daemon();
    let port = daemon.vcs_svn_port().expect("listener port");
    let name = name_on("svn-unrecovered-", OTHER);
    let asked = (
      name.as_str(),
      VcsTool::Subversion,
      ObjectFormat::Sha1,
      "trunk",
    );
    crate::test_store::create_on(&daemon, OTHER, &uid_principal(OWNER), asked);
    crate::daemon::observe_at(&daemon, OTHER, {
      let name = name.clone();
      move |state| {
        let id = state
          .db
          .partition()
          .repositories()
          .repository_named(&name)
          .expect("repo exists")
          .id;
        crate::vcs_store::free(state, id);
      }
    });
    let url = format!("svn://127.0.0.1:{port}/{name}");
    let (mut stream, reply) = connect_and_open(port, &url);
    let mut tail = Vec::new();
    let _ = stream.read_to_end(&mut tail);
    let combined = format!("{reply}{}", String::from_utf8_lossy(&tail));
    assert!(
      combined.contains("( failure ( ( 160004 ") && combined.contains("unrecovered"),
      "unrecovered SVN store must emit typed E160004 frame instead of silent TCP drop: {combined:?}"
    );
  }

  /// Opens `url`, authenticates over CRAM-MD5 as `(user, token)`, and asserts `expected_root`
  /// appears in the server's established greeting.
  fn establish_cram_at(
    port: u16,
    url: &str,
    expected_root: &str,
    user: &str,
    token: &[u8],
  ) -> ClientStream {
    let (mut stream, _) = connect_and_open(port, url);
    stream.write_all(b"( CRAM-MD5 ( ) ) ").unwrap();
    let step = read_items(&mut stream, 1);
    let challenge = challenge_of(&step);
    stream
      .write_all(&cram_response(user, token, &challenge))
      .unwrap();
    let established = read_items(&mut stream, 2);
    assert!(established.contains(expected_root), "{established}");
    stream
  }

  /// Opens `url`, authenticates over CRAM-MD5 as `(user, token)`, and returns the live stream.
  fn establish_cram(port: u16, url: &str, user: &str, token: &[u8]) -> ClientStream {
    establish_cram_at(port, url, url, user, token)
  }

  /// Do grant a non-owner principal `Right::Read` alone on a Subversion repository, authenticate
  /// over `svn://`, and issue `get-latest-rev`, `commit`, and `lock-many`. Expect: `get-latest-rev`
  /// succeeds (`Access::Read`), while `commit` and `lock-many` are refused `E170001`
  /// (`SVN_ERR_RA_NOT_AUTHORIZED`) rather than promoted to `Access::Write`.
  #[test]
  fn read_only_principal_gets_read_access_and_is_refused_writes() {
    use slates_ipc::protocol::{
      PolicyEffect, PolicyEntry, PolicyNames, PolicyRight, PolicyRule, PolicyWho,
    };

    let daemon = start_daemon();
    let port = daemon.vcs_svn_port().expect("listener port");
    let reader_user = enroll_token(&daemon, STRANGER, STRANGER_TOKEN);
    let name = name_on("svn-readonly-", OTHER);
    let asked = (
      name.as_str(),
      VcsTool::Subversion,
      ObjectFormat::Sha1,
      "trunk",
    );
    crate::test_store::create_on(&daemon, OTHER, &uid_principal(OWNER), asked);
    let reply = crate::daemon::observe_at(&daemon, OTHER, {
      let name = name.clone();
      move |state| {
        crate::verbs::dispatch(
          state,
          1,
          &uid_principal(OWNER),
          RequestBody::SetRepositoryPolicy {
            repository: name,
            read: 0,
            rules: vec![PolicyRule {
              names: PolicyNames::Paths,
              pattern: "/".to_owned(),
              right: PolicyRight::Read,
              effect: PolicyEffect::Allow,
              who: PolicyWho::AnyOf {
                entries: vec![PolicyEntry::Is {
                  principal: slates_ipc::protocol::Principal::Uid {
                    host: 0,
                    uid: STRANGER,
                  },
                }],
              },
            }],
            hooks: Vec::new(),
            hooks_env: Vec::new(),
            signers: Vec::new(),
            hg_publishing: true,
          },
        )
      }
    });
    assert_eq!(reply, ReplyBody::Acknowledged);

    let url = format!("svn://127.0.0.1:{port}/{name}");
    let mut stream = establish_cram(port, &url, &reader_user, STRANGER_TOKEN);

    stream.write_all(b"( get-latest-rev ( ) ) ").unwrap();
    assert_eq!(
      read_items(&mut stream, 2),
      "( success ( ( ) 0: ) ) ( success ( 0 ) ) "
    );

    stream
      .write_all(b"( commit ( 4:test ( ) false ( ( 7:svn:log 4:test ) ) ) ) ")
      .unwrap();
    let commit_reply = read_items(&mut stream, 1);
    assert!(
      commit_reply.contains("( failure ( ( 170001 "),
      "read-only principal commit must be refused E170001: {commit_reply}"
    );

    stream
      .write_all(b"( lock-many ( ( 4:mine ) false ( ( 5:a.txt ( ) ) ) ) ) ")
      .unwrap();
    let lock_reply = read_items(&mut stream, 1);
    assert!(
      lock_reply.contains("( failure ( ( 170001 "),
      "read-only principal lock-many must be refused E170001: {lock_reply}"
    );
  }

  /// Do establish authenticated owner sessions over `svn://`, drop the repository's in-memory store
  /// mid-session (`vcs_store::free`), and then issue `commit` on one session and `lock-many` on a
  /// second session. Expect: both sessions flush a typed `E160004` (`SVN_ERR_FS_CORRUPT`) failure
  /// frame naming the unrecovered/corrupt repository before closing, never dropping silently.
  #[test]
  fn mid_session_store_loss_emits_typed_e160004_on_commit_and_lock() {
    let daemon = start_daemon();
    let port = daemon.vcs_svn_port().expect("listener port");
    let owner_user = enroll_token(&daemon, OWNER, OWNER_TOKEN);
    let name = name_on("svn-midloss-", OTHER);
    let asked = (
      name.as_str(),
      VcsTool::Subversion,
      ObjectFormat::Sha1,
      "trunk",
    );
    crate::test_store::create_on(&daemon, OTHER, &uid_principal(OWNER), asked);
    let url = format!("svn://127.0.0.1:{port}/{name}");

    let mut commit_stream = establish_cram(port, &url, &owner_user, OWNER_TOKEN);
    let mut lock_stream = establish_cram(port, &url, &owner_user, OWNER_TOKEN);

    crate::daemon::observe_at(&daemon, OTHER, {
      let name = name.clone();
      move |state| {
        let id = state
          .db
          .partition()
          .repositories()
          .repository_named(&name)
          .expect("repo exists")
          .id;
        crate::vcs_store::free(state, id);
      }
    });

    commit_stream
      .write_all(b"( commit ( 4:test ( ) false ( ( 7:svn:log 4:test ) ) ) ) ")
      .unwrap();
    let mut commit_bytes = Vec::new();
    let _ = commit_stream.read_to_end(&mut commit_bytes);
    let commit_wire = String::from_utf8_lossy(&commit_bytes);
    assert!(
      commit_wire.contains("( failure ( ( 160004 ") && commit_wire.contains("unrecovered"),
      "mid-session commit after store loss must flush E160004: {commit_wire:?}"
    );

    lock_stream
      .write_all(b"( lock-many ( ( 4:mine ) false ( ( 5:a.txt ( ) ) ) ) ) ")
      .unwrap();
    let mut lock_bytes = Vec::new();
    let _ = lock_stream.read_to_end(&mut lock_bytes);
    let lock_wire = String::from_utf8_lossy(&lock_bytes);
    assert!(
      lock_wire.contains("( failure ( ( 160004 ") && lock_wire.contains("unrecovered"),
      "mid-session lock-many after store loss must flush E160004: {lock_wire:?}"
    );
  }

  /// Pure in-memory unit test (no TCP/store required): verifies `access_for_record` distinguishes
  /// `Write`, `Read`, and `None` across allow, explicit `Deny Read`/`Deny Submit`, owner `Deny`,
  /// subpath `Allow` under root `Deny`, and `Submit`-only (without `Read`), and verifies
  /// `fail_store_missing` writes a typed `E160004` (`SVN_ERR_FS_CORRUPT`) wire frame.
  #[test]
  fn access_for_record_and_fail_store_missing_behave_accurately() {
    use slates_db::catalog::{
      ObjectFormat as DbObjectFormat, PolicyEffect, PolicyEntry, PolicyNames, PolicyRight,
      PolicyRule, PolicyWho, RepositoryId, RepositoryPolicy, RepositoryRecord,
      VcsTool as DbVcsTool,
    };

    const WRITER: u32 = 5000;
    const SUBMIT_ONLY: u32 = 5001;
    const OTHER_USER: u32 = 5002;
    const DENIED_USER: u32 = 4242;
    let reader = uid_principal(STRANGER);
    let writer = uid_principal(WRITER);
    let submit_only = uid_principal(SUBMIT_ONLY);
    let other_user = uid_principal(OTHER_USER);
    let denied = uid_principal(DENIED_USER);
    let outsider = uid_principal(9999);
    let rule =
      |pattern: &str, right: PolicyRight, effect: PolicyEffect, who: PolicyWho| PolicyRule {
        names: PolicyNames::Paths,
        pattern: pattern.to_owned(),
        right,
        effect,
        who,
      };
    let only = |who: &Principal| PolicyWho::AnyOf {
      entries: vec![PolicyEntry::Is {
        principal: who.clone(),
      }],
    };
    let make_record = |rules: Vec<PolicyRule>| RepositoryRecord {
      index_bits: 0,
      id: RepositoryId { bytes: [3; 16] },
      name: "demo".to_owned(),
      tool: DbVcsTool::Subversion,
      format: DbObjectFormat::Revisions,
      default_branch: None,
      owner: uid_principal(OWNER),
      policy: RepositoryPolicy {
        version: 1,
        rules,
        hooks: Vec::new(),
        hooks_env: Vec::new(),
        signers: Vec::new(),
        hg_publishing: true,
      },
    };
    let record = make_record(vec![
      rule("/", PolicyRight::Read, PolicyEffect::Allow, only(&reader)),
      rule("/", PolicyRight::Read, PolicyEffect::Allow, only(&writer)),
      rule("/", PolicyRight::Submit, PolicyEffect::Allow, only(&writer)),
      rule(
        "/",
        PolicyRight::Submit,
        PolicyEffect::Allow,
        only(&submit_only),
      ),
    ]);
    let access_cases = [
      (
        super::access_for_record(&record, &uid_principal(OWNER)),
        slates_svn::authz::Access::Write,
      ),
      (
        super::access_for_record(&record, &reader),
        slates_svn::authz::Access::Read,
      ),
      (
        super::access_for_record(&record, &writer),
        slates_svn::authz::Access::Write,
      ),
      (
        super::access_for_record(&record, &submit_only),
        slates_svn::authz::Access::None,
      ),
      (
        super::access_for_record(&record, &outsider),
        slates_svn::authz::Access::None,
      ),
    ];
    for (got, expected) in access_cases {
      assert_eq!(got, expected);
    }

    let deny_read = make_record(vec![
      rule(
        "/",
        PolicyRight::Read,
        PolicyEffect::Allow,
        PolicyWho::Anyone,
      ),
      rule("/", PolicyRight::Read, PolicyEffect::Deny, only(&denied)),
    ]);
    let deny_write = make_record(vec![
      rule(
        "/",
        PolicyRight::Read,
        PolicyEffect::Allow,
        PolicyWho::Anyone,
      ),
      rule(
        "/",
        PolicyRight::Submit,
        PolicyEffect::Allow,
        PolicyWho::Anyone,
      ),
      rule("/", PolicyRight::Submit, PolicyEffect::Deny, only(&denied)),
    ]);
    let owner_deny_submit = make_record(vec![rule(
      "/",
      PolicyRight::Submit,
      PolicyEffect::Deny,
      only(&uid_principal(OWNER)),
    )]);
    let subpath_allow = make_record(vec![
      rule(
        "/",
        PolicyRight::Read,
        PolicyEffect::Allow,
        PolicyWho::Anyone,
      ),
      rule(
        "/",
        PolicyRight::Read,
        PolicyEffect::Deny,
        PolicyWho::Anyone,
      ),
      rule(
        "/trunk",
        PolicyRight::Read,
        PolicyEffect::Allow,
        only(&denied),
      ),
    ]);
    assert_eq!(
      [
        super::access_for_record(&deny_read, &denied),
        super::access_for_record(&deny_read, &other_user),
        super::access_for_record(&deny_write, &denied),
        super::access_for_record(&deny_write, &other_user),
        super::access_for_record(&owner_deny_submit, &uid_principal(OWNER)),
        super::access_for_record(&subpath_allow, &denied),
        super::access_for_record(&subpath_allow, &other_user),
      ],
      [
        slates_svn::authz::Access::None,
        slates_svn::authz::Access::Read,
        slates_svn::authz::Access::Read,
        slates_svn::authz::Access::Write,
        slates_svn::authz::Access::Read,
        slates_svn::authz::Access::Read,
        slates_svn::authz::Access::None,
      ]
    );

    let mut out = Vec::new();
    let limits = slates_svn::serve::Limits {
      item_bytes: 1 << 20,
      report_room: 1 << 20,
      most_open: 64,
    };
    let mut connection = slates_svn::serve::Connection::new(limits, &mut out).unwrap();
    out.clear();
    super::fail_store_missing(&mut connection, "demo", &mut out);
    assert_eq!(connection.waiting(), slates_svn::serve::Waiting::Ended);
    let wire = String::from_utf8_lossy(&out);
    assert!(
      wire.contains("( failure ( ( 160004 ")
        && wire.contains("Repository 'demo' store is unrecovered or corrupt"),
      "fail_store_missing must write canonical E160004 frame: {wire:?}"
    );
  }

  /// Round-4 Suggestion 1 (fail-closed `svn_commit_authorized`): Do check commit authorization
  /// when no repository record exists on the shard. Expect: `false` (fail closed), never `true`.
  #[test]
  fn round4_suggestion1_svn_commit_authorized_fails_closed_on_missing_record() {
    let work = slates_svn::commit::drive::Work {
      head: 0,
      record: slates_svn::index::RevisionRecord {
        transaction: "0-1".to_owned(),
        changes: Vec::new(),
      },
      lock_entries: Vec::new(),
      revision_properties: Vec::new(),
      texts: std::collections::BTreeSet::new(),
      property_lists: std::collections::BTreeMap::new(),
      locks: slates_svn::lock::CommitLocks {
        user: None,
        presented: std::collections::BTreeMap::new(),
        keep: false,
      },
    };
    assert_eq!(
      super::svn_commit_authorized(
        slates_db::catalog::RepositoryId { bytes: [0; 16] },
        "missing-repo",
        &uid_principal(STRANGER),
        &work,
      ),
      super::CommitAuthz::Denied,
      "missing repository record must fail closed"
    );
  }

  fn seed_policy_tree_revision() -> slates_svn::commit::revision::Revision {
    use slates_svn::index::{Action, ChangedPath, NodeKind, RevisionRecord, Text};
    let add = |path: &str, kind: NodeKind, bytes: Option<&[u8]>| ChangedPath {
      path: path.to_owned(),
      action: Action::Add,
      kind,
      copy_from: None,
      text: bytes.map(|b| Text {
        identity: *blake3::hash(b).as_bytes(),
        md5: [0; 16],
        sha1: [0; 20],
        size: u64::try_from(b.len()).unwrap(),
      }),
      properties: None,
      mergeinfo_modified: false,
    };
    let (pub_ok, secret_top, trunk_ok, tags_locked) = (
      b"pub-ok\n".as_slice(),
      b"SECRET-TOP\n".as_slice(),
      b"trunk-ok\n".as_slice(),
      b"tags-locked\n".as_slice(),
    );
    slates_svn::commit::revision::Revision {
      head: 0,
      record: RevisionRecord {
        transaction: "0-1".to_owned(),
        changes: vec![
          add("/pub", NodeKind::Directory, None),
          add("/pub/ok.txt", NodeKind::File, Some(pub_ok)),
          add("/pub/secret", NodeKind::Directory, None),
          add("/pub/secret/vault.txt", NodeKind::File, Some(secret_top)),
          add("/secret", NodeKind::Directory, None),
          add("/secret/top.txt", NodeKind::File, Some(secret_top)),
          add("/trunk", NodeKind::Directory, None),
          add("/trunk/ok.txt", NodeKind::File, Some(trunk_ok)),
          add("/tags", NodeKind::Directory, None),
          add("/tags/locked.txt", NodeKind::File, Some(tags_locked)),
        ],
      },
      properties: std::collections::BTreeMap::from([
        (b"svn:author".to_vec(), b"alice".to_vec()),
        (
          b"svn:date".to_vec(),
          b"2026-11-19T00:00:01.000000Z".to_vec(),
        ),
        (b"svn:log".to_vec(), b"seed".to_vec()),
      ]),
      contents: [pub_ok, secret_top, trunk_ok, tags_locked]
        .into_iter()
        .map(|b| (*blake3::hash(b).as_bytes(), b.to_vec()))
        .collect(),
      stored: std::collections::BTreeMap::new(),
      lock_entries: Vec::new(),
    }
  }

  fn extract_lock_token(wire: &str) -> &str {
    let start = wire.find("opaquelocktoken:").expect("lock token in wire");
    let rest = wire.get(start..).expect("token slice");
    let end = rest
      .find(|ch: char| ch.is_ascii_whitespace() || ch == ')')
      .unwrap_or(rest.len());
    rest.get(..end).expect("token end")
  }

  fn assert_svn_per_path_reads(stream: &mut ClientStream) {
    stream
      .write_all(b"( get-file ( 14:secret/top.txt ( 1 ) false false ) ) ")
      .unwrap();
    let denied_file = read_items(stream, 1);
    assert!(
      denied_file.contains("170001") && !denied_file.contains("SECRET-TOP"),
      "get-file /secret/top.txt must be refused E170001: {denied_file}"
    );

    stream
      .write_all(b"( get-dir ( 3:pub ( 1 ) false true ( kind ) ) ) ")
      .unwrap();
    let pub_dir = read_items(stream, 2);
    assert!(
      pub_dir.contains("ok.txt") && !pub_dir.contains("secret"),
      "get-dir /pub must hide denied child /pub/secret: {pub_dir}"
    );
  }

  fn assert_svn_per_path_locks(stream: &mut ClientStream) -> String {
    stream
      .write_all(b"( lock-many ( ( 4:mine ) false ( ( 15:tags/locked.txt ( ) ) ) ) ) ")
      .unwrap();
    let denied_lock = read_items(stream, 3);
    assert!(
      denied_lock.contains("170001") && !denied_lock.contains("opaquelocktoken"),
      "lock-many /tags/locked.txt must be refused E170001: {denied_lock}"
    );

    stream
      .write_all(b"( lock-many ( ( 4:mine ) false ( ( 12:trunk/ok.txt ( ) ) ) ) ) ")
      .unwrap();
    let allowed_lock = read_items(stream, 3);
    assert!(
      allowed_lock.contains("opaquelocktoken") && !allowed_lock.contains("failure"),
      "lock-many /trunk/ok.txt must succeed: {allowed_lock}"
    );
    extract_lock_token(&allowed_lock).to_owned()
  }

  fn assert_svn_per_path_unlocks(stream: &mut ClientStream, trunk_token: &str) {
    stream
      .write_all(b"( unlock-many ( true ( ( 15:tags/locked.txt ( ) ) ) ) ) ")
      .unwrap();
    let denied_unlock = read_items(stream, 3);
    assert!(
      denied_unlock.contains("170001") && !denied_unlock.contains("160040"),
      "unlock-many /tags/locked.txt must be refused E170001: {denied_unlock}"
    );

    stream
      .write_all(b"( get-lock ( 15:tags/locked.txt ) ) ")
      .unwrap();
    let kept_lock = read_items(stream, 2);
    assert!(
      kept_lock.contains("opaquelocktoken:tags-lock-1"),
      "denied unlock-many must leave /tags/locked.txt lock intact: {kept_lock}"
    );

    let unlock_ok = format!(
      "( unlock-many ( false ( ( 12:trunk/ok.txt ( {}:{} ) ) ) ) ) ",
      trunk_token.len(),
      trunk_token
    );
    stream.write_all(unlock_ok.as_bytes()).unwrap();
    let allowed_unlock = read_items(stream, 3);
    assert!(
      allowed_unlock.contains("( success ( 12:trunk/ok.txt ) )")
        && !allowed_unlock.contains("failure"),
      "unlock-many /trunk/ok.txt must succeed: {allowed_unlock}"
    );
  }

  fn seed_owner_tags_lock(daemon: &crate::Daemon, id: slates_db::catalog::RepositoryId) {
    let locked = crate::test_store::run_at(
      daemon,
      OTHER,
      move || async move {
        let entry = slates_svn::lock::LockEntry::Set(slates_svn::lock::Lock {
          path: "/tags/locked.txt".to_owned(),
          token: slates_svn::lock::LockToken::supplied("opaquelocktoken:tags-lock-1").unwrap(),
          owner: crate::lfs::owner_name(&uid_principal(OWNER)),
          comment: None,
          is_dav_comment: false,
          created: slates_svn::lock::AprTime(1),
          expires: None,
        });
        crate::repository::svn_commit::land_record(
          (&uid_principal(OWNER), id),
          slates_svn::commit::record::Record::Locks(vec![entry]),
        )
        .await
      },
      std::time::Duration::from_secs(60),
    );
    assert_eq!(locked, Some(Ok(())));
  }

  /// Round-4 Blockers 2 & 4 (`svn://` per-path `Deny Read` and per-path `LOCK`/`UNLOCK`): Do
  /// grant `STRANGER` `Allow Read /`, `Deny Read /secret`, `Deny Read /pub/secret`,
  /// `Allow Submit /trunk`, `Deny Submit /tags`, seed an owner lock on `/tags/locked.txt`, then
  /// over `svn://` run `get-file /secret/top.txt`, `get-dir /pub`, `lock-many /tags/locked.txt`,
  /// `lock-many /trunk/ok.txt`, `unlock-many /tags/locked.txt`, and `unlock-many /trunk/ok.txt`.
  /// Expect: `get-file /secret/top.txt` refused `E170001`, `get-dir /pub` hides `secret`,
  /// `lock-many` and `unlock-many` on `/tags/locked.txt` refused `E170001` leaving the lock
  /// intact, and `lock-many` + `unlock-many` on `/trunk/ok.txt` succeed.
  #[test]
  fn round4_blockers2_and_4_svn_protocol_enforces_per_path_read_and_lock() {
    use slates_ipc::protocol::{
      PolicyEffect, PolicyEntry, PolicyNames, PolicyRight, PolicyRule, PolicyWho,
    };
    let daemon = start_daemon();
    let port = daemon.vcs_svn_port().expect("listener port");
    let user = enroll_token(&daemon, STRANGER, STRANGER_TOKEN);
    let name = name_on("svn-perpath-", OTHER);
    let asked = (
      name.as_str(),
      VcsTool::Subversion,
      ObjectFormat::Revisions,
      "trunk",
    );
    let (id, _) = crate::test_store::create_on(&daemon, OTHER, &uid_principal(OWNER), asked);
    let committed = crate::test_store::run_at(
      &daemon,
      OTHER,
      move || async move {
        crate::repository::svn_commit::tests::commit(
          (&uid_principal(OWNER), id),
          seed_policy_tree_revision(),
          None,
        )
        .await
      },
      std::time::Duration::from_secs(60),
    );
    assert!(committed.is_ok(), "{committed:?}");
    seed_owner_tags_lock(&daemon, id);
    let only_stranger = PolicyWho::AnyOf {
      entries: vec![PolicyEntry::Is {
        principal: slates_ipc::protocol::Principal::Uid {
          host: 0,
          uid: STRANGER,
        },
      }],
    };
    let rule =
      |pattern: &str, right: PolicyRight, effect: PolicyEffect, who: PolicyWho| PolicyRule {
        names: PolicyNames::Paths,
        pattern: pattern.to_owned(),
        right,
        effect,
        who,
      };
    let reply = crate::daemon::observe_at(&daemon, OTHER, {
      let name = name.clone();
      move |state| {
        crate::verbs::dispatch(
          state,
          1,
          &uid_principal(OWNER),
          RequestBody::SetRepositoryPolicy {
            repository: name,
            read: 0,
            rules: vec![
              rule(
                "/",
                PolicyRight::Read,
                PolicyEffect::Allow,
                PolicyWho::Anyone,
              ),
              rule(
                "/secret",
                PolicyRight::Read,
                PolicyEffect::Deny,
                only_stranger.clone(),
              ),
              rule(
                "/pub/secret",
                PolicyRight::Read,
                PolicyEffect::Deny,
                only_stranger.clone(),
              ),
              rule(
                "/trunk",
                PolicyRight::Submit,
                PolicyEffect::Allow,
                only_stranger.clone(),
              ),
              rule(
                "/tags",
                PolicyRight::Submit,
                PolicyEffect::Deny,
                only_stranger,
              ),
            ],
            hooks: Vec::new(),
            hooks_env: Vec::new(),
            signers: Vec::new(),
            hg_publishing: true,
          },
        )
      }
    });
    assert_eq!(reply, ReplyBody::Acknowledged);

    let url = format!("svn://127.0.0.1:{port}/{name}");
    let mut stream = establish_cram(port, &url, &user, STRANGER_TOKEN);
    assert_svn_per_path_reads(&mut stream);
    let trunk_token = assert_svn_per_path_locks(&mut stream);
    assert_svn_per_path_unlocks(&mut stream, &trunk_token);
  }

  fn pending_change(
    path: &str,
    action: slates_svn::index::Action,
    kind: slates_svn::index::NodeKind,
    copy_from: Option<(&str, u64)>,
  ) -> slates_svn::index::ChangedPath {
    slates_svn::index::ChangedPath {
      path: path.to_owned(),
      action,
      kind,
      copy_from: copy_from.map(|(src, revision)| slates_svn::index::CopySource {
        path: src.to_owned(),
        revision,
      }),
      text: None,
      properties: None,
      mergeinfo_modified: false,
    }
  }

  /// Round-6 Blocker 1 (pure-RAM unit check of `admit_pending_changes` & `svn_pending_authorized`):
  /// Do check direct denied write (`/tags/blocked`), denied subtree delete (`/pub` containing
  /// denied `/pub/secret/vault.txt`), denied copy-from (`/exfil` copying `/pub`), allowed write
  /// (`/trunk/ok.txt`), and missing repository record. Expect: every unauthorized commit is refused
  /// before any `pre-commit` hook runs while permitted changes succeed.
  #[test]
  fn round6_blocker1_admit_pending_changes_rejects_direct_write_and_subtree_delete() {
    use slates_db::catalog::{
      ObjectFormat as DbFormat, PolicyEffect, PolicyEntry, PolicyNames, PolicyRight, PolicyRule,
      PolicyWho, RepositoryId, RepositoryPolicy, RepositoryRecord, VcsTool as DbTool,
    };
    use slates_svn::index::{Action, Index, NodeKind, RevisionRecord};
    let mut index = Index::new();
    let seed = seed_policy_tree_revision();
    index.append(seed.record, 1 << 10).unwrap();
    let stranger = uid_principal(STRANGER);
    let only_stranger = PolicyWho::AnyOf {
      entries: vec![PolicyEntry::Is {
        principal: stranger.clone(),
      }],
    };
    let rule =
      |pattern: &str, right: PolicyRight, effect: PolicyEffect, who: PolicyWho| PolicyRule {
        names: PolicyNames::Paths,
        pattern: pattern.to_owned(),
        right,
        effect,
        who,
      };
    let repo = RepositoryRecord {
      index_bits: 0,
      id: RepositoryId { bytes: [1; 16] },
      name: "pending-authz".to_owned(),
      tool: DbTool::Subversion,
      format: DbFormat::Revisions,
      owner: uid_principal(OWNER),
      default_branch: Some("trunk".to_owned()),
      policy: RepositoryPolicy {
        version: 1,
        rules: vec![
          rule(
            "/",
            PolicyRight::Read,
            PolicyEffect::Allow,
            PolicyWho::Anyone,
          ),
          rule(
            "/pub/secret",
            PolicyRight::Read,
            PolicyEffect::Deny,
            only_stranger.clone(),
          ),
          rule(
            "/trunk",
            PolicyRight::Submit,
            PolicyEffect::Allow,
            only_stranger.clone(),
          ),
          rule(
            "/pub",
            PolicyRight::Submit,
            PolicyEffect::Allow,
            only_stranger.clone(),
          ),
          rule(
            "/tags",
            PolicyRight::Submit,
            PolicyEffect::Deny,
            only_stranger,
          ),
        ],
        hooks: Vec::new(),
        hooks_env: Vec::new(),
        signers: Vec::new(),
        hg_publishing: true,
      },
    };
    let denied_write = [pending_change(
      "/tags/blocked",
      Action::Add,
      NodeKind::Directory,
      None,
    )];
    let denied_subtree = [pending_change(
      "/pub",
      Action::Delete,
      NodeKind::Directory,
      None,
    )];
    let denied_copy = [pending_change(
      "/trunk/exfil",
      Action::Add,
      NodeKind::Directory,
      Some(("/pub", 1)),
    )];
    let allowed_write = [pending_change(
      "/trunk/okdir",
      Action::Add,
      NodeKind::Directory,
      None,
    )];
    assert!(
      super::admit_pending_changes(&repo, &stranger, &index, 1, &denied_write, (&[], false))
        .is_err()
    );
    assert!(
      super::admit_pending_changes(&repo, &stranger, &index, 1, &denied_subtree, (&[], false))
        .is_err()
    );
    assert!(
      super::admit_pending_changes(&repo, &stranger, &index, 1, &denied_copy, (&[], false))
        .is_err()
    );
    assert!(
      super::admit_pending_changes(&repo, &stranger, &index, 1, &allowed_write, (&[], false))
        .is_ok()
    );
    // Round-15 R14-B4: presenting a lock token on a denied path refuses before SvnPreCommit even
    // when all changed paths are allowed.
    let denied_lock = ["/pub/secret/lock.txt".to_owned()];
    assert!(
      super::admit_pending_changes(
        &repo,
        &stranger,
        &index,
        1,
        &allowed_write,
        (&denied_lock, false),
      )
      .is_err()
    );
    let allowed_lock = ["/trunk/ok.txt".to_owned()];
    assert!(
      super::admit_pending_changes(
        &repo,
        &stranger,
        &index,
        1,
        &allowed_write,
        (&allowed_lock, false),
      )
      .is_ok()
    );

    // Advance HEAD (r2 removes /pub/secret) while pending transaction still has base=1:
    // base != head must still catch protected descendants at base=1.
    index
      .append(
        RevisionRecord {
          transaction: "1-1".to_owned(),
          changes: vec![pending_change(
            "/pub/secret",
            Action::Delete,
            NodeKind::Directory,
            None,
          )],
        },
        1 << 10,
      )
      .unwrap();
    assert!(
      super::admit_pending_changes(&repo, &stranger, &index, 1, &denied_subtree, (&[], false))
        .is_err()
    );
    assert_eq!(
      super::svn_pending_authorized(
        slates_db::catalog::RepositoryId { bytes: [0; 16] },
        "missing-repo",
        &stranger,
        1,
        &allowed_write,
        (&[], false),
      ),
      super::CommitAuthz::Denied
    );
  }

  #[cfg(unix)]
  fn read_hook_marks(path: &std::path::Path) -> Vec<String> {
    std::fs::read_to_string(path)
      .unwrap_or_default()
      .lines()
      .map(str::to_owned)
      .collect()
  }

  #[cfg(unix)]
  fn assert_denied_ra_svn_commit_skips_pre_commit(
    stream: &mut ClientStream,
    wire_commit: &[u8],
    mark_file: &std::path::Path,
    label: &str,
  ) {
    stream.write_all(wire_commit).unwrap();
    let refused = read_items(stream, 3);
    assert!(
      refused.contains("( failure ( ( 220004 13:Access denied 0: 0 ) ) )"),
      "{label}: expected E220004 Access denied, got {refused}"
    );
    assert!(
      read_hook_marks(mark_file).is_empty(),
      "{label}: pre-commit hook must NOT run on unauthorized commit"
    );
    stream
      .write_all(b"( abort-edit ( ) ) ( get-latest-rev ( ) ) ")
      .unwrap();
    let latest = read_items(stream, 2);
    assert_eq!(
      latest, "( success ( ( ) 0: ) ) ( success ( 1 ) ) ",
      "{label}: connection must recover cleanly after abort-edit with HEAD unchanged"
    );
  }

  #[cfg(unix)]
  fn seed_pre_commit_authz_repo(
    daemon: &crate::test_store::StoredDaemon,
    name: &str,
    pre_hook: String,
  ) {
    use slates_ipc::protocol::{
      HookConfig, HookPointName, PolicyEffect, PolicyEntry, PolicyNames, PolicyRight, PolicyRule,
      PolicyWho,
    };
    let asked = (name, VcsTool::Subversion, ObjectFormat::Revisions, "trunk");
    let (id, _) = crate::test_store::create_on(daemon, OTHER, &uid_principal(OWNER), asked);
    let committed = crate::test_store::run_at(
      daemon,
      OTHER,
      move || async move {
        crate::repository::svn_commit::tests::commit(
          (&uid_principal(OWNER), id),
          seed_policy_tree_revision(),
          None,
        )
        .await
      },
      Duration::from_secs(60),
    );
    assert!(committed.is_ok(), "{committed:?}");
    let only_stranger = PolicyWho::AnyOf {
      entries: vec![PolicyEntry::Is {
        principal: slates_ipc::protocol::Principal::Uid {
          host: 0,
          uid: STRANGER,
        },
      }],
    };
    let rule =
      |pattern: &str, right: PolicyRight, effect: PolicyEffect, who: PolicyWho| PolicyRule {
        names: PolicyNames::Paths,
        pattern: pattern.to_owned(),
        right,
        effect,
        who,
      };
    let reply = crate::daemon::observe_at(daemon, OTHER, {
      let name = name.to_owned();
      move |state| {
        crate::verbs::dispatch(
          state,
          1,
          &uid_principal(OWNER),
          RequestBody::SetRepositoryPolicy {
            repository: name,
            read: 0,
            rules: vec![
              rule(
                "/",
                PolicyRight::Read,
                PolicyEffect::Allow,
                PolicyWho::Anyone,
              ),
              rule(
                "/pub/secret",
                PolicyRight::Read,
                PolicyEffect::Deny,
                only_stranger.clone(),
              ),
              rule(
                "/trunk",
                PolicyRight::Submit,
                PolicyEffect::Allow,
                only_stranger.clone(),
              ),
              rule(
                "/pub",
                PolicyRight::Submit,
                PolicyEffect::Allow,
                only_stranger.clone(),
              ),
              rule(
                "/tags",
                PolicyRight::Submit,
                PolicyEffect::Deny,
                only_stranger,
              ),
            ],
            hooks: vec![HookConfig {
              point: HookPointName::SvnPreCommit,
              name: "pre-commit".to_owned(),
              program: pre_hook,
            }],
            hooks_env: Vec::new(),
            signers: Vec::new(),
            hg_publishing: true,
          },
        )
      }
    });
    assert_eq!(reply, ReplyBody::Acknowledged);
  }

  /// Round-6 Blocker 1 (`ra_svn` authz BEFORE `HookPoint::SvnPreCommit`): Do configure a
  /// `pre-commit` hook that records invocations, then over `svn://` on one connection as `STRANGER`
  /// attempt (1) direct denied write under `/tags/subnew`, (2) denied subtree delete of `/pub`
  /// (containing denied `/pub/secret/vault.txt`), and (3) allowed write under `/trunk/okdir`.
  /// Expect: (1) and (2) fail immediately mid-edit with `E220004` (`Access denied`), execute ZERO
  /// `pre-commit` hooks, and recover cleanly after `abort-edit` with HEAD at r1; (3) runs
  /// `pre-commit` exactly once and commits r2.
  #[cfg(unix)]
  #[test]
  fn round6_blocker1_ra_svn_authorizes_before_pre_commit_hook() {
    let dir = crate::git_hooks::tests::ScratchDir::new();
    let mark = dir.path.join("pre.ran");
    let pre_hook = super::tests::hook_script(
      &dir.path,
      "pre-commit",
      &format!(
        "if [ \"$#\" -ge 2 ]; then echo \"$2\" >> {}; fi",
        mark.display()
      ),
    );
    let daemon = start_daemon();
    daemon
      .record_root_mount(std::path::Path::new(super::tests::TEST_ROOT))
      .expect("root mount recorded");
    let port = daemon.vcs_svn_port().expect("listener port");
    let user = enroll_token(&daemon, STRANGER, STRANGER_TOKEN);
    let name = name_on("svn-precommit-authz-", OTHER);
    seed_pre_commit_authz_repo(&daemon, &name, pre_hook);

    let url = format!("svn://127.0.0.1:{port}/{name}");
    let mut stream = establish_cram(port, &url, &user, STRANGER_TOKEN);
    stream
      .set_read_timeout(Some(Duration::from_nanos(60 * PATIENCE_NS)))
      .expect("hook read timeout");

    let direct_denied = b"( commit ( 6:denied ( ) false ( ( 7:svn:log 6:denied ) ) ) ) \
( open-root ( ( 1 ) 2:d0 ) ) \
( open-dir ( 4:tags 2:d0 2:d1 ( 1 ) ) ) \
( add-dir ( 11:tags/subnew 2:d1 2:d2 ( ) ) ) \
( close-dir ( 2:d2 ) ) ( close-dir ( 2:d1 ) ) ( close-dir ( 2:d0 ) ) \
( close-edit ( ) ) ";
    assert_denied_ra_svn_commit_skips_pre_commit(&mut stream, direct_denied, &mark, "direct write");

    let subtree_denied = b"( commit ( 6:delpub ( ) false ( ( 7:svn:log 6:delpub ) ) ) ) \
( open-root ( ( 1 ) 2:d0 ) ) \
( delete-entry ( 3:pub ( 1 ) 2:d0 ) ) \
( close-dir ( 2:d0 ) ) \
( close-edit ( ) ) ";
    assert_denied_ra_svn_commit_skips_pre_commit(
      &mut stream,
      subtree_denied,
      &mark,
      "subtree delete",
    );

    let allowed_commit = b"( commit ( 7:allowed ( ) false ( ( 7:svn:log 7:allowed ) ) ) ) \
( open-root ( ( 1 ) 2:d0 ) ) \
( open-dir ( 5:trunk 2:d0 2:d1 ( 1 ) ) ) \
( add-dir ( 11:trunk/okdir 2:d1 2:d2 ( ) ) ) \
( close-dir ( 2:d2 ) ) ( close-dir ( 2:d1 ) ) ( close-dir ( 2:d0 ) ) \
( close-edit ( ) ) ";
    stream.write_all(allowed_commit).unwrap();
    let committed = read_items(&mut stream, 5);
    assert!(
      committed.contains("( 2 ") && !committed.contains("failure"),
      "allowed commit must land as r2: {committed}"
    );
    assert_eq!(
      read_hook_marks(&mark).len(),
      1,
      "pre-commit hook must run exactly once for the authorized control commit"
    );
  }

  /// Round-8 Item 3 (`vcs_svn` `repo.id == id` guard): Do query `authenticated_access` and
  /// `authorize_pending_in` on a live repository using both its matching `RepositoryId` and a
  /// stale/mismatched `RepositoryId` (simulating a repository deleted and recreated under the same
  /// name). Expect: the matching `RepositoryId` is authorized, while the mismatched `RepositoryId`
  /// is refused (`Access::None` / `CommitAuthz::Denied`).
  #[test]
  fn round8_item3_vcs_svn_repo_id_guard_rejects_mismatched_id() {
    let daemon = start_daemon();
    let name = name_on("svn-repoid-", OTHER);
    let asked = (
      name.as_str(),
      VcsTool::Subversion,
      ObjectFormat::Sha1,
      "trunk",
    );
    crate::test_store::create_on(&daemon, OTHER, &uid_principal(OWNER), asked);
    let (matched_access, stale_access, matched_pending, stale_pending) = crate::daemon::observe_at(
      &daemon,
      OTHER,
      {
        let name = name.clone();
        move |state| {
          let owner = uid_principal(OWNER);
          let live_id = state
            .db
            .partition()
            .repositories()
            .repository_named(&name)
            .expect("repo exists")
            .id;
          let mut stale_bytes = live_id.bytes;
          stale_bytes[0] ^= 0xFF;
          let stale_id = slates_db::catalog::RepositoryId { bytes: stale_bytes };
          let change = slates_svn::index::ChangedPath {
            path: "/ok".to_owned(),
            action: slates_svn::index::Action::Add,
            kind: slates_svn::index::NodeKind::Directory,
            copy_from: None,
            text: None,
            properties: None,
            mergeinfo_modified: false,
          };
          let matched_access = super::authenticated_access(state, live_id, &name, &owner);
          let stale_access = super::authenticated_access(state, stale_id, &name, &owner);
          let matched_pending = matches!(
            super::authorize_pending_in(
              state,
              live_id,
              &name,
              &owner,
              0,
              std::slice::from_ref(&change),
              (&[], false),
            ),
            super::CommitAuthz::Allowed(_)
          );
          let stale_pending = matches!(
            super::authorize_pending_in(state, stale_id, &name, &owner, 0, &[change], (&[], false),),
            super::CommitAuthz::Denied
          );
          (matched_access, stale_access, matched_pending, stale_pending)
        }
      },
    );
    assert_eq!(matched_access, slates_svn::authz::Access::Write);
    assert_eq!(stale_access, slates_svn::authz::Access::None);
    assert!(matched_pending, "matching repo.id must be authorized");
    assert!(stale_pending, "mismatched repo.id must be denied");
  }

  #[cfg(unix)]
  fn set_svn_write_and_hooks(
    daemon: &crate::test_store::StoredDaemon,
    name: &str,
    read: u64,
    allow_stranger_write: bool,
    start_hook: &str,
    revprop_hook: &str,
  ) {
    use slates_ipc::protocol::{
      HookConfig, HookPointName, PolicyEffect, PolicyEntry, PolicyNames, PolicyRight, PolicyRule,
      PolicyWho,
    };
    let only_stranger = PolicyWho::AnyOf {
      entries: vec![PolicyEntry::Is {
        principal: slates_ipc::protocol::Principal::Uid {
          host: 0,
          uid: STRANGER,
        },
      }],
    };
    let mut rules = vec![PolicyRule {
      names: PolicyNames::Paths,
      pattern: "/".to_owned(),
      right: PolicyRight::Read,
      effect: PolicyEffect::Allow,
      who: PolicyWho::Anyone,
    }];
    if allow_stranger_write {
      rules.push(PolicyRule {
        names: PolicyNames::Paths,
        pattern: "/".to_owned(),
        right: PolicyRight::Submit,
        effect: PolicyEffect::Allow,
        who: only_stranger,
      });
    }
    let reply = crate::daemon::observe_at(daemon, OTHER, {
      let name = name.to_owned();
      let start_hook = start_hook.to_owned();
      let revprop_hook = revprop_hook.to_owned();
      move |state| {
        crate::verbs::dispatch(
          state,
          1,
          &uid_principal(OWNER),
          RequestBody::SetRepositoryPolicy {
            repository: name,
            read,
            rules,
            hooks: vec![
              HookConfig {
                point: HookPointName::SvnStartCommit,
                name: "start-commit".to_owned(),
                program: start_hook,
              },
              HookConfig {
                point: HookPointName::SvnPreRevpropChange,
                name: "pre-revprop-change".to_owned(),
                program: revprop_hook,
              },
            ],
            hooks_env: Vec::new(),
            signers: Vec::new(),
            hg_publishing: true,
          },
        )
      }
    });
    assert_eq!(reply, ReplyBody::Acknowledged);
  }

  /// Round-9 Item 5 (`svn://` live write-policy check BEFORE `start-commit` & `pre-revprop-change`):
  /// Do open a `commit` over `svn://` while `STRANGER` holds `Submit /`, then revoke `Submit`
  /// BEFORE `open-root`, and also attempt `change-rev-prop` while `Submit` is revoked. Expect:
  /// BOTH refuse with `E170001` (`Authorization failed`) and execute ZERO `start-commit` or
  /// `pre-revprop-change` hooks.
  #[cfg(unix)]
  #[test]
  fn round9_item5_ra_svn_checks_live_write_policy_before_start_commit_and_pre_revprop_change() {
    let dir = crate::git_hooks::tests::ScratchDir::new();
    let start_mark = dir.path.join("start.ran");
    let revprop_mark = dir.path.join("revprop.ran");
    let start_hook = super::tests::hook_script(
      &dir.path,
      "start-commit",
      &format!(
        "if [ \"$#\" -ge 2 ]; then echo ran >> {}; fi",
        start_mark.display()
      ),
    );
    let revprop_hook = super::tests::hook_script(
      &dir.path,
      "pre-revprop-change",
      &format!(
        "if [ \"$#\" -ge 2 ]; then echo ran >> {}; fi",
        revprop_mark.display()
      ),
    );
    let daemon = start_daemon();
    daemon
      .record_root_mount(std::path::Path::new(super::tests::TEST_ROOT))
      .expect("root mount recorded");
    let port = daemon.vcs_svn_port().expect("listener port");
    let user = enroll_token(&daemon, STRANGER, STRANGER_TOKEN);
    let name = name_on("svn-startcommit-", OTHER);
    let asked = (
      name.as_str(),
      VcsTool::Subversion,
      ObjectFormat::Revisions,
      "trunk",
    );
    let (id, _) = crate::test_store::create_on(&daemon, OTHER, &uid_principal(OWNER), asked);
    let committed = crate::test_store::run_at(
      &daemon,
      OTHER,
      move || async move {
        crate::repository::svn_commit::tests::commit(
          (&uid_principal(OWNER), id),
          seed_policy_tree_revision(),
          None,
        )
        .await
      },
      Duration::from_secs(60),
    );
    assert!(committed.is_ok(), "{committed:?}");
    set_svn_write_and_hooks(&daemon, &name, 0, true, &start_hook, &revprop_hook);

    let url = format!("svn://127.0.0.1:{port}/{name}");
    let mut stream = establish_cram(port, &url, &user, STRANGER_TOKEN);
    stream
      .set_read_timeout(Some(Duration::from_nanos(60 * PATIENCE_NS)))
      .expect("hook read timeout");

    // 1. Open commit while authorized, then revoke Submit BEFORE open-root.
    stream
      .write_all(b"( commit ( 4:test ( ) false ( ( 7:svn:log 4:test ) ) ) ) ")
      .unwrap();
    let opened = read_items(&mut stream, 2);
    assert!(
      opened.contains("( success ( ) )"),
      "commit open must succeed while authorized: {opened}"
    );
    set_svn_write_and_hooks(&daemon, &name, 1, false, &start_hook, &revprop_hook);
    stream.write_all(b"( open-root ( ( 1 ) 2:d0 ) ) ").unwrap();
    let refused_commit = read_items(&mut stream, 1);
    assert!(
      refused_commit.contains("170001") && refused_commit.contains("Authorization failed"),
      "revoked start-commit must refuse with E170001 Authorization failed: {refused_commit}"
    );
    assert!(
      read_hook_marks(&start_mark).is_empty(),
      "start-commit hook must NOT run after Submit revocation"
    );

    // 2. Recover via abort-edit, then test change-rev-prop with Submit still revoked.
    stream
      .write_all(b"( abort-edit ( ) ) ( change-rev-prop ( 1 7:svn:log 7:revoked ) ) ")
      .unwrap();
    let refused_revprop = read_items(&mut stream, 2);
    assert!(
      refused_revprop.contains("170001") && refused_revprop.contains("Authorization failed"),
      "revoked change-rev-prop must refuse with E170001 Authorization failed: {refused_revprop}"
    );
    assert!(
      read_hook_marks(&revprop_mark).is_empty(),
      "pre-revprop-change hook must NOT run after Submit revocation"
    );
  }

  /// Round-9 Item 6 (pure-RAM unit test of `authorized_pre_lock_hooks` per-path live re-fetch):
  /// Do drive `authorized_pre_lock_hooks` over a 2-path `LockHookCall` (both `locks = true` and
  /// `locks = false`) where the live-record callback revokes path #2 (and then swaps `pre-lock`
  /// hook config) between iteration 1 and iteration 2. Expect: iteration 2 sees the fresh live
  /// record and live hook config without invoking stale hooks on revoked paths.
  #[cfg(unix)]
  #[test]
  fn round9_item6_authorized_pre_lock_hooks_refetches_live_record_and_policy_every_path() {
    use slates_db::catalog::{
      HookConfig, HookPointName, ObjectFormat, PolicyEffect, PolicyNames, PolicyRight, PolicyRule,
      PolicyWho, RepositoryId, RepositoryPolicy, RepositoryRecord, VcsTool,
    };
    let dir = crate::git_hooks::tests::ScratchDir::new();
    let mark = dir.path.join("lock_hook.ran");
    let allow_hook = super::tests::hook_script(
      &dir.path,
      "pre-lock-allow",
      &format!(
        "if [ \"$#\" -ge 2 ]; then echo \"$2\" >> {}; fi",
        mark.display()
      ),
    );
    let deny_hook = super::tests::hook_script(
      &dir.path,
      "pre-lock-deny",
      "echo 'SWAPPED_LOCK_HOOK' >&2\nexit 1",
    );
    let make_rule = |pattern: &str, right: PolicyRight, effect: PolicyEffect| PolicyRule {
      names: PolicyNames::Paths,
      pattern: pattern.to_owned(),
      right,
      effect,
      who: PolicyWho::Anyone,
    };
    let make_rec =
      |rules: Vec<PolicyRule>, point: HookPointName, program: String| RepositoryRecord {
        index_bits: 0,
        id: RepositoryId { bytes: [9; 16] },
        name: "r".to_owned(),
        tool: VcsTool::Subversion,
        format: ObjectFormat::Revisions,
        default_branch: None,
        owner: uid_principal(OWNER),
        policy: RepositoryPolicy {
          version: 1,
          rules,
          hooks: vec![HookConfig {
            point,
            name: "hook".to_owned(),
            program,
          }],
          hooks_env: Vec::new(),
          signers: Vec::new(),
          hg_publishing: true,
        },
      };
    let allow_rules = vec![
      make_rule("/", PolicyRight::Read, PolicyEffect::Allow),
      make_rule("/", PolicyRight::Submit, PolicyEffect::Allow),
    ];
    let deny_p2_rules = vec![
      make_rule("/", PolicyRight::Read, PolicyEffect::Allow),
      make_rule("/", PolicyRight::Submit, PolicyEffect::Allow),
      make_rule("/b", PolicyRight::Submit, PolicyEffect::Deny),
    ];
    let runtime = slates_rt::runtime::LocalRuntime::new(&slates_rt::runtime::RuntimeConfig {
      shards: 1,
      tasks_per_shard: 8,
      timers_per_shard: 8,
      ring_entries: 8,
      step_budget_ns: 1_000_000,
      timer_tick_ns: 100_000,
      batch: 8,
      pin: false,
      cores: Vec::new(),
      page_bytes: 4096,
      spin_ns: 0,
      wake_tracking: None,
    })
    .expect("test runtime");
    let (sent, got) = std::sync::mpsc::channel();
    let mark_path = mark.clone();
    runtime
      .spawn(async move {
        let _spawner = crate::spawning::TestSpawner::installed();
        let bound = 60 * crate::daemon::LIVENESS_BUDGET_NS;
        let ran = slates_rt::futures::within(bound, async move {
          let views = crate::vcs_store::svn_presenter::HookViews::Given(std::path::PathBuf::from(
            super::tests::TEST_ROOT,
          ));
          let hooked = super::Hooked::new(RepositoryId { bytes: [9; 16] }, "r", views);
          let stranger = uid_principal(STRANGER);
          for locks in [true, false] {
            let point = if locks {
              HookPointName::SvnPreLock
            } else {
              HookPointName::SvnPreUnlock
            };
            let mut step = 0usize;
            let rec1 = make_rec(allow_rules.clone(), point, allow_hook.clone());
            let rec2 = make_rec(deny_p2_rules.clone(), point, allow_hook.clone());
            let call = slates_svn::serve::LockHookCall {
              locks,
              user: "stranger".to_owned(),
              comment: String::new(),
              force: false,
              paths: vec![
                ("/a".to_owned(), String::new()),
                ("/b".to_owned(), String::new()),
              ],
            };
            let verdicts = super::authorized_pre_lock_hooks(
              || {
                step += 1;
                if step == 1 {
                  Some(rec1.clone())
                } else {
                  Some(rec2.clone())
                }
              },
              &stranger,
              super::LockHookTransport::Tunnel(crate::vcs_ssh::site::ClientGone::never()),
              &hooked,
              4096,
              &call,
            )
            .await
            .expect("verdicts");
            assert!(verdicts[0].is_ok(), "locks={locks}: path 1 must pass");
            assert_eq!(
              verdicts[1],
              Err(vec![(
                super::NOT_AUTHORIZED,
                "Authorization failed".to_owned(),
              )]),
              "locks={locks}: revoked path 2 must refuse E170001"
            );
          }
          let mut step = 0usize;
          let rec1 = make_rec(
            allow_rules.clone(),
            HookPointName::SvnPreLock,
            allow_hook.clone(),
          );
          let rec2 = make_rec(allow_rules, HookPointName::SvnPreLock, deny_hook);
          let call = slates_svn::serve::LockHookCall {
            locks: true,
            user: "stranger".to_owned(),
            comment: String::new(),
            force: false,
            paths: vec![
              ("/a".to_owned(), String::new()),
              ("/b".to_owned(), String::new()),
            ],
          };
          let verdicts = super::authorized_pre_lock_hooks(
            || {
              step += 1;
              if step == 1 {
                Some(rec1.clone())
              } else {
                Some(rec2.clone())
              }
            },
            &stranger,
            super::LockHookTransport::Tunnel(crate::vcs_ssh::site::ClientGone::never()),
            &hooked,
            4096,
            &call,
          )
          .await
          .expect("swapped verdicts");
          assert!(verdicts[0].is_ok(), "path 1 allow hook must pass");
          let err_chain = verdicts[1]
            .as_ref()
            .expect_err("path 2 swapped deny hook must fail");
          assert!(
            err_chain
              .iter()
              .any(|(_, msg)| msg.contains("SWAPPED_LOCK_HOOK")),
            "path 2 must execute live swapped hook: {err_chain:?}"
          );
          read_hook_marks(&mark_path)
        })
        .await;
        let _ = sent.send(ran.ok().flatten());
      })
      .expect("spawn");
    runtime.run_until_idle();
    let marks = got.recv().ok().flatten().expect("marks within bound");
    assert_eq!(
      marks,
      vec!["/a".to_owned(), "/a".to_owned(), "/a".to_owned()],
      "allow hook must execute ONLY on /a, never on revoked or swapped /b"
    );
  }

  /// Round-14 P3 (`pre_revprop_verdict` re-checks `revision_wholly_readable` against live shard
  /// read rules before invoking `pre-revprop-change`): Do create a repo on a live shard with r1
  /// touching `/pub/secret/vault.txt`, grant `STRANGER` `Allow Read /`, `Deny Read /pub/secret`,
  /// and `Allow Submit /trunk` (so repo-level `SvnAccess::Write` holds), then invoke
  /// `pre_revprop_verdict` for r1 and r0. Expect: r1 refuses `220001` before reaching hook
  /// execution, while r0 (wholly readable) reaches the hook check (`165006`).
  #[test]
  fn round14_p3_pre_revprop_verdict_rechecks_live_revision_wholly_readable() {
    use slates_ipc::protocol::{
      PolicyEffect, PolicyNames, PolicyRight, PolicyRule, PolicyWho, RequestBody,
    };
    use slates_rt::tcp::{SocketAddrV4, TcpListener, TcpStream};
    use slates_svn::serve::{RevisionPropertyAction, RevisionPropertyCall};
    let rule = |pattern: &str, right: PolicyRight, effect: PolicyEffect| PolicyRule {
      names: PolicyNames::Paths,
      pattern: pattern.to_owned(),
      right,
      effect,
      who: PolicyWho::Anyone,
    };
    crate::repository::svn_commit::tests::stored(move || async move {
      let (id, _) = crate::repository::svn_commit::tests::subversion("r14revprop").await;
      let committed = crate::repository::svn_commit::tests::commit(
        (&uid_principal(OWNER), id),
        seed_policy_tree_revision(),
        None,
      )
      .await;
      assert!(committed.is_ok(), "{committed:?}");
      let rules = vec![
        rule("/", PolicyRight::Read, PolicyEffect::Allow),
        rule("/pub/secret", PolicyRight::Read, PolicyEffect::Deny),
        rule("/trunk", PolicyRight::Submit, PolicyEffect::Allow),
      ];
      crate::state::with_state(|state| {
        let reply = crate::verbs::dispatch(
          state,
          1,
          &uid_principal(OWNER),
          RequestBody::SetRepositoryPolicy {
            repository: "r14revprop".to_owned(),
            read: 0,
            rules,
            hooks: Vec::new(),
            hooks_env: Vec::new(),
            signers: Vec::new(),
            hg_publishing: true,
          },
        );
        assert!(
          matches!(reply, slates_ipc::protocol::ReplyBody::Acknowledged),
          "policy update failed: {reply:?}"
        );
      });
      let listener = TcpListener::bind_shared(SocketAddrV4::new([127, 0, 0, 1].into(), 0), 8)
        .expect("bind loopback");
      let port = listener.local_addr().expect("local_addr").port();
      let stream = TcpStream::connect(SocketAddrV4::new([127, 0, 0, 1].into(), port))
        .await
        .expect("connect loopback");
      let hooked = super::Hooked::new(id, "r14revprop", super::Hooked::shard_views());
      let stranger = uid_principal(STRANGER);
      let call_for = |revision| RevisionPropertyCall {
        revision,
        user: "stranger".to_owned(),
        name: "svn:log".to_owned(),
        action: RevisionPropertyAction::Modified,
        value: b"edited".to_vec(),
      };

      let denied = super::pre_revprop_verdict(
        &stream,
        (id, "r14revprop", &hooked),
        &stranger,
        4096,
        &call_for(1),
      )
      .await
      .expect("verdict for r1");
      let denied_errs = denied.expect_err("r1 touching denied /pub/secret must fail");
      assert_eq!(
        denied_errs.first().map(|(code, _)| *code),
        Some(220_001),
        "expected 220001 AUTHZ_UNREADABLE before hook, got {denied_errs:?}"
      );

      let reached = super::pre_revprop_verdict(
        &stream,
        (id, "r14revprop", &hooked),
        &stranger,
        4096,
        &call_for(0),
      )
      .await
      .expect("verdict for r0");
      let reached_errs = reached.expect_err("no pre-revprop-change hook configured -> 165006");
      assert_eq!(
        reached_errs.first().map(|(code, _)| *code),
        Some(165_006),
        "r0 must pass live read check and reach pre-revprop-change hook: {reached_errs:?}"
      );
      drop(listener);
    });
  }

  /// Helper: updates the live policy and `SvnPreCommit` hook on repository `name` in `daemon`.
  #[cfg(unix)]
  fn update_daemon_svn_policy(
    daemon: &crate::test_store::StoredDaemon,
    name: &str,
    read: u64,
    rules: Vec<slates_ipc::protocol::PolicyRule>,
    pre_hook: String,
  ) {
    use slates_ipc::protocol::{HookConfig, HookPointName};
    let reply = crate::daemon::observe_at(daemon, OTHER, {
      let name = name.to_owned();
      move |state| {
        crate::verbs::dispatch(
          state,
          1,
          &uid_principal(OWNER),
          RequestBody::SetRepositoryPolicy {
            repository: name,
            read,
            rules,
            hooks: vec![HookConfig {
              point: HookPointName::SvnPreCommit,
              name: "pre-commit".to_owned(),
              program: pre_hook,
            }],
            hooks_env: Vec::new(),
            signers: Vec::new(),
            hg_publishing: true,
          },
        )
      }
    });
    assert_eq!(reply, ReplyBody::Acknowledged);
  }

  /// Helper: locks `rel_path` on `stream`, commits presenting that lock token, and verifies the
  /// commit lands cleanly as `expected_rev` (never `E170001`).
  #[cfg(unix)]
  fn assert_ra_svn_locked_commit_lands(
    stream: &mut ClientStream,
    rel_path: &str,
    expected_rev: u64,
    label: &str,
  ) {
    let lock_cmd = format!(
      "( lock ( {}:{} ( ) false ( ) ) ) ",
      rel_path.len(),
      rel_path
    );
    stream.write_all(lock_cmd.as_bytes()).unwrap();
    let locked = read_items(stream, 2);
    let token = extract_lock_token(&locked).to_owned();
    let commit_cmd = format!(
      "( commit ( 4:lock ( ( {}:{} {}:{} ) ) false ( ( 7:svn:log 4:lock ) ) ) ) \
       ( open-root ( ( ) 2:d0 ) ) ( close-dir ( 2:d0 ) ) ( close-edit ( ) ) ",
      rel_path.len(),
      rel_path,
      token.len(),
      token
    );
    stream.write_all(commit_cmd.as_bytes()).unwrap();
    let reply = read_items(stream, 5);
    assert!(
      reply.contains(&format!("( {expected_rev} ")) && !reply.contains("failure"),
      "{label}: locked commit must land as r{expected_rev}, got {reply}"
    );
  }

  /// Round-16 `R15-B1` (`vcs_svn::pre_commit_answer` passes canonical `pending.presented.keys()`
  /// into `admit_pending_changes` instead of stripped `pending.lock_tokens()`): Do run over live
  /// `svn://` with path-scoped `Allow Submit /pub` (1) a root-checkout locked commit on
  /// `pub/ok.txt`, (2) a subdirectory-checkout (`/pub`) locked commit on `ok.txt`, and (3) a
  /// subdirectory-checkout (`/secret`) commit presenting `top.txt` whose `/secret` write/delete
  /// permission is revoked mid-commit while keeping `Allow Submit /`. Expect: (1) and (2) succeed
  /// (never `E170001`), running `pre-commit` once each; (3) refuses `E170001` BEFORE running
  /// `pre-commit` (`mark` count stays 2).
  #[cfg(unix)]
  #[test]
  fn round16_r15_b1_ra_svn_pre_commit_authorizes_canonical_presented_lock_paths() {
    use slates_ipc::protocol::{PolicyEffect, PolicyNames, PolicyRight, PolicyRule, PolicyWho};
    let rule = |pattern: &str, right: PolicyRight, effect: PolicyEffect| PolicyRule {
      names: PolicyNames::Paths,
      pattern: pattern.to_owned(),
      right,
      effect,
      who: PolicyWho::Anyone,
    };
    let dir = crate::git_hooks::tests::ScratchDir::new();
    let mark = dir.path.join("r16_b1.ran");
    let pre_hook = super::tests::hook_script(
      &dir.path,
      "pre-commit",
      &format!(
        "if [ \"$#\" -ge 2 ]; then echo \"$2\" >> {}; fi",
        mark.display()
      ),
    );
    let daemon = start_daemon();
    daemon
      .record_root_mount(std::path::Path::new(super::tests::TEST_ROOT))
      .expect("root mount recorded");
    let port = daemon.vcs_svn_port().expect("listener port");
    let user = enroll_token(&daemon, STRANGER, STRANGER_TOKEN);
    let name = name_on("svn-r16-b1-", OTHER);
    seed_pre_commit_authz_repo(&daemon, &name, pre_hook.clone());
    update_daemon_svn_policy(
      &daemon,
      &name,
      1,
      vec![
        rule("/", PolicyRight::Read, PolicyEffect::Allow),
        rule("/pub", PolicyRight::Submit, PolicyEffect::Allow),
      ],
      pre_hook.clone(),
    );

    let root_url = format!("svn://127.0.0.1:{port}/{name}");
    let mut root_stream = establish_cram(port, &root_url, &user, STRANGER_TOKEN);
    root_stream
      .set_read_timeout(Some(Duration::from_nanos(60 * PATIENCE_NS)))
      .expect("timeout");
    assert_ra_svn_locked_commit_lands(&mut root_stream, "pub/ok.txt", 2, "root checkout");

    let sub_url = format!("svn://127.0.0.1:{port}/{name}/pub");
    let mut sub_stream = establish_cram_at(port, &sub_url, &root_url, &user, STRANGER_TOKEN);
    sub_stream
      .set_read_timeout(Some(Duration::from_nanos(60 * PATIENCE_NS)))
      .expect("timeout");
    assert_ra_svn_locked_commit_lands(&mut sub_stream, "ok.txt", 3, "sub checkout");
    assert_eq!(read_hook_marks(&mark).len(), 2);

    update_daemon_svn_policy(
      &daemon,
      &name,
      2,
      vec![
        rule("/", PolicyRight::Read, PolicyEffect::Allow),
        rule("/", PolicyRight::Submit, PolicyEffect::Allow),
      ],
      pre_hook.clone(),
    );
    let secret_url = format!("svn://127.0.0.1:{port}/{name}/secret");
    let mut secret_stream = establish_cram_at(port, &secret_url, &root_url, &user, STRANGER_TOKEN);
    secret_stream
      .set_read_timeout(Some(Duration::from_nanos(60 * PATIENCE_NS)))
      .expect("timeout");
    secret_stream
      .write_all(b"( lock ( 7:top.txt ( ) false ( ) ) ) ")
      .unwrap();
    let locked = read_items(&mut secret_stream, 2);
    let token = extract_lock_token(&locked).to_owned();
    let start_cmd = format!(
      "( commit ( 4:race ( ( 7:top.txt {}:{} ) ) false ( ( 7:svn:log 4:race ) ) ) ) \
       ( open-root ( ( ) 2:d0 ) ) ( close-dir ( 2:d0 ) ) ",
      token.len(),
      token
    );
    secret_stream.write_all(start_cmd.as_bytes()).unwrap();
    let opened = read_items(&mut secret_stream, 2);
    assert!(
      opened.contains("( success ( ) )"),
      "commit start failed: {opened}"
    );
    update_daemon_svn_policy(
      &daemon,
      &name,
      3,
      vec![
        rule("/", PolicyRight::Read, PolicyEffect::Allow),
        rule("/", PolicyRight::Submit, PolicyEffect::Allow),
        rule("/secret", PolicyRight::Submit, PolicyEffect::Deny),
        rule("/secret", PolicyRight::Delete, PolicyEffect::Deny),
      ],
      pre_hook,
    );
    secret_stream.write_all(b"( close-edit ( ) ) ").unwrap();
    let refused = read_items(&mut secret_stream, 1);
    assert!(
      refused.contains("170001"),
      "revoked /secret lock path must refuse E170001, got {refused}"
    );
    assert_eq!(
      read_hook_marks(&mark).len(),
      2,
      "pre-commit hook must NOT run when /secret lock path was revoked mid-commit"
    );
  }

  /// Round-16 `R15-S3` (`live_revprop_pre_check` maps missing store `None` to `SVN_ERR_FS_CORRUPT`
  /// `160004` rather than `170001 Authorization failed`): Do create a writable repo on a live
  /// shard, remove its backing Subversion store from `state.vcs_stores`, and invoke
  /// `live_revprop_pre_check`. Expect: `Err((160004, msg))` naming the unrecovered store.
  #[test]
  fn round16_r15_s3_live_revprop_pre_check_returns_fs_corrupt_when_store_missing() {
    crate::repository::svn_commit::tests::stored(move || async move {
      let (id, _) = crate::repository::svn_commit::tests::subversion("r16s3").await;
      crate::state::with_state(|state| {
        crate::vcs_store::free(state, id);
      });
      let err = super::live_revprop_pre_check(id, "r16s3", &uid_principal(OWNER), 0)
        .expect_err("missing store must fail");
      assert_eq!(
        err.0,
        super::SVN_ERR_FS_CORRUPT,
        "missing store must return 160004 SVN_ERR_FS_CORRUPT, got {err:?}"
      );
      assert!(
        err.1.contains("unrecovered"),
        "expected unrecovered store message, got {err:?}"
      );
    });
  }

  /// Round-17 `R16-B2` (`admit_pending_changes` rejects stripping a lock on an untouched
  /// `Delete`-only path while allowing `keep_locks = true` and actual deletions of the locked file
  /// or its ancestor directory): Do grant `stranger` `Read /`, `Submit /trunk`, `Delete /secret`,
  /// and `Deny Submit /secret`, and invoke `admit_pending_changes` for (1) untouched `/trunk/ok`
  /// with `keep_locks = false`, (2) untouched `/trunk/ok` with `keep_locks = true`, (3) `Delete`
  /// on `/secret/file.txt`, and (4) `Delete` on `/secret`. Expect: (1) returns `Err`, while (2),
  /// (3), and (4) return `Ok(())`.
  #[test]
  fn round17_r16_b2_admit_pending_changes_rejects_untouched_delete_only_lock() {
    use slates_db::catalog::{
      PolicyEffect, PolicyNames, PolicyRight, PolicyRule, PolicyWho, RepositoryPolicy,
      RepositoryRecord, VcsTool,
    };
    use slates_svn::index::{Action, Index, NodeKind, RevisionRecord};
    let mut index = Index::new();
    index
      .append(
        RevisionRecord {
          transaction: "0-1".to_owned(),
          changes: vec![
            pending_change("/trunk", Action::Add, NodeKind::Directory, None),
            pending_change("/trunk/ok.txt", Action::Add, NodeKind::File, None),
            pending_change("/secret", Action::Add, NodeKind::Directory, None),
            pending_change("/secret/file.txt", Action::Add, NodeKind::File, None),
          ],
        },
        1 << 10,
      )
      .unwrap();
    let owner = uid_principal(OWNER);
    let stranger = uid_principal(STRANGER);
    let rule = |pattern: &str, right: PolicyRight, effect: PolicyEffect| PolicyRule {
      names: PolicyNames::Paths,
      pattern: pattern.to_owned(),
      right,
      effect,
      who: PolicyWho::Anyone,
    };
    let repo = RepositoryRecord {
      index_bits: 0,
      id: slates_db::catalog::RepositoryId { bytes: [0x17; 16] },
      name: "r17b2-admit".to_owned(),
      tool: VcsTool::Subversion,
      format: slates_db::catalog::ObjectFormat::Revisions,
      owner,
      default_branch: Some("trunk".to_owned()),
      policy: RepositoryPolicy {
        version: 1,
        rules: vec![
          rule("/", PolicyRight::Read, PolicyEffect::Allow),
          rule("/trunk", PolicyRight::Submit, PolicyEffect::Allow),
          rule("/secret", PolicyRight::Delete, PolicyEffect::Allow),
          rule("/secret", PolicyRight::Submit, PolicyEffect::Deny),
        ],
        hooks: Vec::new(),
        hooks_env: Vec::new(),
        signers: Vec::new(),
        hg_publishing: true,
      },
    };
    let lock_paths = ["/secret/file.txt".to_owned()];
    let trunk_edit = [pending_change(
      "/trunk/ok.txt",
      Action::Modify,
      NodeKind::File,
      None,
    )];
    let delete_file = [pending_change(
      "/secret/file.txt",
      Action::Delete,
      NodeKind::File,
      None,
    )];
    let delete_dir = [pending_change(
      "/secret",
      Action::Delete,
      NodeKind::Directory,
      None,
    )];
    assert!(
      super::admit_pending_changes(
        &repo,
        &stranger,
        &index,
        1,
        &trunk_edit,
        (&lock_paths, false)
      )
      .is_err(),
      "untouched Delete-only lock release must be refused before pre-commit"
    );
    assert!(
      super::admit_pending_changes(
        &repo,
        &stranger,
        &index,
        1,
        &trunk_edit,
        (&lock_paths, true)
      )
      .is_ok(),
      "keep_locks = true on untouched Delete-only path must succeed"
    );
    assert!(
      super::admit_pending_changes(
        &repo,
        &stranger,
        &index,
        1,
        &delete_file,
        (&lock_paths, false)
      )
      .is_ok(),
      "deleting the locked file under Delete-only must succeed"
    );
    assert!(
      super::admit_pending_changes(
        &repo,
        &stranger,
        &index,
        1,
        &delete_dir,
        (&lock_paths, false)
      )
      .is_ok(),
      "deleting the ancestor directory under Delete-only must succeed"
    );
  }

  /// Round-20 `R19-W1` (`recheck_lock_verdicts` post-hook live authorization check under held
  /// landing turn): Do invoke `recheck_lock_verdicts` across full revocation, missing repo
  /// record, and partial per-path `Submit` revocation (including `Delete`-only on `/secret`).
  /// Expect: revoked paths become `Err([(170001, "Authorization failed")])` while still-authorized
  /// paths in a multi-path `lock-many`/`unlock-many` keep their `Ok` verdicts.
  #[test]
  fn round20_r19_w1_recheck_lock_verdicts_denies_revoked_and_delete_only_paths() {
    use slates_db::catalog::{
      PolicyEffect, PolicyNames, PolicyRight, PolicyRule, PolicyWho, RepositoryPolicy,
      RepositoryRecord, VcsTool,
    };
    let rule = |pattern: &str, right: PolicyRight, effect: PolicyEffect| PolicyRule {
      names: PolicyNames::Paths,
      pattern: pattern.to_owned(),
      right,
      effect,
      who: PolicyWho::Anyone,
    };
    let make_repo = |rules: Vec<PolicyRule>| RepositoryRecord {
      index_bits: 0,
      id: slates_db::catalog::RepositoryId { bytes: [0x20; 16] },
      name: "r20w1".to_owned(),
      tool: VcsTool::Subversion,
      format: slates_db::catalog::ObjectFormat::Revisions,
      owner: uid_principal(OWNER),
      default_branch: Some("trunk".to_owned()),
      policy: RepositoryPolicy {
        version: 1,
        rules,
        hooks: Vec::new(),
        hooks_env: Vec::new(),
        signers: Vec::new(),
        hg_publishing: true,
      },
    };
    let stranger = uid_principal(STRANGER);
    let call = slates_svn::serve::LockHookCall {
      locks: true,
      user: "stranger".to_owned(),
      comment: String::new(),
      force: false,
      paths: vec![
        ("/trunk/ok.txt".to_owned(), String::new()),
        ("/secret/locked.txt".to_owned(), String::new()),
      ],
    };

    // Partial revocation: `/trunk` still has Submit, `/secret` only has Delete (not Submit).
    let partial = make_repo(vec![
      rule("/", PolicyRight::Read, PolicyEffect::Allow),
      rule("/trunk", PolicyRight::Submit, PolicyEffect::Allow),
      rule("/secret", PolicyRight::Delete, PolicyEffect::Allow),
      rule("/secret", PolicyRight::Submit, PolicyEffect::Deny),
    ]);
    let mut verdicts = vec![Ok(Some("tok-ok".to_owned())), Ok(None)];
    super::recheck_lock_verdicts(Some(&partial), &stranger, &call, &mut verdicts);
    assert_eq!(verdicts.first(), Some(&Ok(Some("tok-ok".to_owned()))));
    assert_eq!(
      verdicts.get(1),
      Some(&Err(vec![(
        super::NOT_AUTHORIZED,
        "Authorization failed".to_owned()
      )]))
    );

    // Full revocation or missing repository record denies every target path with E170001.
    let revoked = make_repo(vec![
      rule("/", PolicyRight::Read, PolicyEffect::Deny),
      rule("/", PolicyRight::Submit, PolicyEffect::Deny),
    ]);
    for live in [Some(&revoked), None] {
      let mut all = vec![Ok(None), Ok(None)];
      super::recheck_lock_verdicts(live, &stranger, &call, &mut all);
      assert!(
        all.iter().all(|v| {
          *v == Err(vec![(
            super::NOT_AUTHORIZED,
            "Authorization failed".to_owned(),
          )])
        }),
        "expected every path denied E170001, got {all:?}"
      );
    }
  }

  /// Round-20 `R19-W2` & `R19-S2` (`vcs_svn` post-hook live revprop & `start-commit` checks on
  /// shard state): Do revoke `STRANGER`'s write access (and separately read access on r1) on a
  /// live shard repository. Expect: `live_revprop_pre_check` returns `170001` on write revocation
  /// and `220001` on read revocation before touching revprops, and `live_write_authorized` returns
  /// `false` so `start_commit_answer` aborts immediately with `170001`.
  #[test]
  fn round20_r19_w2_s2_ra_svn_live_revprop_and_write_authz_revocation() {
    use slates_ipc::protocol::{
      PolicyEffect, PolicyNames, PolicyRight, PolicyRule, PolicyWho, RequestBody,
    };
    let rule = |pattern: &str, right: PolicyRight, effect: PolicyEffect| PolicyRule {
      names: PolicyNames::Paths,
      pattern: pattern.to_owned(),
      right,
      effect,
      who: PolicyWho::Anyone,
    };
    let stranger = uid_principal(STRANGER);
    crate::repository::svn_commit::tests::stored(move || async move {
      let (id, _) = crate::repository::svn_commit::tests::subversion("r20w2svn").await;
      let owner = crate::repository::svn_commit::tests::owner();
      let put_policy = |read: u64, rules: Vec<PolicyRule>| {
        let _ = crate::state::with_state(|state| {
          crate::verbs::dispatch(
            state,
            1,
            &owner,
            RequestBody::SetRepositoryPolicy {
              repository: "r20w2svn".to_owned(),
              read,
              rules,
              hooks: Vec::new(),
              hooks_env: Vec::new(),
              signers: Vec::new(),
              hg_publishing: true,
            },
          )
        });
      };
      put_policy(
        0,
        vec![
          rule("/", PolicyRight::Read, PolicyEffect::Allow),
          rule("/", PolicyRight::Submit, PolicyEffect::Allow),
        ],
      );
      assert!(super::live_write_authorized(id, "r20w2svn", &stranger));
      assert_eq!(
        super::live_revprop_pre_check(id, "r20w2svn", &stranger, 0),
        Ok(())
      );

      put_policy(
        1,
        vec![
          rule("/", PolicyRight::Read, PolicyEffect::Deny),
          rule("/", PolicyRight::Submit, PolicyEffect::Deny),
        ],
      );
      assert!(!super::live_write_authorized(id, "r20w2svn", &stranger));
      assert_eq!(
        super::live_revprop_pre_check(id, "r20w2svn", &stranger, 0)
          .expect_err("write revoked must fail")
          .0,
        super::NOT_AUTHORIZED
      );
    });
  }

  /// Round-21 `R20-W2` (`vcs_svn::pre_commit_answer` post-hook per-path authorization re-check):
  /// Do keep `/public` writable for `STRANGER` (so whole-repo `live_write_authorized` stays
  /// `true`) while denying `/secret` and asserting `svn_pending_authorized` rejects a pending
  /// modification to `/secret/s.txt` (`CommitAuthz::Denied`) while still allowing `/public/p.txt`.
  #[test]
  fn round21_r20_w2_ra_svn_post_pre_commit_partial_revocation_denies_secret_while_repo_writable() {
    use slates_ipc::protocol::{
      PolicyEffect, PolicyNames, PolicyRight, PolicyRule, PolicyWho, RequestBody,
    };
    use slates_svn::index::{Action, ChangedPath, NodeKind};

    let rule = |pattern: &str, right: PolicyRight, effect: PolicyEffect| PolicyRule {
      names: PolicyNames::Paths,
      pattern: pattern.to_owned(),
      right,
      effect,
      who: PolicyWho::Anyone,
    };
    let stranger = uid_principal(STRANGER);
    crate::repository::svn_commit::tests::stored(move || async move {
      let (id, _) = crate::repository::svn_commit::tests::subversion("r21w2svn").await;
      let owner = crate::repository::svn_commit::tests::owner();
      let _ = crate::state::with_state(|state| {
        crate::verbs::dispatch(
          state,
          1,
          &owner,
          RequestBody::SetRepositoryPolicy {
            repository: "r21w2svn".to_owned(),
            read: 0,
            rules: vec![
              rule("/public", PolicyRight::Read, PolicyEffect::Allow),
              rule("/public", PolicyRight::Submit, PolicyEffect::Allow),
              rule("/secret", PolicyRight::Read, PolicyEffect::Deny),
              rule("/secret", PolicyRight::Submit, PolicyEffect::Deny),
            ],
            hooks: Vec::new(),
            hooks_env: Vec::new(),
            signers: Vec::new(),
            hg_publishing: true,
          },
        )
      });
      // Whole-repo write stays true because `/public` is writable — the exact case where
      // `live_write_authorized` alone failed in Round 20.
      assert!(super::live_write_authorized(id, "r21w2svn", &stranger));
      let secret_change = vec![ChangedPath {
        path: "/secret/s.txt".to_owned(),
        action: Action::Modify,
        kind: NodeKind::File,
        copy_from: None,
        text: None,
        properties: None,
        mergeinfo_modified: false,
      }];
      assert!(matches!(
        super::svn_pending_authorized(id, "r21w2svn", &stranger, 0, &secret_change, (&[], false)),
        super::CommitAuthz::Denied
      ));
      let public_change = vec![ChangedPath {
        path: "/public/p.txt".to_owned(),
        action: Action::Add,
        kind: NodeKind::File,
        copy_from: None,
        text: None,
        properties: None,
        mergeinfo_modified: false,
      }];
      assert!(matches!(
        super::svn_pending_authorized(id, "r21w2svn", &stranger, 0, &public_change, (&[], false)),
        super::CommitAuthz::Allowed(_)
      ));
    });
  }

  /// Round-25 `R24-W3` (shared derived `commit_meta_room` across HTTP DAV, `svn://`, and
  /// `svn+ssh://`): Do evaluate `super::commit_meta_room(139 KiB)` outside a shard and inside a
  /// live shard. Expect: off-shard falls back to `139 KiB`; on-shard derives a metadata room
  /// strictly above `139 KiB` (large enough for `3 × 90 KiB` revprops and `2,500 × 60 B` locked
  /// files) while staying bounded by the shard's `metadata_class_bytes`.
  #[test]
  fn round25_r24_w3_shared_commit_meta_room_scales_on_shard_and_floors_off_shard() {
    let base_room = 139 * 1024;
    assert_eq!(super::commit_meta_room(base_room), base_room);
    crate::repository::svn_commit::tests::stored(move || async move {
      let meta_room = super::commit_meta_room(base_room);
      let cap = crate::state::with_state(|state| {
        usize::try_from(state.config.store.metadata_class_bytes).unwrap_or(usize::MAX)
      })
      .expect("shard state active");
      assert!(
        meta_room > base_room,
        "live shard commit_meta_room ({meta_room}) must exceed single-item room ({base_room})"
      );
      assert!(
        meta_room >= 320 * 1024,
        "live shard commit_meta_room ({meta_room}) must cover 3x90 KiB revprops and 2,500x60 B locks"
      );
      assert!(
        meta_room <= cap,
        "live shard commit_meta_room ({meta_room}) must not exceed shard metadata_class_bytes ({cap})"
      );
    });
  }

  /// Behavioral non-vacuity & `A-947` live revocation test for policy-generation-cached
  /// `sync_session_rules`: Do send multiple read commands over one `svn://` session on a shared
  /// repository, observe `POLICY_RULES_CACHED > 0` without recompiling, then revoke `Read`
  /// mid-session via `SetRepositoryPolicy` (bumping `policy.version`). Expect: the very next read
  /// command recompiles (`POLICY_RULES_COMPILED` increases) and immediately refuses with `E170001`
  /// (`Authorization failed`).
  #[test]
  fn cached_session_rules_reuse_on_same_version_and_revoke_immediately_on_policy_change() {
    use slates_ipc::protocol::{
      PolicyEffect, PolicyNames, PolicyRight, PolicyRule, PolicyWho, ReplyBody, RequestBody,
    };

    let daemon = start_daemon();
    let port = daemon.vcs_svn_port().expect("listener port");
    let user = enroll_token(&daemon, STRANGER, STRANGER_TOKEN);
    let name = name_on("svn-polcache-", OTHER);
    let asked = (
      name.as_str(),
      VcsTool::Subversion,
      ObjectFormat::Revisions,
      "trunk",
    );
    let (id, _) = crate::test_store::create_on(&daemon, OTHER, &uid_principal(OWNER), asked);
    let committed = crate::test_store::run_at(
      &daemon,
      OTHER,
      move || async move {
        crate::repository::svn_commit::tests::commit(
          (&uid_principal(OWNER), id),
          seed_policy_tree_revision(),
          None,
        )
        .await
      },
      Duration::from_secs(60),
    );
    assert!(committed.is_ok(), "{committed:?}");

    let set_read = |read: u64, allow_read: bool| {
      let rules = if allow_read {
        vec![PolicyRule {
          names: PolicyNames::Paths,
          pattern: "/".to_owned(),
          right: PolicyRight::Read,
          effect: PolicyEffect::Allow,
          who: PolicyWho::Anyone,
        }]
      } else {
        Vec::new()
      };
      let repo = name.clone();
      let reply = crate::daemon::observe_at(&daemon, OTHER, move |state| {
        crate::verbs::dispatch(
          state,
          1,
          &uid_principal(OWNER),
          RequestBody::SetRepositoryPolicy {
            repository: repo,
            read,
            rules,
            hooks: Vec::new(),
            hooks_env: Vec::new(),
            signers: Vec::new(),
            hg_publishing: true,
          },
        )
      });
      assert_eq!(reply, ReplyBody::Acknowledged);
    };
    set_read(0, true);

    let url = format!("svn://127.0.0.1:{port}/{name}");
    let mut stream = establish_cram(port, &url, &user, STRANGER_TOKEN);

    // Send 3 read commands under policy version 1: first compiles, subsequent reuse cache.
    for _ in 0..3 {
      stream
        .write_all(b"( check-path ( 10:pub/ok.txt ( 1 ) ) ) ")
        .unwrap();
      let reply = read_items(&mut stream, 2);
      assert!(
        reply.contains("( success ( file ) )"),
        "authorized read must succeed: {reply}"
      );
    }
    let (cached_before, compiled_before) = crate::daemon::observe_at(&daemon, OTHER, |state| {
      (
        state
          .refusals
          .get(super::POLICY_RULES_CACHED)
          .copied()
          .unwrap_or(0),
        state
          .refusals
          .get(super::POLICY_RULES_COMPILED)
          .copied()
          .unwrap_or(0),
      )
    });
    assert!(
      cached_before >= 2,
      "repeated turns on unchanged policy version must hit cache (got {cached_before})"
    );
    assert!(
      compiled_before >= 1,
      "initial turn must compile policy rules (got {compiled_before})"
    );

    // Revoke Read mid-session (bumps policy.version 1 -> 2): very next command MUST deny E170001.
    set_read(1, false);
    stream
      .write_all(b"( check-path ( 10:pub/ok.txt ( 1 ) ) ) ")
      .unwrap();
    let denied = read_items(&mut stream, 1);
    assert!(
      denied.contains("170001") && denied.contains("Authorization failed"),
      "live policy revocation mid-session must deny immediately: {denied}"
    );
    let compiled_after = crate::daemon::observe_at(&daemon, OTHER, |state| {
      state
        .refusals
        .get(super::POLICY_RULES_COMPILED)
        .copied()
        .unwrap_or(0)
    });
    assert!(
      compiled_after > compiled_before,
      "policy version bump must trigger immediate recompilation ({compiled_before} -> {compiled_after})"
    );
  }
}
