//! The version-control servers' HTTP edge on the daemon's runtime (A-625 part 2; §4.17.2 "Transports" item 1 and
//! "Pieces (git)" piece 8; §4.3, R6): a listener on the runtime's TCP, one connection a task, each driving
//! `slates-http-edge`'s engine (A-625 part 1) over its socket; every wait on a client learned per phase ([`waits`]); the
//! connections served at once and each request's room derived from the shard's budget ([`Bounds`]); and a site that
//! decides each request ([`Site`]): git's ([`git`]) first, Mercurial's ([`hg`], A-650), and Subversion's ([`svn`],
//! A-681: its read side's resources, OPTIONS, PROPFIND, GET and HEAD, and the `log-report`, answered by
//! `slates_svn::dav::site`) on the same edge, the daemon's handing each request to its tool's ([`ToolSites`], A-680
//! part 2a: Mercurial's for a query naming a command, as hgweb tells a wire request, git's for every other, Git LFS's
//! among them). A reply's status is `200` unless its route decides it after the body and the exchange names another as
//! its reply begins ([`Exchange::reply_status`]: Git LFS's answer's, a PROPFIND's `207`, or a refusal its body
//! explains).
//!
//! **The listener** ([`serve`]) is a task on its shard and owns its connections: each is a child task
//! (`slates_rt::futures::spawn_child`), detached so its slot is given back as soon as it ends, and cancelled and joined
//! when the listener ends, whoever ends it, which is the runtime's rule for a task's children. So no connection outlives
//! its listener (banned item 9). A cleartext edge is refused unless its listener is on loopback: Basic's password and a
//! bearer token would otherwise cross the network in the clear (RFC 7617 §4, RFC 6750 §5.3).
//!
//! **Bounds, derived** ([`Bounds::of_shard`]). An HTTP connection is a client of its shard, as the MCP edge counts one
//! (`slates_mcp::http`, AUD-29-23): the edge serves as many at once as the shard seats clients (AC-2.6's admission limit,
//! `DaemonConfig::clients_per_shard`), and by default each request may hold what one client's region holds
//! (`RegionGeometry::total_bytes`, e.g. `256 KiB`): its head, its decoded path, chunked trailers, and every inflated byte
//! of its body are charged to that room (`slates-http`'s admission). Together default-route requests hold at most the
//! client share of the shard's reserve, the share the seats were derived from. Authenticated `POST /git-upload-pack`
//! requests (A-948) keep heads and chunked trailers bounded by one client region while admitting body inflation and
//! buffered request bytes up to the repository's live `vcs_share::room`: `slates-http`'s `Gunzip` streams compressed
//! bodies in `STEP_BYTES = 32 KiB` slices (RFC 1951 §3.2.5 deflate sliding window) so each slice is handed straight to
//! `Upload::body`, charging actual `Vec::capacity()` growth live against the shard's `ShardBudget` across concurrent
//! seats (`StoreLender::charge_request` / `release_request`, refusing typed `RequestChargeRefused` and counting
//! `UPLOAD_REQUEST_BUDGET_REFUSED`) before inflating the next slice, trimming excess doubling slack before aligning
//! answer admission to post-charge shard room. Beside its room a connection holds one read's bytes ([`READ_BYTES`], a
//! TLS record whole) and its TLS session's buffers.
//!
//! **A wait past its bound marks its connection overdue; the most overdue is reaped when a seat is needed** (main's
//! ruling, 2026-11-19, the rule g294 found for SSH). A connection's every read and write runs against its phase's bound
//! ([`waits`]); one still waiting at its deadline goes on waiting and is marked overdue in its seat, since a git client
//! may be silent for long mid-request (compressing a large push, a credential helper prompting) and a cut would fail it.
//! The listener accepts the next connection whenever it comes; when every seat is taken it reaps the most overdue
//! connection for it (its task cancelled, its seat given back as its guard drops; the reap teaches nothing and backs the
//! phase off, [`waits::PhaseWaits::reap`]), and with none overdue it waits until a seat is given back or a connection
//! becomes overdue. So the listener holds at most one accepted connection beyond the seats, the kernel's queue behind it
//! is the same bound ([`Bounds::backlog`]), a silent client never holds a seat a new connection needs, and none is cut
//! while seats are free. No connection is answered `503` at the bound (main's ruling): over HTTPS only a handshake could
//! carry it, which costs the task and buffers the bound limits, and a refusal closed with the client's bytes unread is a
//! reset that can erase it (A-183). The listener's waits for a seat, the overdue marks and the reaps are counted
//! ([`Counts`]).
//!
//! **A connection moves to its repository's shard** (main's ruling, 2026-11-19; A-625 part 3). Once a proven request's
//! head names a repository another shard's partition holds, the connection goes there whole, as the NFS export moves a
//! mount's connection (§4.6, `crate::nfs`'s `migrate`): its socket's handle, its engine with the head still undecided,
//! and its waits, as one spawn on that shard's control channel, sharing by move. Its seat here is given back first, and
//! there it takes one of that shard's seats as a new connection would ([`seat_arrival`]): a free one, or the most overdue
//! connection's, or it waits, and at most as many arrivals wait as the shard has seats, past which the arrival is closed
//! and counted, as a refused move closes an NFS connection. There the head is decided again, and every step lends the
//! repository's store on its own shard with no crossing. Each shard keeps its own edge state ([`keep_here`]): its seats,
//! its learned waits and its counts.
//!
//! **One connection's loop** asks the engine what it needs next and does it: writes its bytes, reads within the phase's
//! wait, asks the site to decide a whole head (the answer says whether the credentials proved a principal), hands each run
//! of the body to the service the site started and then its end, passes the service's reply on, and half-closes and
//! drains for a staged close. One body run or one reply run a turn (§4.3): the task yields after each, so a large push or
//! clone never holds its shard, and a drain yields after each read it drops.
//!
//! **Built since:** the daemon starting an edge (A-625 part 3: its address, the operator's identity, an authenticator
//! over §4.13's principals and keys, the repositories' lookup on their partitions; `--vcs-http` from the CLI); git's
//! upload-pack served from each repository's store on its owner shard, lent from A-662's map by
//! `crate::vcs_store::upload::ShardStores` (A-682); receive-pack through the push driver on the repository's owner shard
//! (A-654 part 3); Mercurial's site on the daemon's edge, each repository's served view lent from its store on its
//! owner shard (A-680 part 2a).
//!
//! **Owed** (GAPS, the §4.17 entry): Mercurial's pushes (`unbundle`) through the push driver (A-680 part 2b);
//! Subversion's site handed its stores (each repository's index, green, lock table and authorization file, and a
//! principal's Subversion user) and its REPORTs, commits and locks (A-681's later parts), which it answers `503` and
//! `501` until then (the site is composed into the daemon's beside git's and Mercurial's since A-681's routing,
//! [`ToolSites`], its reads served there); the MCP
//! edge onto this engine; the live `git clone`, `git push` and `hg clone` over HTTPS (main's runs).

mod daemon_edge;
/// The daemon's edge's test helpers, which the SSH edge's tests share (A-745: one long history, pushed and fetched over both).
#[cfg(test)]
pub(crate) use daemon_edge::tests as daemon_edge_tests;
mod fast_auth;
pub(crate) mod git;
pub(crate) mod hg;
pub(crate) mod hg_cache;
pub(crate) mod seats;
pub(crate) mod svn;
pub(crate) mod waits;

pub(crate) use daemon_edge::{ShardRepositories, bind, bounds_of, start};

use std::cell::{Cell, RefCell};
use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::Poll;

use slates_db::catalog::{RepositoryRecord, VcsTool};
use slates_http::head::{Field, Head};
use slates_http::reply::Status;
use slates_http_edge::connection::{
  Connection, Decision, Ended, Fields, KEEP_ALIVE_BUF_CAP, Next, Phase, StaticFields, StatusMode,
};
use slates_http_edge::credential::{Credential, CredentialRefused};
use slates_http_edge::tls::{HttpsSession, ServingIdentity};
use slates_rt::TaskId;
use slates_rt::error::RtError;
use slates_rt::futures::{
  cancel, detach, now_ns, scheduler_overrun_ns, sleep, spawn_child, step_budget_ns, yield_now,
};
use slates_rt::shard::Kept;
use slates_rt::tcp::{OwnedStream, SocketAddrV4, TcpListener, TcpStream};

use seats::{OverdueMark, SeatTable, Seating};
use waits::{Overdue, PhaseWaits, Tracker};

impl OverdueMark for Overdue {
  fn since_ns(self) -> u64 {
    self.since_ns
  }
}

/// Format: the bytes one read takes from a connection's socket: one TLS record whole, its header and at most `2^14 + 256`
/// bytes of ciphertext (RFC 8446 §5.2: "The length MUST NOT exceed 2^14 + 256 bytes"), so a read never splits a record it
/// could have taken; a cleartext connection reads as much.
const READ_BYTES: usize = TLS_RECORD_HEADER + TLS_RECORD_PLAINTEXT + TLS_CIPHERTEXT_EXPANSION;
/// Format: a TLS record's header, its type, version and length (RFC 8446 §5.1).
const TLS_RECORD_HEADER: usize = 5;
/// Format: the most plaintext a TLS record carries (RFC 8446 §5.1: "MUST NOT exceed 2^14 bytes").
const TLS_RECORD_PLAINTEXT: usize = 1 << 14;
/// Format: the most a TLS record's protection adds (RFC 8446 §5.2).
const TLS_CIPHERTEXT_EXPANSION: usize = 256;

/// Format: `HEAD`, whose reply carries headers and length without body bytes on wire (RFC 9110 §9.3.2).
pub(crate) const HEAD: &[u8] = b"HEAD";

/// Format: the `Content-Type` header name (RFC 9110 §8.3).
const CONTENT_TYPE: &[u8] = b"Content-Type";

/// Format: plain UTF-8 media type for typed `503` diagnostic refusal bodies (RFC 9110 §8.3).
const TEXT_PLAIN: &[u8] = b"text/plain; charset=utf-8";

/// Format: the `Cache-Control` header name (RFC 9111 §5.2).
const CACHE_CONTROL: &[u8] = b"Cache-Control";

/// Format: `no-cache` directive preventing intermediaries from caching transient `503` recovery
/// diagnostics (RFC 9111 §5.2.2.4).
const NO_CACHE: &[u8] = b"no-cache";

/// Format: the refusal counts the edge keeps in the daemon's status report beside its own [`Counts`] (banned item 9:
/// every connection ended other than by its client is counted by its reason).
const SPAWN_REFUSED: &str = "vcs_http.spawn";
/// A connection task that could not be detached, which keeps its slot until its listener ends.
const NOT_DETACHED: &str = "vcs_http.detach";
/// A connection no TLS session could be made for.
const NO_SESSION: &str = "vcs_http.no_session";
/// A connection whose round trip its kernel could not report: with no measurement of its own its first waits could not
/// be bounded, so it is not served.
const NO_ROUND_TRIP: &str = "vcs_http.no_round_trip";
/// An overdue connection reaped for a new one.
const REAPED: &str = "vcs_http.reaped";
/// A reap whose task could not be cancelled (it had ended: its seat comes back as it is reaped).
const NOT_REAPED: &str = "vcs_http.not_reaped";
/// A connection whose socket failed.
const SOCKET_FAILED: &str = "vcs_http.socket";
/// A move its target shard's control channel refused: the descriptor dropped with the spawn, so the connection closed.
const MOVE_REFUSED: &str = "vcs_http.move_refused";
/// A connection that arrived on a shard keeping no edge state, or whose socket could not be adopted there.
const ARRIVAL_LOST: &str = "vcs_http.arrival_lost";
/// A connection that arrived on a shard whose seats were all taken with as many arrivals already waiting as it has
/// seats: closed.
const ARRIVAL_REFUSED: &str = "vcs_http.arrival_refused";

/// What bounds an edge, derived from its shard's budget (the module doc).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Bounds {
  /// The connections served at once.
  pub(crate) connections: usize,
  /// The bytes each request may hold.
  pub(crate) room: u64,
  /// The shard's timer tick (`RuntimeConfig::timer_tick_ns`, the profile's `max(wake.mean, 100 × timer overhead)`): the
  /// finest wait its timers keep, so the least clock granularity `G` its waits are floored by ([`waits`]).
  pub(crate) tick_ns: u64,
}

impl Bounds {
  /// Derived: an edge on a shard that seats `clients_per_shard` clients, each over a region of `region_bytes`, whose timer
  /// ticks every `tick_ns`: one connection a seat, and each request one region's room (the module doc).
  pub(crate) fn of_shard(clients_per_shard: usize, region_bytes: usize, tick_ns: u64) -> Bounds {
    Bounds {
      connections: clients_per_shard.max(1),
      room: u64::try_from(region_bytes).unwrap_or(u64::MAX),
      tick_ns,
    }
  }

  /// Derived: the listen backlog, the connections the kernel queues for the listener: as many as the edge serves at once
  /// (the module doc), clamped to what the call takes; the OS clamps it further to its own maximum.
  pub(crate) fn backlog(self) -> i32 {
    i32::try_from(self.connections).unwrap_or(i32::MAX)
  }

  /// The clock granularity `G` a wait starting now is floored by: the timer's tick, or the lateness the shard's scheduler
  /// has shown when that is longer (`slates_rt::futures::scheduler_overrun_ns`, the floor the fleet's detector and the MCP
  /// edge put under their windows).
  pub(crate) fn granularity_ns(self) -> u64 {
    self.tick_ns.max(scheduler_overrun_ns())
  }
}

/// Whether a cleartext edge may serve on `address`: on loopback alone (the module doc).
fn admits_cleartext(address: SocketAddrV4) -> bool {
  address.ip().is_loopback()
}

/// Why an edge cannot serve, or stopped serving.
#[derive(Debug)]
pub(crate) enum EdgeRefused {
  /// A cleartext edge on a listener off loopback (the module doc).
  CleartextOffLoopback,
  /// The edge's state is not on the shard serving it: kept on another shard, or its shard gone.
  StateGone,
  /// The listener failed.
  Listener(RtError),
}

impl std::fmt::Display for EdgeRefused {
  /// The refusal as the daemon's log line names it.
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      EdgeRefused::CleartextOffLoopback => formatter
        .write_str("a cleartext HTTP edge serves on loopback alone (RFC 7617 §4, RFC 6750 §5.3)"),
      EdgeRefused::StateGone => formatter.write_str("the HTTP edge's state is not on its shard"),
      EdgeRefused::Listener(error) => write!(formatter, "the HTTP edge's listener failed: {error}"),
    }
  }
}

/// A service failed: its request is refused with this status if no reply has begun, and its reply cut short if one has.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Failed(pub(crate) Status);

/// Whether a request's client has gone, as a service waits on something of its own once the request's body has ended (a
/// git hook's run, A-665): the connection's socket watched for the client's close while the edge reads nothing else.
/// The body has ended and git's client sends nothing more before it reads the reply, so the socket is silent until the
/// client closes: its end of stream (the peer's `FIN`) or a reset ends the wait. Bytes queued there instead (a pipelined
/// request, or a TLS record such as `close_notify` ahead of the close) leave it unknown, so the wait does not end on
/// them; nothing is consumed, so the edge reads them as before once the service answers.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ClientGone<'s> {
  /// The connection's socket; none for a caller with no client (the tests' exchanges).
  stream: Option<&'s TcpStream>,
}

impl<'s> ClientGone<'s> {
  /// The client of the connection over `stream`.
  pub(crate) fn watching(stream: &'s TcpStream) -> Self {
    Self {
      stream: Some(stream),
    }
  }

  /// No client to watch: never gone.
  #[cfg(test)]
  pub(crate) fn never() -> Self {
    Self { stream: None }
  }

  /// Resolves once the client has gone (the type's doc); never while it is there.
  pub(crate) async fn gone(self) {
    let Some(stream) = self.stream else {
      return core::future::pending().await;
    };
    let mut peeked = [0u8; 1];
    loop {
      if stream.wait_readable().await.is_err() {
        return;
      }
      match stream.peek_now(&mut peeked) {
        // Its end of stream, or the socket refused (a reset).
        Ok(Some(0)) | Err(_) => return,
        // Bytes queued: unknown (the type's doc).
        Ok(Some(_)) => return core::future::pending().await,
        // Woken with nothing queued: wait again.
        Ok(None) => {}
      }
    }
  }
}

/// Counter: the nanoseconds from a reply run's yield to the connection's next poll, summed over the edge's replies (main's
/// hg leg at 608930048: a stream's turns about 100 ms apart). Until 2026-11-25 it was counted at a request body run's
/// yield, so a streamed answer, which has no body, counted none. Format: a counter name in the status report.
pub(crate) const REPLY_YIELD_GAP_NS: &str = "vcs_http.reply_yield_gap_ns";
/// Counter: the longest such gap, kept as a maximum. Format: a counter name in the status report.
pub(crate) const REPLY_YIELD_GAP_MOST_NS: &str = "vcs_http.reply_yield_gap_most_ns";
/// Counter: the reply runs' yields those gaps were counted over: against [`REPLY_YIELD_GAP_NS`], a gap's mean. Format: a
/// counter name in the status report.
pub(crate) const REPLY_YIELDS: &str = "vcs_http.reply_yields";

/// Cache-line-padded per-shard roofline non-vacuity counters (`#[repr(align(128))]`, AGENTS.md §3)
/// avoiding both cross-core atomic ping-pong and hot-path `ShardState` borrows.
#[repr(align(128))]
struct PaddedRooflineCounters {
  /// Cleartext fixed-length (`Content-Length`) replies written via `begin_fixed_head` + `writev`.
  fixed_writev_replies: AtomicU64,
  /// Shard-local L1 credential cache hits across Git, Mercurial, and Subversion HTTP.
  cred_l1_hits: AtomicU64,
  /// Connection-local HTTP/1.1 keep-alive `LastProven` auth hits (skipping SHA-256 and L1 lookup).
  keepalive_auth_hits: AtomicU64,
  /// Mercurial HTTP requests served after fast L1 or keep-alive credential authentication.
  hg_l1_auth_hits: AtomicU64,
  /// Fresh-connection request-#1 fast-path replies served via synchronous `L1_CREDS` auth.
  try_prepare_fast_req1_hits: AtomicU64,
}

impl PaddedRooflineCounters {
  const fn new() -> Self {
    Self {
      fixed_writev_replies: AtomicU64::new(0),
      cred_l1_hits: AtomicU64::new(0),
      keepalive_auth_hits: AtomicU64::new(0),
      hg_l1_auth_hits: AtomicU64::new(0),
      try_prepare_fast_req1_hits: AtomicU64::new(0),
    }
  }
}

/// Per-shard roofline non-vacuity counters indexed by runtime shard id.
static ROOFLINE_COUNTERS: [PaddedRooflineCounters; slates_rt::registry::MAX_SHARDS] =
  [const { PaddedRooflineCounters::new() }; slates_rt::registry::MAX_SHARDS];

/// Returns the current shard's slot in [`ROOFLINE_COUNTERS`] (0 off a runtime shard).
fn roofline_slot() -> usize {
  let shard = slates_rt::futures::shard_id().map_or(0, |id| id.0);
  usize::from(shard)
    .checked_rem(slates_rt::registry::MAX_SHARDS)
    .unwrap_or(0)
}

/// Records one cleartext fixed-length `writev` reply on this shard.
pub(crate) fn record_fixed_writev_reply() {
  if let Some(slot) = ROOFLINE_COUNTERS.get(roofline_slot()) {
    slot.fixed_writev_replies.fetch_add(1, Ordering::Relaxed);
  }
}

/// Records one L1 credential cache hit on this shard.
pub(crate) fn record_cred_l1_hit() {
  if let Some(slot) = ROOFLINE_COUNTERS.get(roofline_slot()) {
    slot.cred_l1_hits.fetch_add(1, Ordering::Relaxed);
  }
}

/// Records one connection-local keep-alive `LastProven` authentication hit on this shard.
pub(crate) fn record_keepalive_auth_hit() {
  if let Some(slot) = ROOFLINE_COUNTERS.get(roofline_slot()) {
    slot.keepalive_auth_hits.fetch_add(1, Ordering::Relaxed);
  }
}

/// Records one Mercurial HTTP serve authenticated via L1 or keep-alive `LastProven`.
pub(crate) fn record_hg_l1_auth_hit() {
  if let Some(slot) = ROOFLINE_COUNTERS.get(roofline_slot()) {
    slot.hg_l1_auth_hits.fetch_add(1, Ordering::Relaxed);
  }
}

/// Records one fresh-connection request-#1 `try_prepare_fast` hit authenticated via `L1_CREDS`.
pub(crate) fn record_try_prepare_fast_req1_hit() {
  if let Some(slot) = ROOFLINE_COUNTERS.get(roofline_slot()) {
    slot
      .try_prepare_fast_req1_hits
      .fetch_add(1, Ordering::Relaxed);
  }
}

/// Total cleartext fixed-length `writev` replies across all shards (non-vacuity inspection).
#[cfg(test)]
pub(crate) fn fixed_writev_replies() -> u64 {
  ROOFLINE_COUNTERS
    .iter()
    .map(|slot| slot.fixed_writev_replies.load(Ordering::Relaxed))
    .fold(0, u64::saturating_add)
}

/// Total L1 credential cache hits across all shards (non-vacuity inspection).
#[cfg(test)]
pub(crate) fn cred_l1_hits() -> u64 {
  ROOFLINE_COUNTERS
    .iter()
    .map(|slot| slot.cred_l1_hits.load(Ordering::Relaxed))
    .fold(0, u64::saturating_add)
}

/// Total connection-local keep-alive `LastProven` hits across all shards (non-vacuity inspection).
#[cfg(test)]
pub(crate) fn keepalive_auth_hits() -> u64 {
  ROOFLINE_COUNTERS
    .iter()
    .map(|slot| slot.keepalive_auth_hits.load(Ordering::Relaxed))
    .fold(0, u64::saturating_add)
}

/// Total Mercurial requests authenticated via L1 or keep-alive `LastProven` (non-vacuity).
#[cfg(test)]
pub(crate) fn hg_l1_auth_hits() -> u64 {
  ROOFLINE_COUNTERS
    .iter()
    .map(|slot| slot.hg_l1_auth_hits.load(Ordering::Relaxed))
    .fold(0, u64::saturating_add)
}

/// Total fresh-connection request-#1 `try_prepare_fast` hits across all shards (non-vacuity).
#[cfg(test)]
pub(crate) fn try_prepare_fast_req1_hits() -> u64 {
  ROOFLINE_COUNTERS
    .iter()
    .map(|slot| slot.try_prepare_fast_req1_hits.load(Ordering::Relaxed))
    .fold(0, u64::saturating_add)
}

/// Clears `reply` while retaining small capacity (`<= KEEP_ALIVE_BUF_CAP`) for keep-alive reuse
/// and releasing oversized pack/bulk buffers immediately.
fn clear_bounded_reply(reply: &mut Vec<u8>) {
  if reply.capacity() > KEEP_ALIVE_BUF_CAP {
    *reply = Vec::new();
  } else {
    reply.clear();
  }
}

/// A service's exchange for one request: it takes the request's body a run at a time and gives its reply a run at a time,
/// each run handed on before the next is asked (the engine writes before it reads again).
pub(crate) trait Exchange {
  /// Optional inflated gzip request-body ceiling for this exchange (A-948). `None` keeps the HTTP
  /// edge's per-connection room (`Bounds::room`); `Some(room)` bounds `gunzip` to `room` while
  /// keeping request heads and chunked trailers bounded by `Bounds::room`.
  fn body_room(&self) -> Option<u64> {
    None
  }
  /// Takes one run of the request's body, its framing and coding removed.
  async fn body(&mut self, run: &[u8]) -> Result<(), Failed>;
  /// The request's body has ended; `gone` resolves if its client goes while the service answers it.
  async fn body_end(&mut self, gone: ClientGone<'_>) -> Result<(), Failed>;
  /// The reply's status, asked once as the reply begins, after the body has ended and before the reply's fields: `200`
  /// unless the reply's outcome decides another on a route that decides it after the body ([`StatusMode::AfterBody`]):
  /// the status Git LFS's answer decided (A-629), a WebDAV `PROPFIND`'s `207` or a refusal its body explains
  /// (Subversion's site, A-681). A streamed route's is `200`, as git's and Mercurial's services leave theirs; the
  /// engine fails the request `500` for any other there.
  fn reply_status(&self) -> Status {
    Status::OK
  }
  /// The fields the reply's head carries after the decision's, asked once as the reply begins, after the body has
  /// ended: none unless the reply's outcome decides them, as a Mercurial command's decides its media type (A-650).
  async fn reply_fields(&mut self) -> Result<Fields, Failed> {
    Ok(Fields::new())
  }
  /// Whether all reply headers were already provided in `Answer::Serve::fields` so a bodyless
  /// fixed-length reply can enter `Decision::ServeFixed` immediately at `Parts::decide`.
  fn head_fields_complete(&self) -> bool {
    false
  }
  /// Exact wire body byte length when known ahead of transmission (`Content-Length: N` instead of
  /// `Transfer-Encoding: chunked`), enabling single-syscall cleartext `writev` and zero-chunked
  /// streaming on cached packs and bundles.
  fn fixed_reply_len(&self) -> Option<u64> {
    None
  }
  /// Contiguous borrowed wire body slices `(first, second)` for a fixed-length reply when the full
  /// payload already resides in RAM (`info/refs`, `ls-refs`, cached Hg metadata, LFS JSON), letting
  /// cleartext responses write `[head, first, second]` in one vectored syscall with zero copies.
  fn fixed_reply_slices(&self) -> Option<(&[u8], &[u8])> {
    None
  }
  /// Appends to `out` what the reply may send while the request's body is still being read, on a route whose head is
  /// written at once (`StatusMode::AtHead`): git's keepalive while a long pack is read (A-722). Nothing by default.
  fn interim(&mut self, _out: &mut Vec<u8>) {}
  /// Appends the reply's next run to `out`: `true` while more follows, `false` once the reply has ended.
  /// `gone` resolves if the client goes while the reply is made (a git push answered in the reply's turns, which may
  /// run a hook, A-722's keepalive).
  async fn reply(&mut self, out: &mut Vec<u8>, gone: ClientGone<'_>) -> Result<bool, Failed>;
  /// Streams the reply's next run directly to `emit`, bypassing `scratch` when the exchange holds
  /// contiguous pre-framed bytes (such as `EdgeCache` pack wire slices). Default implementations
  /// delegate to [`Exchange::reply`] using `scratch`.
  async fn reply_into(
    &mut self,
    scratch: &mut Vec<u8>,
    gone: ClientGone<'_>,
    emit: impl FnOnce(&[u8]),
  ) -> Result<bool, Failed> {
    scratch.clear();
    let more = self.reply(scratch, gone).await?;
    if !scratch.is_empty() {
      emit(scratch);
    }
    Ok(more)
  }
  /// Notifies the exchange that the most recent chunk handed to [`Exchange::reply_into`]'s `emit`
  /// callback was rejected or failed before transmission, so direct-stream byte accounting
  /// excludes that unaccepted chunk. Nothing by default.
  fn reject_emitted_chunk(&mut self) {}
  /// Hears one write of what the connection sent while this exchange was served (A-859 part A): its bytes, how long the
  /// peer took them in, and whether the write found the socket full. Nothing by default; git's fetch learns its link's
  /// price from it.
  fn sent(&mut self, _sent: crate::vcs_store::upload::Sent) {}
  /// Notifies the exchange that reading the next bytes of its request body exceeded the learned
  /// phase wait bound (a slow or stalled peer), allowing a push intake gate to release so fast
  /// sibling pushes are never head-of-line blocked. Nothing by default.
  fn body_overdue(&mut self) {}

  /// Called when a reply write stalls past the connection's learned write wait bound, allowing a
  /// pack-streaming service to release its per-repository fetch gate so a slow reader never
  /// head-of-line blocks sibling fetches.
  fn reply_overdue(&mut self) {}

  /// Hears that a write of what the connection sends while this exchange is served found the socket full and now waits
  /// for the peer (A-859; main 01a20182's ruling (a) of 2026-11-23 20:08): told at the write's first pend, once the
  /// edge counts it live ([`WRITES_WAITING`]), before its [`Exchange::sent`]. Nothing by default.
  fn write_waits(&mut self) {}
}

/// How a site answers a request's head.
pub(crate) enum Answer<E> {
  /// Serve it: `fields`, its body to `exchange` and its reply from it; the head alone when `head_only`; its status `200`
  /// or, on a route that decides it after the body, the one `exchange` names ([`Exchange::reply_status`]).
  Serve {
    /// The reply's fields.
    fields: Fields,
    /// Whether the reply is the head alone (`HEAD`).
    head_only: bool,
    /// When the reply's status is decided (main's ruling, 2026-11-19: per route).
    status: StatusMode,
    /// The service's exchange.
    exchange: E,
  },
  /// Refuse it with `status` and `fields`.
  Refuse {
    /// The status.
    status: Status,
    /// The fields.
    fields: Fields,
  },
  /// Refuse it immediately at the request head with `status`, `fields`, and `body`; framing,
  /// `HEAD` wire-body omission, and validation follow
  /// [`slates_http_edge::connection::Decision::RefuseWithBody`].
  RefuseWithBody {
    /// The status.
    status: Status,
    /// The fields.
    fields: Fields,
    /// The fixed-length refusal body bytes.
    body: Vec<u8>,
  },
  /// Decide it on runtime shard `shard`, where its repository lives: the connection moves there whole, its head
  /// undecided (the module doc).
  Move {
    /// The shard.
    shard: u16,
  },
}

/// A site's decision on a head: its answer, and whether the request's credentials proved a principal, which lets the
/// connection's waits teach the edge ([`waits`]).
pub(crate) struct Decided<E> {
  /// The answer.
  pub(crate) answer: Answer<E>,
  /// Whether the credentials proved a principal.
  pub(crate) proven: bool,
}

/// Monotonic cross-shard routing stage carried across [`Answer::Move`] ([`ToolSites`],
/// [`git::GitSite`]): guarantees every request resolves in bounded shard hops with zero ping-pong
/// cycles, even across nested multi-segment repositories and cross-shard Git LFS `.git` aliases.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum RouteStage {
  /// First attempt, or moving toward a multi-segment Mercurial (`?cmd=`) repository candidate's
  /// owning shard (the full decoded path, strictly longer than any stripped Git/LFS candidate).
  #[default]
  Initial,
  /// Multi-segment Mercurial candidate was checked (or not applicable); now checking any
  /// multi-segment Git LFS or Git smart/dumb HTTP repository candidate on its owning shard.
  ExactGit,
  /// Exact multi-segment Git LFS candidate ending in `.git` (e.g. `team/app.git`) was already
  /// checked on its owning shard and absent; now checking its `.git`-stripped multi-segment alias
  /// (`team/app`).
  ExactLfsBare,
  /// Multi-segment syntactic repository candidates (Mercurial, Git/LFS, and any `.git` LFS bare
  /// alias) were already checked on their owning shards and did not match their tool; now checking
  /// the first path segment on its owning shard (e.g. `project` for SVN-5 `/project/trunk/HEAD`).
  ExactAbsent,
  /// The first path segment was already checked on its owning shard and is not a registered
  /// repository (or delegated onward from it); dispatch directly by protocol without bouncing back.
  FirstAbsent,
  /// `GitSite` already confirmed the exact `.git` LFS repository name absent on its owning shard,
  /// stripped `.git`, and moved to the bare repository's owning shard; `GitSite` resolves the bare
  /// name directly without re-checking the `.git` name.
  LfsBareFallback,
}

/// Pre-validated cached reply handle prepared synchronously during [`Next::Decide`] without
/// allocating or cloning payloads; executed immediately after dropping the `Head` borrow.
#[derive(Clone, Copy, Debug)]
pub(crate) enum FastPrepared {
  /// Static pre-rendered body slice (e.g. Git protocol v2 `info/refs` advertisement).
  Static {
    fields: StaticFields,
    head_only: bool,
    body: &'static [u8],
  },
  /// O(1) handle into `HG_SMALL_CACHE` for a warm Mercurial `GET` wire response.
  HgSmall {
    fields: StaticFields,
    handle: hg_cache::SmallFastHandle,
  },
  /// O(1) handle into `L1_REFS` for a warm buffered `POST /git-upload-pack` (`ls-refs`) response.
  GitLsRefs {
    fields: StaticFields,
    handle: git::cache::PreparedLsRefs,
  },
}

impl FastPrepared {
  /// Returns `(fields, head_only, consume_body, body_len)` for `Connection::decide_fixed_static`.
  fn meta(self) -> (StaticFields, bool, bool, usize) {
    match self {
      Self::Static {
        fields,
        head_only,
        body,
      } => (fields, head_only, false, body.len()),
      Self::HgSmall { fields, handle } => (fields, false, false, handle.body_len),
      Self::GitLsRefs { fields, handle } => (fields, false, true, handle.body_len),
    }
  }

  /// Borrows the prepared wire body bytes in O(1) without allocating or cloning.
  fn with_body<R>(self, emit: impl FnOnce(&[u8]) -> R) -> Option<R> {
    match self {
      Self::Static { body, .. } => Some(emit(body)),
      Self::HgSmall { handle, .. } => hg_cache::with_small_slot_body(handle, emit),
      Self::GitLsRefs { handle, .. } => git::cache::with_prepared_ls_refs_body(handle, emit),
    }
  }
}

/// A tool's site: what decides each request's head (git's, [`git::GitSite`]).
pub(crate) trait Site {
  /// The exchange a served request runs.
  type Exchange: Exchange;
  /// Decides `head`, on a connection that is TLS when `secure`: the scheme its client reached the edge by, which a site
  /// writing absolute URLs needs (git's site writes LFS actions' hrefs in it, A-629 part 2c). No credential depends on it:
  /// Basic and Bearer are taken alike over TLS and on the loopback cleartext edge, the only cleartext one [`serve`]
  /// serves (A-686).
  async fn decide(&mut self, head: &Head<'_>, secure: bool) -> Decided<Self::Exchange>;

  /// Decides `head` reusing `proven` credentials when [`ToolSites`] already authenticated the
  /// request before inspecting the repository catalog, avoiding a second credential lookup.
  async fn decide_proven(
    &mut self,
    head: &Head<'_>,
    secure: bool,
    _proven: &git::Proven,
  ) -> Decided<Self::Exchange> {
    self.decide(head, secure).await
  }

  /// Refuses `head` using an authentication failure already classified by [`ToolSites`] without
  /// re-parsing or re-proving credentials.
  async fn decide_unauthenticated(
    &mut self,
    head: &Head<'_>,
    secure: bool,
    _refused: git::Refused,
  ) -> Decided<Self::Exchange> {
    self.decide(head, secure).await
  }

  /// Attempts to serve an already-authenticated read-only request directly from this shard's
  /// generation-validated cache without moving the connection to the repository's owner shard.
  fn decide_cached_proven(
    &mut self,
    _head: &Head<'_>,
    _proven: &git::Proven,
  ) -> Option<Decided<Self::Exchange>> {
    None
  }

  /// Current cross-shard routing stage carried across [`Answer::Move`].
  fn route_stage(&self) -> RouteStage {
    RouteStage::Initial
  }

  /// Sets the cross-shard routing stage (restored on arrival after [`Answer::Move`] and reset to
  /// [`RouteStage::Initial`] once a request is served or refused).
  fn set_route_stage(&mut self, _stage: RouteStage) {}

  /// Whether this site holds a fresh read-anywhere cache snapshot for `name` that lets it serve
  /// eligible Git smart HTTP `upload-pack` reads directly on a non-owner shard without moving.
  fn can_serve_cached_read(&self, _name: &str) -> bool {
    false
  }

  /// Prepares an O(1) zero-allocation cached response handle for an already-authenticated request
  /// (`Hg` small wire reads, `Git` protocol v2 `info/refs`, or buffered `Git` `ls-refs`).
  fn try_prepare_fast_proven(
    &self,
    _head: &Head<'_>,
    _buffered_body: Option<&[u8]>,
    _proven: &git::Proven,
  ) -> Option<FastPrepared> {
    None
  }

  /// Prepares an O(1) zero-allocation cached response handle for a keep-alive request (verifying
  /// connection-local `LastProven` synchronously against live partition generations before routing).
  fn try_prepare_fast(
    &mut self,
    _head: &Head<'_>,
    _buffered_body: Option<&[u8]>,
  ) -> Option<FastPrepared> {
    None
  }
}

/// Credential and repository catalog lookups [`ToolSites`] reads before dispatching by registered
/// [`VcsTool`], implemented once on [`svn::SvnSite`] so no state is duplicated.
pub(crate) trait ToolLookup {
  /// Proves `credential` to a principal (or why not).
  async fn prove_credential(&self, credential: &Credential) -> Result<git::Proven, git::Unproven>;
  /// Proves `credential` alongside an optional generation-validated edge cache lease for
  /// connection-local HTTP/1.1 keep-alive reuse.
  async fn prove_credential_tracked(
    &self,
    credential: &Credential,
  ) -> Result<git::ProvenTracked, git::Unproven> {
    self
      .prove_credential(credential)
      .await
      .map(git::ProvenTracked::untracked)
  }
  /// Where the repository named `name` lives.
  fn locate_repository(&self, name: &str) -> git::Located;
  /// The repository named `name` on this shard, if held here.
  fn find_repository(&self, name: &str) -> Option<RepositoryRecord>;
}

impl<E> Decided<E> {
  /// The same decision, its exchange wrapped by `wrap` where it serves.
  pub(crate) fn map<F>(self, wrap: impl FnOnce(E) -> F) -> Decided<F> {
    let answer = match self.answer {
      Answer::Serve {
        fields,
        head_only,
        status,
        exchange,
      } => Answer::Serve {
        fields,
        head_only,
        status,
        exchange: wrap(exchange),
      },
      Answer::Refuse { status, fields } => Answer::Refuse { status, fields },
      Answer::RefuseWithBody {
        status,
        fields,
        body,
      } => Answer::RefuseWithBody {
        status,
        fields,
        body,
      },
      Answer::Move { shard } => Answer::Move { shard },
    };
    Decided {
      answer,
      proven: self.proven,
    }
  }
}

/// Returns `Cache-Control: no-cache` for sites without `http-backend`'s full cache header set.
pub(crate) fn no_cache_field() -> Fields {
  vec![(CACHE_CONTROL.to_vec(), NO_CACHE.to_vec())]
}

/// Builds a proven immediate `503 Service Unavailable` refusal carrying `reason` as a
/// newline-terminated UTF-8 `text/plain; charset=utf-8` body (sent in place of `100 Continue` and
/// without reading any request body), with `Content-Type` ahead of `cache_fields`.
pub(crate) fn unavailable_body<E>(reason: &'static str, cache_fields: Fields) -> Decided<E> {
  let mut fields = Vec::with_capacity(cache_fields.len().saturating_add(1));
  fields.push((CONTENT_TYPE.to_vec(), TEXT_PLAIN.to_vec()));
  fields.extend(cache_fields);
  let mut body = Vec::with_capacity(reason.len().saturating_add(1));
  body.extend_from_slice(reason.as_bytes());
  body.push(b'\n');
  Decided {
    answer: Answer::RefuseWithBody {
      status: Status::SERVICE_UNAVAILABLE,
      fields,
      body,
    },
    proven: true,
  }
}

/// Builds the proven `503 Service Unavailable` refusal when a repository's store is absent on this
/// shard: returns a typed `text/plain; charset=utf-8` diagnostic body with `Cache-Control: no-cache`
/// when `unrecovered` names a recovery failure, or a bodyless `503` otherwise.
pub(crate) fn store_unavailable<E>(unrecovered: Option<&'static str>) -> Decided<E> {
  match unrecovered {
    Some(reason) => unavailable_body(reason, no_cache_field()),
    None => Decided {
      answer: Answer::Refuse {
        status: Status::SERVICE_UNAVAILABLE,
        fields: Fields::new(),
      },
      proven: true,
    },
  }
}

/// The daemon's sites on one edge (A-680 part 2, A-681, SVN-5): routes by the repository's
/// registered [`VcsTool`] after proving credentials, so Subversion paths ending in Git or Git LFS
/// suffixes (`.../HEAD`, `.../info/refs`, `.../git-upload-pack`, `.../objects/info/packs`,
/// `.../info/lfs/objects/...`) are never hijacked to `GitSite`, while Git smart/dumb HTTP, Git
/// LFS, and Mercurial wire/hgweb continue to reach their own sites.
///
/// **Auth-before-existence (least privilege):** unauthenticated or invalid-credential requests
/// never consult the repository catalog or move across shards; accepted Git smart HTTP / LFS
/// routes challenge via `GitSite` (`401` with `WWW-Authenticate` and `LFS-Authenticate`) and every
/// other request challenges via `SvnSite` (`401` with `WWW-Authenticate`), so nonexistent, private
/// Subversion, and private Git repositories answer identically before authentication.
/// Per-process random 32-byte key for keyed BLAKE3 `Authorization` digests stored in [`LastProven`],
/// preventing offline dictionary guessing against heap dumps. Drawn once from OS entropy via
/// `aws_lc_rs::rand::fill`; returns `None` if OS entropy is unavailable so keep-alive auth caching
/// fails closed and falls through to normal credential verification.
fn keepalive_auth_key() -> Option<&'static [u8; blake3::KEY_LEN]> {
  static KEY: std::sync::OnceLock<Option<[u8; blake3::KEY_LEN]>> = std::sync::OnceLock::new();
  KEY
    .get_or_init(|| {
      let mut key = [0u8; blake3::KEY_LEN];
      aws_lc_rs::rand::fill(&mut key).ok().map(|()| key)
    })
    .as_ref()
}

/// Computes a fixed-size 32-byte keyed BLAKE3 digest over the length-prefixed raw `Authorization`
/// field bytes (including scheme and value) using this process's random key so idle keep-alive
/// connections retain zero raw credentials and resist offline credential guessing against heap
/// dumps. Returns `None` if OS entropy could not initialize the per-process key.
fn keepalive_auth_digest(raw_auth: &[u8]) -> Option<[u8; blake3::OUT_LEN]> {
  let key = keepalive_auth_key()?;
  let mut hasher = blake3::Hasher::new_keyed(key);
  let len = u64::try_from(raw_auth.len()).unwrap_or(u64::MAX);
  hasher.update(&len.to_le_bytes());
  hasher.update(raw_auth);
  Some(*hasher.finalize().as_bytes())
}

/// Connection-local cached credential proof for HTTP/1.1 keep-alive reuse: holds only a fixed-size
/// per-process keyed 32-byte BLAKE3 digest (zero raw credentials in memory), compared in constant
/// time via `blake3::Hash` equality (`constant_time_eq::constant_time_eq_32`), and synchronously
/// invalidated in 0 ns via [`git::cache::credential_lease_live`] on credential or consumer
/// revocation, edge restart, or wall-clock expiry.
struct LastProven {
  /// Per-process keyed BLAKE3 digest of the proven `Authorization` header value bytes.
  auth_digest: [u8; blake3::OUT_LEN],
  /// Proven principal and optional bearer expiry.
  proven: git::Proven,
  /// Generation-validated edge cache lease.
  lease: git::cache::CredentialLease,
}

/// Request-scoped handoff from [`ToolSites::try_prepare_fast`] into the immediately following
/// [`ToolSites::decide`] for the same HTTP request so a request-#1 miss never double-counts
/// keep-alive hits or repeats `Authorization` parsing, SHA-256 hashing, or `EdgeCache` scanning.
enum PendingFastAuth {
  /// Request #1 already proved credentials from `L1_CREDS`/`EdgeCache` and installed
  /// `ToolSites::last_proven` (counting one `record_cred_l1_hit`).
  ProvenFromL1,
  /// Request #1 already parsed `Authorization`, computed SHA-256 `token_id`, and missed
  /// `L1_CREDS`/`EdgeCache`.
  MissedL1 { token_id: [u8; 32], bearer: bool },
  /// Request #1 already parsed `Authorization` and found an unknown scheme or malformed header.
  Refused(git::Refused),
}

pub(crate) struct ToolSites<G, H, S> {
  /// git's site.
  git: G,
  /// Mercurial's site.
  hg: H,
  /// Subversion's site.
  svn: S,
  /// The room a request's query and path are read within.
  room: u64,
  /// Cross-shard routing stage for the request currently being decided.
  stage: RouteStage,
  /// Connection-local keep-alive credential cache validated synchronously against `EdgeCache`.
  last_proven: Option<LastProven>,
  /// Whether this site uses the daemon's shard-local `L1_CREDS` table (`RecordedCredentials`)
  /// so request #1 on a fresh TCP connection can prove credentials synchronously in
  /// `try_prepare_fast` without allocating an async `ToolExchange`.
  l1_fast_auth: bool,
  /// One-shot handoff from a falling-through `try_prepare_fast` into `decide` for the same head.
  pending_fast_auth: Option<PendingFastAuth>,
}

impl<G, H, S> ToolSites<G, H, S> {
  /// git's site `git`, Mercurial's `hg` and Subversion's `svn` on one edge, a query read within `room`.
  pub(crate) fn new(git: G, hg: H, svn: S, room: u64) -> Self {
    Self {
      git,
      hg,
      svn,
      room,
      stage: RouteStage::Initial,
      last_proven: None,
      l1_fast_auth: false,
      pending_fast_auth: None,
    }
  }

  /// Enables synchronous request-#1 `L1_CREDS` credential proof inside [`Site::try_prepare_fast`]
  /// for daemon edges backed by [`daemon_edge::RecordedCredentials`].
  pub(crate) fn with_l1_fast_auth(mut self) -> Self {
    self.l1_fast_auth = true;
    self
  }
}

/// The exchange of a request one of [`ToolSites`]' sites serves. Boxed per tool so `Decided` and
/// connection tasks stay compact on the stack without multi-kilobyte enum moves (Wall 3).
pub(crate) enum ToolExchange<G, H, S> {
  /// git's.
  Git(Box<G>),
  /// Mercurial's.
  Hg(Box<H>),
  /// Subversion's.
  Svn(Box<S>),
}

impl<G, H, S> ToolExchange<G, H, S> {
  fn git(exchange: G) -> Self {
    Self::Git(Box::new(exchange))
  }
  fn hg(exchange: H) -> Self {
    Self::Hg(Box::new(exchange))
  }
  fn svn(exchange: S) -> Self {
    Self::Svn(Box::new(exchange))
  }
}

impl<G: Exchange, H: Exchange, S: Exchange> Exchange for ToolExchange<G, H, S> {
  fn body_room(&self) -> Option<u64> {
    match self {
      Self::Git(exchange) => exchange.body_room(),
      Self::Hg(exchange) => exchange.body_room(),
      Self::Svn(exchange) => exchange.body_room(),
    }
  }

  async fn body(&mut self, run: &[u8]) -> Result<(), Failed> {
    match self {
      Self::Git(exchange) => exchange.body(run).await,
      Self::Hg(exchange) => exchange.body(run).await,
      Self::Svn(exchange) => exchange.body(run).await,
    }
  }

  async fn body_end(&mut self, gone: ClientGone<'_>) -> Result<(), Failed> {
    match self {
      Self::Git(exchange) => exchange.body_end(gone).await,
      Self::Hg(exchange) => exchange.body_end(gone).await,
      Self::Svn(exchange) => exchange.body_end(gone).await,
    }
  }

  fn head_fields_complete(&self) -> bool {
    match self {
      Self::Git(exchange) => exchange.head_fields_complete(),
      Self::Hg(exchange) => exchange.head_fields_complete(),
      Self::Svn(exchange) => exchange.head_fields_complete(),
    }
  }

  fn fixed_reply_len(&self) -> Option<u64> {
    match self {
      Self::Git(exchange) => exchange.fixed_reply_len(),
      Self::Hg(exchange) => exchange.fixed_reply_len(),
      Self::Svn(exchange) => exchange.fixed_reply_len(),
    }
  }

  fn fixed_reply_slices(&self) -> Option<(&[u8], &[u8])> {
    match self {
      Self::Git(exchange) => exchange.fixed_reply_slices(),
      Self::Hg(exchange) => exchange.fixed_reply_slices(),
      Self::Svn(exchange) => exchange.fixed_reply_slices(),
    }
  }

  async fn reply_fields(&mut self) -> Result<Fields, Failed> {
    match self {
      Self::Git(exchange) => exchange.reply_fields().await,
      Self::Hg(exchange) => exchange.reply_fields().await,
      Self::Svn(exchange) => exchange.reply_fields().await,
    }
  }

  fn reply_status(&self) -> Status {
    match self {
      Self::Git(exchange) => exchange.reply_status(),
      Self::Hg(exchange) => exchange.reply_status(),
      Self::Svn(exchange) => exchange.reply_status(),
    }
  }

  fn interim(&mut self, out: &mut Vec<u8>) {
    match self {
      Self::Git(exchange) => exchange.interim(out),
      Self::Hg(exchange) => exchange.interim(out),
      Self::Svn(exchange) => exchange.interim(out),
    }
  }

  async fn reply(&mut self, out: &mut Vec<u8>, gone: ClientGone<'_>) -> Result<bool, Failed> {
    match self {
      Self::Git(exchange) => exchange.reply(out, gone).await,
      Self::Hg(exchange) => exchange.reply(out, gone).await,
      Self::Svn(exchange) => exchange.reply(out, gone).await,
    }
  }

  async fn reply_into(
    &mut self,
    scratch: &mut Vec<u8>,
    gone: ClientGone<'_>,
    emit: impl FnOnce(&[u8]),
  ) -> Result<bool, Failed> {
    match self {
      Self::Git(exchange) => exchange.reply_into(scratch, gone, emit).await,
      Self::Hg(exchange) => exchange.reply_into(scratch, gone, emit).await,
      Self::Svn(exchange) => exchange.reply_into(scratch, gone, emit).await,
    }
  }

  fn reject_emitted_chunk(&mut self) {
    match self {
      Self::Git(exchange) => exchange.reject_emitted_chunk(),
      Self::Hg(exchange) => exchange.reject_emitted_chunk(),
      Self::Svn(exchange) => exchange.reject_emitted_chunk(),
    }
  }

  fn sent(&mut self, sent: crate::vcs_store::upload::Sent) {
    match self {
      Self::Git(exchange) => exchange.sent(sent),
      Self::Hg(exchange) => exchange.sent(sent),
      Self::Svn(exchange) => exchange.sent(sent),
    }
  }

  fn body_overdue(&mut self) {
    match self {
      Self::Git(exchange) => exchange.body_overdue(),
      Self::Hg(exchange) => exchange.body_overdue(),
      Self::Svn(exchange) => exchange.body_overdue(),
    }
  }

  fn reply_overdue(&mut self) {
    match self {
      Self::Git(exchange) => exchange.reply_overdue(),
      Self::Hg(exchange) => exchange.reply_overdue(),
      Self::Svn(exchange) => exchange.reply_overdue(),
    }
  }

  fn write_waits(&mut self) {
    match self {
      Self::Git(exchange) => exchange.write_waits(),
      Self::Hg(exchange) => exchange.write_waits(),
      Self::Svn(exchange) => exchange.write_waits(),
    }
  }
}

/// Whether `head` is a Git LFS request (the batch, locks and transfer API under `<repo>/info/lfs`), read within `room`:
/// git's, whatever its method. Git LFS's basic transfer uploads by `PUT` (main 01a20182's r95: git-lfs 3.8.1's every
/// upload to the batch's href answered `404`, routed to Subversion's WebDAV site as every method git's and Mercurial's
/// smart HTTP never send is), so a request git's LFS routes name is told git's before WebDAV's method test.
fn lfs_transfer(head: &Head<'_>, room: u64) -> bool {
  !matches!(
    slates_git::lfs::serve::route(head, &mut slates_http::Admission::new(room)),
    Err(slates_git::lfs::serve::RouteRefused::NotFound)
  )
}

/// Whether `head` matches any Git smart or dumb HTTP route, read within `room`.
fn git_http_route(head: &Head<'_>, room: u64) -> bool {
  !matches!(
    slates_git::http::route(head, &mut slates_http::Admission::new(room)),
    Err(slates_git::http::RouteRefused::NotFound)
  )
}

/// Which VCS site handles an incoming HTTP request head.
enum SiteRoute {
  /// Mercurial wire-protocol site.
  Hg,
  /// Subversion WebDAV and public `GET`/`HEAD` site.
  Svn,
  /// Git smart HTTP, dumb HTTP, and LFS site.
  Git,
}

/// Whether `head` parses as an accepted Git smart HTTP or Git LFS route (syntax only, never
/// inspecting the repository catalog): unauthenticated requests to these endpoints receive Git/LFS
/// `401` challenges and refusal counters, while dumb-Git and `405` suffixes fall through to
/// uniform `401` without leaking repository existence or tool type.
fn is_accepted_git_route(head: &Head<'_>, room: u64) -> bool {
  slates_git::lfs::serve::route(head, &mut slates_http::Admission::new(room)).is_ok()
    || slates_git::http::route(head, &mut slates_http::Admission::new(room)).is_ok()
}

/// Picks the site for `head` within `room` purely by protocol syntax (used when no first-segment
/// repository exists on its owner shard, e.g. slash-named Git/Hg repos or `.git` LFS aliases).
fn classify_route(head: &Head<'_>, room: u64) -> SiteRoute {
  if hg::wire_request(head, room) {
    SiteRoute::Hg
  } else if lfs_transfer(head, room) {
    SiteRoute::Git
  } else if svn::dav_request(head, room) {
    SiteRoute::Svn
  } else if git_http_route(head, room) {
    SiteRoute::Git
  } else if matches!(head.method, b"GET" | b"HEAD") {
    SiteRoute::Svn
  } else {
    SiteRoute::Git
  }
}

/// Outcome of proving `head`'s credentials once before consulting the repository catalog.
enum PreAuth {
  /// Credentials proved a principal; the boolean records whether L1 or keep-alive cache satisfied it.
  Proven(git::Proven, bool),
  /// Credentials were missing, malformed, or did not prove a principal.
  Refused(git::Refused),
}

/// Which Git protocol shape a multi-segment syntactic repository candidate matched.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExactKind {
  /// Exact Git LFS repository path (may end in `.git`, falling back to bare alias if absent).
  LfsExact,
  /// `.git`-stripped Git LFS alias for a multi-segment repository.
  LfsBare,
  /// Exact Git smart or dumb HTTP repository path.
  Git,
}

/// Multi-segment syntactic Git/LFS repository candidate extracted from an HTTP request head.
struct ExactCandidate {
  /// Decoded repository name containing at least one `/`.
  name: String,
  /// Protocol kind that matched `name`.
  kind: ExactKind,
}

/// Extracts a multi-segment Mercurial `?cmd=` wire repository candidate (full decoded path) when
/// the repository name contains `/`.
fn exact_hg_multi_segment_candidate(head: &Head<'_>, room: u64) -> Option<String> {
  hg::wire_repo_candidate(head, room).filter(|repo| repo.contains('/'))
}

/// Extracts the exact multi-segment Git LFS or Git smart/dumb HTTP repository candidate when the
/// stripped repository name contains `/`, never letting a single-segment LFS candidate suppress a
/// multi-segment Git candidate.
fn exact_git_multi_segment_candidate(head: &Head<'_>, room: u64) -> Option<ExactCandidate> {
  if let Some(name) = git::lfs_repo_candidate(head, room).filter(|repo| repo.contains('/')) {
    return Some(ExactCandidate {
      name,
      kind: ExactKind::LfsExact,
    });
  }
  let name = git::http_repo_candidate(head, room).filter(|repo| repo.contains('/'))?;
  Some(ExactCandidate {
    name,
    kind: ExactKind::Git,
  })
}

/// Extracts the `.git`-stripped multi-segment repository alias for a Git LFS request when its
/// exact repository path ends with `.git` and the stripped name still contains `/`.
fn exact_lfs_bare_candidate(head: &Head<'_>, room: u64) -> Option<ExactCandidate> {
  let repo = git::lfs_repo_candidate(head, room)?;
  let bare = repo.strip_suffix(".git")?;
  bare.contains('/').then(|| ExactCandidate {
    name: bare.to_owned(),
    kind: ExactKind::LfsBare,
  })
}

impl<G: Site, H: Site, S: Site + ToolLookup> ToolSites<G, H, S> {
  /// Validates `raw_auth` against connection-local keep-alive `LastProven` (constant-time keyed
  /// 32-byte BLAKE3 digest equality + live `EdgeCache` partition generations + expiry) and borrows
  /// `&git::Proven` with zero heap allocations and zero `Principal` clones.
  fn check_keepalive_auth_ref(&self, raw_auth: &[u8]) -> Option<&git::Proven> {
    let last = self.last_proven.as_ref()?;
    let presented = blake3::Hash::from(keepalive_auth_digest(raw_auth)?);
    if presented != blake3::Hash::from(last.auth_digest)
      || !git::cache::credential_lease_live(&last.lease, daemon_edge::wall_clock_ns)
    {
      return None;
    }
    Some(&last.proven)
  }

  /// Checks connection-local keep-alive `LastProven` against `raw_auth`, recording one keep-alive
  /// auth hit on success.
  fn try_keepalive_auth(&self, raw_auth: &[u8]) -> Option<git::Proven> {
    let proven = self.check_keepalive_auth_ref(raw_auth)?;
    record_keepalive_auth_hit();
    Some(proven.clone())
  }

  /// Installs a newly proven tracked credential onto connection-local `self.last_proven` (when
  /// backed by an edge lease and within `MAX_LINE`) and converts `result` into [`PreAuth`].
  fn finish_tracked_auth(
    &mut self,
    raw_auth: &[u8],
    result: Result<git::ProvenTracked, git::Unproven>,
  ) -> PreAuth {
    match result {
      Ok(tracked) => {
        if let Some(lease) = tracked.lease
          && raw_auth.len() <= slates_http::MAX_LINE
          && let Some(auth_digest) = keepalive_auth_digest(raw_auth)
        {
          self.last_proven = Some(LastProven {
            auth_digest,
            proven: tracked.proven.clone(),
            lease,
          });
        }
        PreAuth::Proven(tracked.proven, tracked.from_l1)
      }
      Err(unproven) => PreAuth::Refused(git::Refused::Unproven(unproven)),
    }
  }

  /// Consumes a request-scoped [`PendingFastAuth`] handoff from [`Site::try_prepare_fast`] so
  /// falling through to [`Site::decide`] never double-counts keep-alive hits or repeats parsing,
  /// SHA-256 hashing, or `EdgeCache` lookup.
  async fn authenticate_from_pending(
    &mut self,
    raw_auth: &[u8],
    pending: PendingFastAuth,
  ) -> Option<PreAuth> {
    match pending {
      PendingFastAuth::ProvenFromL1 => self
        .last_proven
        .as_ref()
        .map(|last| PreAuth::Proven(last.proven.clone(), true)),
      PendingFastAuth::MissedL1 { token_id, bearer } => {
        self.last_proven = None;
        let result = daemon_edge::prove_from_record_tracked(token_id, bearer).await;
        Some(self.finish_tracked_auth(raw_auth, result))
      }
      PendingFastAuth::Refused(refused) => {
        self.last_proven = None;
        Some(PreAuth::Refused(refused))
      }
    }
  }

  /// Proves `head`'s credentials once before any repository lookup so malformed or invalid
  /// credentials never trigger a second parse or lookup. Reuses `self.last_proven` on live
  /// keep-alive hits with 0 ns synchronous invalidation via `EdgeCache` partition generations.
  async fn authenticate_before_lookup(&mut self, head: &Head<'_>) -> PreAuth {
    let pending = self.pending_fast_auth.take();
    let raw_auth = match head.field(b"authorization") {
      Ok(Some(raw)) => raw,
      Ok(None) => {
        self.last_proven = None;
        return PreAuth::Refused(git::Refused::NoCredentials);
      }
      Err(_) => {
        self.last_proven = None;
        return PreAuth::Refused(git::Refused::MalformedCredentials);
      }
    };
    if let Some(pending) = pending
      && let Some(resolved) = self.authenticate_from_pending(raw_auth, pending).await
    {
      return resolved;
    }
    if let Some(proven) = self.try_keepalive_auth(raw_auth) {
      return PreAuth::Proven(proven, true);
    }
    self.last_proven = None;
    let credential = match slates_http_edge::credential::credential(head) {
      Ok(Some(credential)) => credential,
      Ok(None) | Err(CredentialRefused::UnknownScheme) => {
        return PreAuth::Refused(git::Refused::NoCredentials);
      }
      Err(CredentialRefused::Repeated | CredentialRefused::Malformed) => {
        return PreAuth::Refused(git::Refused::MalformedCredentials);
      }
    };
    let result = self.svn.prove_credential_tracked(&credential).await;
    self.finish_tracked_auth(raw_auth, result)
  }

  /// Challenges an unauthenticated or invalid-credential request without inspecting the repository
  /// catalog or re-proving credentials (auth-before-existence).
  async fn dispatch_unauthenticated(
    &mut self,
    head: &Head<'_>,
    secure: bool,
    refused: git::Refused,
  ) -> Decided<ToolExchange<G::Exchange, H::Exchange, S::Exchange>> {
    if is_accepted_git_route(head, self.room) {
      self
        .git
        .decide_unauthenticated(head, secure, refused)
        .await
        .map(ToolExchange::git)
    } else {
      self
        .svn
        .decide_unauthenticated(head, secure, refused)
        .await
        .map(ToolExchange::svn)
    }
  }

  /// Dispatches an already-authenticated `head` by protocol syntax alone.
  async fn dispatch_by_protocol_proven(
    &mut self,
    head: &Head<'_>,
    secure: bool,
    proven: &git::Proven,
  ) -> Decided<ToolExchange<G::Exchange, H::Exchange, S::Exchange>> {
    match classify_route(head, self.room) {
      SiteRoute::Hg => self
        .hg
        .decide_proven(head, secure, proven)
        .await
        .map(ToolExchange::hg),
      SiteRoute::Svn => self
        .svn
        .decide_proven(head, secure, proven)
        .await
        .map(ToolExchange::svn),
      SiteRoute::Git => self
        .git
        .decide_proven(head, secure, proven)
        .await
        .map(ToolExchange::git),
    }
  }

  /// Dispatches an authenticated request for a repository whose registered `tool` is known here.
  async fn dispatch_for_tool(
    &mut self,
    tool: VcsTool,
    head: &Head<'_>,
    secure: bool,
    proven: &git::Proven,
  ) -> Decided<ToolExchange<G::Exchange, H::Exchange, S::Exchange>> {
    match tool {
      VcsTool::Subversion => {
        if svn::dav_request(head, self.room) || matches!(head.method, b"GET" | b"HEAD") {
          self
            .svn
            .decide_proven(head, secure, proven)
            .await
            .map(ToolExchange::svn)
        } else {
          // Non-`!svn` POST (e.g. Git LFS batch or git-upload-pack) against a Subversion
          // repository: GitSite refuses it 404 because the repository is not a Git repository.
          self
            .git
            .decide_proven(head, secure, proven)
            .await
            .map(ToolExchange::git)
        }
      }
      VcsTool::Git => self
        .git
        .decide_proven(head, secure, proven)
        .await
        .map(ToolExchange::git),
      VcsTool::Mercurial => self
        .hg
        .decide_proven(head, secure, proven)
        .await
        .map(ToolExchange::hg),
    }
  }

  /// Dispatches an authenticated multi-segment Git/LFS candidate matched to `VcsTool::Git`.
  async fn dispatch_exact_git_match(
    &mut self,
    kind: ExactKind,
    head: &Head<'_>,
    secure: bool,
    proven: &git::Proven,
  ) -> Decided<ToolExchange<G::Exchange, H::Exchange, S::Exchange>> {
    if kind == ExactKind::LfsBare {
      self.git.set_route_stage(RouteStage::LfsBareFallback);
    }
    self
      .git
      .decide_proven(head, secure, proven)
      .await
      .map(ToolExchange::git)
  }

  /// Propagates `LfsBareFallback` or `FirstAbsent` when a delegated site returns `Answer::Move`.
  fn advance_stage_on_move(
    &mut self,
    answer: &Answer<ToolExchange<G::Exchange, H::Exchange, S::Exchange>>,
  ) {
    if matches!(answer, Answer::Move { .. }) {
      self.stage = if self.git.route_stage() == RouteStage::LfsBareFallback {
        RouteStage::LfsBareFallback
      } else {
        RouteStage::FirstAbsent
      };
    }
  }

  /// Stage `LfsBareFallback`: dispatches directly to `GitSite` with bare-alias resolution forced.
  async fn dispatch_lfs_bare_fallback(
    &mut self,
    head: &Head<'_>,
    secure: bool,
    proven: &git::Proven,
  ) -> Decided<ToolExchange<G::Exchange, H::Exchange, S::Exchange>> {
    self.git.set_route_stage(RouteStage::LfsBareFallback);
    self
      .git
      .decide_proven(head, secure, proven)
      .await
      .map(ToolExchange::git)
  }

  /// Stage `FirstAbsent`: dispatches by protocol syntax and preserves `LfsBareFallback` on move.
  async fn dispatch_after_first_absent(
    &mut self,
    head: &Head<'_>,
    secure: bool,
    proven: &git::Proven,
  ) -> Decided<ToolExchange<G::Exchange, H::Exchange, S::Exchange>> {
    let decided = self.dispatch_by_protocol_proven(head, secure, proven).await;
    self.advance_stage_on_move(&decided.answer);
    decided
  }

  /// Whether `head` is a Git smart HTTP `upload-pack` read for `name` that `self.git` can serve
  /// directly on this non-owner shard from a fresh read-anywhere edge cache.
  fn can_serve_git_read_here(&self, head: &Head<'_>, name: &str) -> bool {
    self.git.can_serve_cached_read(name) && git::is_upload_pack_for(head, self.room, name)
  }

  /// Stage `ExactAbsent` (or `Initial` without a multi-segment candidate): resolves the first path
  /// segment on its owning shard, advancing to `FirstAbsent` if absent or redirected onward.
  async fn decide_first_segment_proven(
    &mut self,
    head: &Head<'_>,
    secure: bool,
    proven: &git::Proven,
  ) -> Decided<ToolExchange<G::Exchange, H::Exchange, S::Exchange>> {
    let Some(first) = svn::first_path_segment(head, self.room) else {
      return self.dispatch_after_first_absent(head, secure, proven).await;
    };
    if let git::Located::Elsewhere(shard) = self.svn.locate_repository(&first) {
      if self.can_serve_git_read_here(head, &first) {
        return self
          .dispatch_for_tool(VcsTool::Git, head, secure, proven)
          .await;
      }
      return Decided {
        answer: Answer::Move { shard },
        proven: true,
      };
    }
    let decided = match self.svn.find_repository(&first) {
      Some(record) => {
        self
          .dispatch_for_tool(record.tool, head, secure, proven)
          .await
      }
      None => {
        self.stage = RouteStage::FirstAbsent;
        self.dispatch_by_protocol_proven(head, secure, proven).await
      }
    };
    self.advance_stage_on_move(&decided.answer);
    decided
  }

  /// Stage `ExactLfsBare`: resolves a `.git`-stripped multi-segment LFS alias on its owning shard,
  /// advancing to `ExactAbsent` (first-segment lookup) if absent.
  async fn decide_exact_lfs_bare(
    &mut self,
    head: &Head<'_>,
    secure: bool,
    proven: &git::Proven,
  ) -> Decided<ToolExchange<G::Exchange, H::Exchange, S::Exchange>> {
    if let Some(candidate) = exact_lfs_bare_candidate(head, self.room) {
      if let git::Located::Elsewhere(shard) = self.svn.locate_repository(&candidate.name) {
        return Decided {
          answer: Answer::Move { shard },
          proven: true,
        };
      }
      if self
        .svn
        .find_repository(&candidate.name)
        .is_some_and(|record| record.tool == VcsTool::Git)
      {
        return self
          .dispatch_exact_git_match(candidate.kind, head, secure, proven)
          .await;
      }
    }
    self.stage = RouteStage::ExactAbsent;
    self.decide_first_segment_proven(head, secure, proven).await
  }

  /// Stage `ExactGit`: checks any multi-segment Git LFS or Git smart/dumb HTTP repository
  /// candidate on its owning shard before falling back to its `.git`-stripped LFS alias
  /// (`ExactLfsBare`) or the first path segment (`ExactAbsent`).
  async fn decide_exact_git_proven(
    &mut self,
    head: &Head<'_>,
    secure: bool,
    proven: &git::Proven,
  ) -> Decided<ToolExchange<G::Exchange, H::Exchange, S::Exchange>> {
    let Some(candidate) = exact_git_multi_segment_candidate(head, self.room) else {
      self.stage = RouteStage::ExactAbsent;
      return self.decide_first_segment_proven(head, secure, proven).await;
    };
    if let git::Located::Elsewhere(shard) = self.svn.locate_repository(&candidate.name) {
      if candidate.kind == ExactKind::Git && self.can_serve_git_read_here(head, &candidate.name) {
        return self
          .dispatch_exact_git_match(candidate.kind, head, secure, proven)
          .await;
      }
      return Decided {
        answer: Answer::Move { shard },
        proven: true,
      };
    }
    if self
      .svn
      .find_repository(&candidate.name)
      .is_some_and(|record| record.tool == VcsTool::Git)
    {
      return self
        .dispatch_exact_git_match(candidate.kind, head, secure, proven)
        .await;
    }
    if candidate.kind == ExactKind::LfsExact && exact_lfs_bare_candidate(head, self.room).is_some()
    {
      self.stage = RouteStage::ExactLfsBare;
      return self.decide_exact_lfs_bare(head, secure, proven).await;
    }
    self.stage = RouteStage::ExactAbsent;
    self.decide_first_segment_proven(head, secure, proven).await
  }

  /// Stage `Initial`: checks any multi-segment Mercurial (`?cmd=`) repository candidate (full
  /// decoded path, strictly longer than any Git/LFS stripped candidate) on its owning shard before
  /// advancing to [`RouteStage::ExactGit`].
  async fn decide_initial_proven(
    &mut self,
    head: &Head<'_>,
    secure: bool,
    proven: &git::Proven,
  ) -> Decided<ToolExchange<G::Exchange, H::Exchange, S::Exchange>> {
    if let Some(decided) = self.hg.decide_cached_proven(head, proven) {
      return decided.map(ToolExchange::hg);
    }
    if let Some(name) = exact_hg_multi_segment_candidate(head, self.room) {
      if let git::Located::Elsewhere(shard) = self.svn.locate_repository(&name) {
        return Decided {
          answer: Answer::Move { shard },
          proven: true,
        };
      }
      if self
        .svn
        .find_repository(&name)
        .is_some_and(|record| record.tool == VcsTool::Mercurial)
      {
        return self
          .hg
          .decide_proven(head, secure, proven)
          .await
          .map(ToolExchange::hg);
      }
    }
    self.stage = RouteStage::ExactGit;
    self.decide_exact_git_proven(head, secure, proven).await
  }

  /// Routes an authenticated request from the current monotonic [`RouteStage`].
  async fn decide_proven_stage(
    &mut self,
    head: &Head<'_>,
    secure: bool,
    proven: &git::Proven,
  ) -> Decided<ToolExchange<G::Exchange, H::Exchange, S::Exchange>> {
    match self.stage {
      RouteStage::LfsBareFallback => self.dispatch_lfs_bare_fallback(head, secure, proven).await,
      RouteStage::FirstAbsent => self.dispatch_after_first_absent(head, secure, proven).await,
      RouteStage::ExactAbsent => self.decide_first_segment_proven(head, secure, proven).await,
      RouteStage::ExactLfsBare => self.decide_exact_lfs_bare(head, secure, proven).await,
      RouteStage::ExactGit => self.decide_exact_git_proven(head, secure, proven).await,
      RouteStage::Initial => self.decide_initial_proven(head, secure, proven).await,
    }
  }
  /// Resolves credentials synchronously for [`Site::try_prepare_fast`]: reuses connection-local
  /// `self.last_proven` on keep-alive hits (`Some(false)`), or probes `L1_CREDS` + shared
  /// `EdgeCache` on fresh connections (`Some(true)`) and installs `self.last_proven`. On a miss or
  /// malformed header, stashes the parsed outcome in `self.pending_fast_auth` so [`Site::decide`]
  /// skips re-parsing `Authorization`, re-hashing SHA-256, and re-scanning `EdgeCache`.
  fn resolve_fast_auth(&mut self, head: &Head<'_>, raw_auth: &[u8]) -> Option<bool> {
    if self.check_keepalive_auth_ref(raw_auth).is_some() {
      return Some(false);
    }
    if !self.l1_fast_auth {
      return None;
    }
    match fast_auth::probe_l1(head, raw_auth)? {
      fast_auth::FastAuthProbe::Proven(proven) => {
        self.last_proven = Some(proven);
        record_cred_l1_hit();
        Some(true)
      }
      fast_auth::FastAuthProbe::Missed { token_id, bearer } => {
        self.pending_fast_auth = Some(PendingFastAuth::MissedL1 { token_id, bearer });
        None
      }
      fast_auth::FastAuthProbe::Refused(refused) => {
        self.pending_fast_auth = Some(PendingFastAuth::Refused(refused));
        None
      }
    }
  }
}

impl<G: Site, H: Site, S: Site + ToolLookup> Site for ToolSites<G, H, S> {
  type Exchange = ToolExchange<G::Exchange, H::Exchange, S::Exchange>;

  fn route_stage(&self) -> RouteStage {
    self.stage
  }

  fn set_route_stage(&mut self, stage: RouteStage) {
    self.stage = stage;
    self.pending_fast_auth = None;
    self.git.set_route_stage(stage);
  }

  fn try_prepare_fast(
    &mut self,
    head: &Head<'_>,
    buffered_body: Option<&[u8]>,
  ) -> Option<FastPrepared> {
    self.pending_fast_auth = None;
    if self.stage != RouteStage::Initial {
      return None;
    }
    let raw_auth = head.field(b"authorization").ok()??;
    let fresh_conn = self.last_proven.is_none();
    let from_l1 = self.resolve_fast_auth(head, raw_auth)?;
    let proven = &self.last_proven.as_ref()?.proven;
    let might_be_hg = matches!(
      head.target,
      slates_http::head::Target::Path { query: Some(q), .. } if hg::query_might_have_cmd(q)
    );
    let prepared = if might_be_hg {
      self.hg.try_prepare_fast_proven(head, buffered_body, proven)
    } else {
      self
        .git
        .try_prepare_fast_proven(head, buffered_body, proven)
    };
    let Some(prepared) = prepared else {
      if from_l1 {
        self.pending_fast_auth = Some(PendingFastAuth::ProvenFromL1);
      }
      return None;
    };
    match (from_l1, fresh_conn) {
      (true, true) => record_try_prepare_fast_req1_hit(),
      (false, _) => record_keepalive_auth_hit(),
      (true, false) => {}
    }
    if might_be_hg {
      record_hg_l1_auth_hit();
    }
    Some(prepared)
  }

  async fn decide(&mut self, head: &Head<'_>, secure: bool) -> Decided<Self::Exchange> {
    let (decided, fast_auth) = match self.authenticate_before_lookup(head).await {
      PreAuth::Proven(proven, fast) => {
        (self.decide_proven_stage(head, secure, &proven).await, fast)
      }
      PreAuth::Refused(refused) => (
        self.dispatch_unauthenticated(head, secure, refused).await,
        false,
      ),
    };
    if fast_auth
      && matches!(
        &decided.answer,
        Answer::Serve {
          exchange: ToolExchange::Hg(_),
          ..
        }
      )
    {
      record_hg_l1_auth_hit();
    }
    if !matches!(decided.answer, Answer::Move { .. }) {
      self.set_route_stage(RouteStage::Initial);
    }
    decided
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
  /// Connections ended because their socket failed, TLS failed, a reply was cut short, or no session or round trip could
  /// be had for them.
  pub(crate) failed: u64,
  /// Connections a refusal ended.
  pub(crate) refused: u64,
  /// Connections this shard moved to their repository's shard.
  pub(crate) moved: u64,
  /// Connections that moved to this shard and took a seat here.
  pub(crate) arrived: u64,
  /// Connections that moved to this shard and were closed with every seat taken and the arrivals' bound reached.
  pub(crate) arrivals_refused: u64,
  /// Cleartext fixed-length (`Content-Length`) replies sent directly via `begin_fixed_head` + `writev`.
  pub(crate) fixed_writev_replies: u64,
}

/// An edge's state on its shard, shared by its listener and its connections through a [`Kept`] handle: what bounds it,
/// the identity it presents, its seats, the waiters for one, every phase's learned waits, and its counts.
/// Nothing in it is lent across a wait.
pub(crate) struct EdgeState {
  /// The edge's bounds.
  bounds: Bounds,
  /// The identity HTTPS presents; none for a cleartext edge on loopback.
  identity: Option<ServingIdentity>,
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
}

impl EdgeState {
  /// An edge's state: `bounds`, and the `identity` an HTTPS edge presents (none for a cleartext edge on loopback).
  pub(crate) fn new(bounds: Bounds, identity: Option<ServingIdentity>) -> EdgeState {
    EdgeState {
      bounds,
      identity,
      seats: RefCell::new(SeatTable::new(bounds.connections)),
      arriving: Cell::new(0),
      waits: RefCell::new(PhaseWaits::default()),
      counts: Cell::new(Counts::default()),
      writes_waiting: Cell::new(0),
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

  /// Removes a cancelled waiter and wakes the next waiter if a seat or overdue target is available.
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

  /// How a waiter stands for a seat (the module doc): a free seat (claimed atomically in O(1)); or, with every seat
  /// taken, the most overdue connection not already being reaped (O(log K), its reap counted, teaching nothing and
  /// backing its phase off); or a wait, its `waker` queued in FIFO order. A first look with every seat taken (`first`)
  /// is counted.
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

  /// The engine for a connection just accepted: over a TLS session of the edge's identity, or cleartext; none when no
  /// session could be made.
  fn connection(&self) -> Option<Connection> {
    self.count(|counts| counts.accepted = counts.accepted.saturating_add(1));
    match &self.identity {
      Some(identity) => identity
        .connection()
        .ok()
        .map(|server| Connection::tls(HttpsSession::new(server), self.bounds.room)),
      None => Some(Connection::clear(self.bounds.room)),
    }
  }
}

/// A connection's seat among those its edge serves at once: claimed atomically when handed out and given back when
/// this drops, however the connection ends, waking one waiter if any waits for one.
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

/// Counter: a loopback HTTP stream whose kernel send/receive buffer reservation was refused.
/// Format: a counter name.
const BUFFER_RESERVE_REFUSED: &str = "vcs_http.buffer_reserve_refused";

/// Claims a free seat on `state` immediately without waiting or reaping; returns `Ok(None)` when
/// every seat on this shard is currently occupied so a multi-shard balanced accept loop can spill
/// the connection to a sibling shard without stalling acceptance across all shards.
fn try_seat_now(state: Kept<EdgeState>) -> Result<Option<Seat>, EdgeRefused> {
  let claimed = state
    .with(EdgeState::claim_free)
    .ok_or(EdgeRefused::StateGone)?;
  Ok(claimed.map(|slot| Seat::from_claimed(state, slot)))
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

thread_local! {
  /// This shard's edge state, once kept here ([`keep_here`]): where a connection that moves here is seated.
  static HERE: Cell<Option<Kept<EdgeState>>> = const { Cell::new(None) };
}

/// Keeps `state` on this shard for its life as the shard's edge (the module doc): the listener's shard keeps the one
/// with the identity, every other shard one without, so a connection that moves to a shard finds its seats there. Called
/// once a shard, at the daemon's start; refused off a shard's thread.
pub(crate) fn keep_here(state: EdgeState) -> Result<Kept<EdgeState>, RtError> {
  let kept = slates_rt::registry::with_current(|context| context.keep(state))
    .ok_or(RtError::NotOnShardThread)??;
  HERE.with(|here| here.set(Some(kept)));
  Ok(kept)
}

/// How long a client of this shard's edge may stay idle between its requests before its connection is overdue: the
/// idle phase's learned bound ([`waits::PhaseWaits::bound_ns`]); none before an idle wait has completed here, or with no
/// edge kept here. An HTTP commit's transaction idle past it is released (A-681; `crate::vcs_store`'s `dav_commits`).
pub(crate) fn idle_bound_ns() -> Option<u64> {
  here()?
    .with(|state| {
      state
        .waits
        .borrow()
        .bound_ns(slates_http_edge::connection::Phase::Idle)
    })
    .flatten()
}

/// This shard's edge state, if one was kept here.
fn here() -> Option<Kept<EdgeState>> {
  HERE.with(Cell::get)
}

/// Format: the status row of the writes this shard's HTTP edge has waiting on their clients now (A-859; main
/// 01a20182's ruling (a) of 2026-11-23 20:08): a reading at the report, not a count, each write from its first pend to
/// its end ([`WriteWaiting`]).
pub(crate) const WRITES_WAITING: &str = "vcs_http.writes_waiting";

/// [`WRITES_WAITING`]'s reading on this shard: none where no edge is kept here.
pub(crate) fn writes_waiting_here() -> u64 {
  here()
    .and_then(|edge| edge.with(EdgeState::writes_waiting))
    .unwrap_or(0)
}

/// A write of the edge waiting on its client, counted live in the edge's state ([`WRITES_WAITING`]) from its first pend
/// until it ends or is dropped, its connection reaped or cancelled included.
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

/// The edge's listener while [`serve`] holds it: its port, logged with the process's monotonic time as the listener goes,
/// however `serve` ends, by its own refusal or its task dropped (main 01a20182's ask of 2026-11-27 17:05: a914's run 3 was
/// refused a connect at 0 ms on a live node's own port, and no "stopped" line said why).
struct Listening {
  /// The port the listener was bound at.
  port: u16,
}

impl Drop for Listening {
  fn drop(&mut self) {
    slates_machine::log_line!(
      "slates-server: the version-control HTTP edge's listener on port {} closed at {} ns",
      self.port,
      slates_machine::clock::monotonic_ns()
    );
  }
}

/// Serves the edge `state` keeps on `listener` until the listener fails or its task ends (the module doc): each
/// connection a child task deciding its requests with a site `site` makes for it, here or on the shard it moves to.
/// Refused at once for a cleartext edge off loopback, and when `state` is not on this shard.
pub(crate) async fn serve<S, M>(
  listener: TcpListener,
  state: Kept<EdgeState>,
  site: M,
) -> Result<(), EdgeRefused>
where
  S: Site + 'static,
  M: Fn() -> S + Clone + Send + 'static,
{
  let address = listener.local_addr().map_err(EdgeRefused::Listener)?;
  let _listening = Listening {
    port: address.port(),
  };
  let secure = state
    .with(|state| state.identity.is_some())
    .ok_or(EdgeRefused::StateGone)?;
  if !secure && !admits_cleartext(address) {
    return Err(EdgeRefused::CleartextOffLoopback);
  }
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
    let Some(connection) = state
      .with(EdgeState::connection)
      .ok_or(EdgeRefused::StateGone)?
    else {
      let _ =
        state.with(|state| state.count(|counts| counts.failed = counts.failed.saturating_add(1)));
      crate::fleet::count_refusal(NO_SESSION);
      continue;
    };
    let seat = seat_for(state).await?;
    let slot = seat.slot;
    match spawn_child(drive(
      stream,
      connection,
      site.clone(),
      seat,
      Tracker::lazy(),
      RouteStage::Initial,
    )) {
      Ok(task) => {
        let _ = state.with(|state| state.set_task(slot, task));
        if detach(task).is_err() {
          slates_machine::log_line!(
            "slates-server: a version-control HTTP connection's task was not detached"
          );
          crate::fleet::count_refusal(NOT_DETACHED);
        }
      }
      // The refused task's future, its seat with it, was dropped: the seat is given back.
      Err(_) => {
        slates_machine::log_line!(
          "slates-server: a version-control HTTP connection's task could not be spawned; the connection closed"
        );
        crate::fleet::count_refusal(SPAWN_REFUSED);
      }
    }
    if step_budget_ns().is_some_and(|budget| now_ns().saturating_sub(batch_start_ns) >= budget) {
      yield_now().await;
      batch_start_ns = now_ns();
    }
  }
}

/// How a wait on a client ended: it never ends at its bound, which only marks its connection overdue.
enum Waited<T> {
  /// It completed after `waited_ns`.
  Done {
    /// What it brought.
    value: T,
    /// How long it waited.
    waited_ns: u64,
  },
  /// The socket failed, or no deadline could be armed (off the shard).
  Failed,
}

/// Why a connection's loop ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Why {
  /// The engine closed it.
  Closed,
  /// The socket failed.
  Failed,
}

/// Whether a connection's loop goes on.
enum Flow {
  /// It does.
  Go,
  /// It ends.
  End(Why),
  /// It goes on on runtime shard `shard`, its head undecided.
  Move(u16),
}

/// Awaits `work` with no end of its own: once `deadline_ns` (on the shard's clock) passes with it still waiting,
/// `overdue` is called, once, and the same work goes on until it ends or its task is reaped (never dropped mid-way, so a
/// write past its deadline loses no byte it handed the kernel). The work's output and whether it was overdue; refused
/// only where no deadline can be armed (off a shard).
pub(crate) async fn awaited<F: Future>(
  work: F,
  deadline_ns: u64,
  mut overdue: impl FnMut(),
) -> Result<(F::Output, bool), RtError> {
  let mut work = std::pin::pin!(work);
  let mut deadline = std::pin::pin!(sleep(deadline_ns.saturating_sub(now_ns())));
  let mut passed = false;
  std::future::poll_fn(|cx| {
    if let Poll::Ready(output) = work.as_mut().poll(cx) {
      return Poll::Ready(Ok((output, passed)));
    }
    if !passed {
      match deadline.as_mut().poll(cx) {
        Poll::Ready(Ok(())) => {
          passed = true;
          overdue();
        }
        Poll::Ready(Err(refusal)) => return Poll::Ready(Err(refusal)),
        Poll::Pending => {}
      }
    }
    Poll::Pending
  })
  .await
}

thread_local! {
  /// Shard-local read scratch buffer shared across all HTTP connections on this shard thread (thread-per-core, zero
  /// locks): a parked connection awaits [`TcpStream::wait_readable`] with zero per-connection read buffer, then
  /// synchronously drains into this scratch via [`TcpStream::read_now`].
  static HTTP_READ_SCRATCH: core::cell::RefCell<Vec<u8>> = const { core::cell::RefCell::new(Vec::new()) };
}

/// What [`Socket::write_future`] tells its caller while writing: the socket filled and now waits on
/// the peer (once, at the first pend after [`WriteWaiting`] is live), or the phase's wait bound
/// passed (once, carrying its [`Overdue`] mark).
enum WriteNotice {
  /// The write pended for the first time and is counted live.
  Pending,
  /// The wait deadline passed while writing.
  Overdue(Overdue),
}

/// Arms a wait deadline for `phase` on `(stream, state, tracker)`, lazily sampling
/// `TcpStream::round_trip` only when `tracker` has no RTT yet and `phase` has no learned samples.
fn arm_phase(
  stream: &TcpStream,
  state: Kept<EdgeState>,
  tracker: &mut Tracker,
  phase: Phase,
) -> Result<(u64, Overdue), ()> {
  if !tracker.has_round_trip() {
    let needs_rt = state
      .with(|edge| edge.with_waits(|waits| tracker.needs_round_trip(phase, waits)))
      .flatten()
      .ok_or(())?;
    if needs_rt {
      let Ok(round_trip) = stream.round_trip() else {
        let _ = state.with(|edge| edge.count(|c| c.failed = c.failed.saturating_add(1)));
        crate::fleet::count_refusal(NO_ROUND_TRIP);
        return Err(());
      };
      tracker.set_round_trip(round_trip);
    }
  }
  let now = now_ns();
  let deadline_ns = state
    .with(|edge| {
      let granularity_ns = edge.bounds.granularity_ns();
      edge.with_waits(|waits| tracker.deadline_ns(phase, now, granularity_ns, waits))
    })
    .flatten()
    .ok_or(())?;
  Ok((deadline_ns, tracker.overdue(phase, deadline_ns)))
}

/// Polls a lazily armed write deadline once a socket write has pended.
fn poll_write_deadline(
  deadline: std::pin::Pin<&mut Option<slates_rt::futures::Sleep>>,
  cx: &mut std::task::Context<'_>,
  overdue: Option<Overdue>,
  passed: &mut bool,
  notify: &mut impl FnMut(WriteNotice),
) -> Result<(), RtError> {
  if *passed {
    return Ok(());
  }
  let Some(timer) = deadline.as_pin_mut() else {
    return Ok(());
  };
  match timer.poll(cx) {
    Poll::Ready(Ok(())) => {
      *passed = true;
      if let Some(mark) = overdue {
        notify(WriteNotice::Overdue(mark));
      }
      Ok(())
    }
    Poll::Ready(Err(refusal)) => Err(refusal),
    Poll::Pending => Ok(()),
  }
}

/// A connection's socket (holds no per-connection read buffer; reads borrow [`HTTP_READ_SCRATCH`] synchronously).
struct Socket {
  /// The stream.
  stream: TcpStream,
}

impl Socket {
  /// Tries one non-blocking read into [`HTTP_READ_SCRATCH`], invoking `on_bytes` synchronously on
  /// non-empty data without arming timers or retaining per-connection scratch storage.
  fn read_now_with(&self, on_bytes: impl FnOnce(&[u8])) -> Result<Option<usize>, RtError> {
    HTTP_READ_SCRATCH.with(|cell| {
      let mut buf = cell.borrow_mut();
      if buf.len() < READ_BYTES {
        buf.resize(READ_BYTES, 0);
      }
      match self.stream.read_now(buf.as_mut_slice()) {
        Ok(Some(n)) => {
          if n > 0 {
            on_bytes(buf.get(..n).unwrap_or_default());
          }
          Ok(Some(n))
        }
        Ok(None) => Ok(None),
        Err(error) => Err(error),
      }
    })
  }

  /// Drives a socket write future (`write_all` or `send_records_vectored`), deferring timer
  /// arming and [`WriteWaiting`] registration until the first `Poll::Pending` so fast non-blocking
  /// writes execute zero timer or RTT syscalls.
  async fn write_future<T>(
    state: Kept<EdgeState>,
    work: impl Future<Output = Result<T, RtError>>,
    mut arm: impl FnMut() -> Result<(u64, Overdue), ()>,
    mut notify: impl FnMut(WriteNotice),
  ) -> (Waited<bool>, bool) {
    let started_ns = now_ns();
    let mut write = std::pin::pin!(work);
    let mut deadline = std::pin::pin!(None::<slates_rt::futures::Sleep>);
    let mut held = None;
    let mut armed_overdue = None;
    let mut passed = false;
    let outcome = std::future::poll_fn(|cx| {
      if let Poll::Ready(written) = write.as_mut().poll(cx) {
        return Poll::Ready(Ok((written.map(|_| held.is_some()), passed)));
      }
      if held.is_none() {
        held = Some(WriteWaiting::begin(state));
        notify(WriteNotice::Pending);
        match arm() {
          Ok((deadline_ns, overdue)) => {
            armed_overdue = Some(overdue);
            deadline.set(Some(sleep(deadline_ns.saturating_sub(now_ns()))));
          }
          Err(()) => return Poll::Ready(Err(RtError::NotOnShardThread)),
        }
      }
      if let Err(refusal) = poll_write_deadline(
        deadline.as_mut(),
        cx,
        armed_overdue,
        &mut passed,
        &mut notify,
      ) {
        return Poll::Ready(Err(refusal));
      }
      Poll::Pending
    })
    .await;
    waited(outcome, started_ns)
  }
}

/// A wait's outcome: the work's own when it ended (an error is a failure), and whether it was overdue.
type Raced<T> = Result<(Result<T, RtError>, bool), RtError>;

/// How a wait begun at `started_ns` ended, from its outcome, and whether it was overdue.
fn waited<T>(outcome: Raced<T>, started_ns: u64) -> (Waited<T>, bool) {
  match outcome {
    Ok((Ok(value), overdue)) => (
      Waited::Done {
        value,
        waited_ns: now_ns().saturating_sub(started_ns),
      },
      overdue,
    ),
    Ok((Err(_), overdue)) => (Waited::Failed, overdue),
    Err(_) => (Waited::Failed, false),
  }
}

/// A service a decided request started, whether its reply is the head alone, and whether its reply's fields were asked.
struct Started<E> {
  /// The exchange.
  exchange: E,
  /// Whether the reply is the head alone.
  head_only: bool,
  /// Whether the exchange's reply fields have been asked for and given to the engine.
  fields_given: bool,
  /// Body runs already handed to the exchange for this request: the first run avoids a pointless yield so
  /// single-packet POSTs proceed straight to `body_end`, while multi-run uploads yield cooperatively between runs.
  body_runs: usize,
  /// Whether this exchange has already returned `Ok(true)` from `reply`, so even its terminal run yields and counts
  /// `REPLY_YIELDS` while single-shot replies skip the trailing yield.
  streamed: bool,
}

/// One connection's parts beside its engine: its socket, its edge and seat, its waits, its site and the service its
/// request started.
struct Parts<S: Site> {
  /// The socket.
  socket: Socket,
  /// The edge.
  state: Kept<EdgeState>,
  /// Its seat.
  slot: usize,
  /// The connection's waits.
  tracker: Tracker,
  /// The site deciding its requests.
  site: S,
  /// Whether the connection is TLS.
  secure: bool,
  /// The service the request being served started.
  service: Option<Started<S::Exchange>>,
  /// The reply's run being handed on.
  reply: Vec<u8>,
  /// Reusable header-slice backing storage recycled across keep-alive `Connection::head_with` calls
  /// (zero per-request allocations, capped at `KEEP_ALIVE_BUF_CAP`).
  head_fields: Vec<Field<'static>>,
  /// Timestamp sampled at the end of a `Parts::read` that landed in `Phase::Head`, consumed once
  /// by `Parts::decide` in the same turn so warm keep-alive requests skip a redundant clock read
  /// without ever carrying a stale `Phase::Body`/`Phase::Handshake` timestamp across pipelined turns.
  turn_ns: Option<u64>,
  /// Whether [`Self::reserve_stream_buffers`] has already run on this connection, avoiding repeat
  /// `getsockname`/`setsockopt`/`getsockopt` syscalls across keep-alive streaming replies.
  stream_buffers_reserved: bool,
  /// The bytes the connection has written on this shard: what an abnormal end logs beside its reason ([`count_end`]).
  written: u64,
}

impl<S: Site> Parts<S> {
  /// Runs `f` over the connection's waits and the edge's learned ones; none off the edge's shard.
  fn learning<R>(&mut self, f: impl FnOnce(&mut Tracker, &mut PhaseWaits) -> R) -> Option<R> {
    let tracker = &mut self.tracker;
    self
      .state
      .with(|state| state.with_waits(|waits| f(tracker, waits)))
      .flatten()
  }

  /// Where a wait in `phase` starting now passes its bound ([`Tracker::deadline_ns`]), and the mark its connection takes
  /// then: `Err` off the edge's shard, where no wait can be kept.
  fn armed(&mut self, phase: Phase) -> Result<(u64, Overdue), ()> {
    arm_phase(&self.socket.stream, self.state, &mut self.tracker, phase)
  }

  /// A wait ended: its overdue mark, if it took one, cleared; and, completed, it is heard in `phase` (however late).
  fn settle<T>(&mut self, phase: Phase, (waited, overdue): (Waited<T>, bool)) -> Result<T, Why> {
    if overdue {
      let slot = self.slot;
      let _ = self.state.with(|state| state.mark(slot, None));
    }
    match waited {
      Waited::Done { value, waited_ns } => {
        let _ = self.learning(|tracker, waits| tracker.heard(phase, waited_ns, waits));
        Ok(value)
      }
      Waited::Failed => {
        self.tracker.abandon();
        Err(Why::Failed)
      }
    }
  }

  /// Records a whole-phase transition when `self.tracker` needs one, skipping no-op `EdgeState`
  /// borrows on steady-state silence waits (`Phase::Body`, `Phase::Reply`, etc.).
  fn observe_phase(&mut self, phase: Phase, at_ns: u64) {
    if self.tracker.needs_observe(phase) {
      let _ = self.learning(|tracker, waits| tracker.observe(phase, at_ns, waits));
    }
  }

  /// Writes what the engine has to send, within the phase's wait: its output lent, written, then handed back, so the
  /// connection's buffer is kept for the next turn and a long reply makes no allocation a run (A-830).
  async fn write(&mut self, connection: &mut Connection) -> Flow {
    self.turn_ns = None;
    let phase = connection.phase();
    if self.tracker.needs_observe(phase) {
      let now = now_ns();
      let _ = self.learning(|tracker, waits| tracker.observe(phase, now, waits));
    }
    let bytes = u64::try_from(connection.output().len()).unwrap_or(u64::MAX);
    self.written = self.written.saturating_add(bytes);
    let waited = {
      let Self {
        socket,
        state,
        slot,
        tracker,
        service,
        ..
      } = self;
      let state = *state;
      let slot = *slot;
      let stream = &socket.stream;
      let notify = move |notice: WriteNotice| match notice {
        WriteNotice::Pending => {
          if let Some(started) = service.as_mut() {
            started.exchange.write_waits();
          }
        }
        WriteNotice::Overdue(overdue) => {
          let _ = state.with(|edge| edge.mark(slot, Some(overdue)));
          if let Some(started) = service.as_mut() {
            started.exchange.reply_overdue();
          }
        }
      };
      Socket::write_future(
        state,
        stream.write_all(connection.output()),
        || arm_phase(stream, state, tracker, phase),
        notify,
      )
      .await
    };
    connection.written();
    self.finish_write_pacing(phase, bytes, waited)
  }

  /// Settles a completed write wait and notifies the active exchange of socket pacing (`A-859`).
  fn finish_write_pacing(
    &mut self,
    phase: Phase,
    bytes: u64,
    waited: (Waited<bool>, bool),
  ) -> Flow {
    let took = match &waited.0 {
      Waited::Done { waited_ns, .. } => Some(*waited_ns),
      Waited::Failed => None,
    };
    match self.settle(phase, waited) {
      Ok(pended) => {
        if let (Some(ns), Some(started)) = (took, self.service.as_mut()) {
          started.exchange.sent(crate::vcs_store::upload::Sent {
            bytes,
            ns,
            waited: pended,
          });
        }
        Flow::Go
      }
      Err(why) => Flow::End(why),
    }
  }

  /// Reads within the phase's wait (fast non-blocking `read_now` before arming timers) and hands
  /// the bytes, or the client's close, to the engine.
  async fn read(&mut self, connection: &mut Connection) -> Flow {
    self.turn_ns = None;
    let phase = connection.phase();
    let started_ns = now_ns();
    self.observe_phase(phase, started_ns);
    let mut receiving_ns = 0_u64;
    let (waited, done_ns) = self
      .read_until_bytes(connection, phase, started_ns, &mut receiving_ns)
      .await;
    match waited {
      (Waited::Done { value: 0, .. }, overdue) => {
        if overdue {
          let slot = self.slot;
          let _ = self.state.with(|state| state.mark(slot, None));
        }
        // The client left: whatever it was waited for, the wait's true length is unknown, so it teaches nothing.
        self.tracker.abandon();
        connection.peer_closed();
        return Flow::Go;
      }
      waited => {
        if let Err(why) = self.settle(phase, waited) {
          return Flow::End(why);
        }
      }
    }
    if phase == Phase::Handshake {
      // The edge's own work on the handshake (its key exchange, its signature, its records), which the client's share
      // of the handshake matches: added to the connection's first measurement while the handshake runs ([`waits`]).
      self.tracker.worked(done_ns.saturating_sub(receiving_ns));
    }
    // The bytes may have ended a whole phase: the first byte of a request ends its idleness and begins its head.
    let after = connection.phase();
    self.observe_phase(after, done_ns);
    self.turn_ns = (after == Phase::Head).then_some(done_ns);
    Flow::Go
  }

  /// Loops non-blocking `read_now_with` and lazily armed `wait_readable` until bytes or EOF arrive,
  /// returning `(waited, done_ns)` so callers reuse the completion timestamp without a redundant
  /// clock read.
  async fn read_until_bytes(
    &mut self,
    connection: &mut Connection,
    phase: Phase,
    started_ns: u64,
    receiving_ns: &mut u64,
  ) -> ((Waited<usize>, bool), u64) {
    let mut marked = false;
    let mut armed = None;
    let time_handshake = phase == Phase::Handshake;
    loop {
      match self.socket.read_now_with(|bytes| {
        if time_handshake {
          *receiving_ns = now_ns();
        }
        connection.receive(bytes);
      }) {
        Ok(Some(value)) => {
          let done_ns = now_ns();
          return (
            (
              Waited::Done {
                value,
                waited_ns: done_ns.saturating_sub(started_ns),
              },
              marked,
            ),
            done_ns,
          );
        }
        Err(_) => return ((Waited::Failed, marked), 0),
        Ok(None) => {}
      }
      let Ok((deadline_ns, overdue)) = self.arm_once(&mut armed, phase) else {
        return ((Waited::Failed, marked), 0);
      };
      let (state, slot) = (self.state, self.slot);
      let service = &mut self.service;
      let conn = &mut *connection;
      let marker = move || {
        let _ = state.with(|edge| edge.mark(slot, Some(overdue)));
        if let Some(started) = service.as_mut() {
          started.exchange.body_overdue();
        }
        if phase == Phase::Idle {
          conn.release_idle_buffers();
        }
      };
      match awaited(self.socket.stream.wait_readable(), deadline_ns, marker).await {
        Ok((Ok(()), was_overdue)) => marked |= was_overdue,
        Ok((Err(_), was_overdue)) => return ((Waited::Failed, marked | was_overdue), 0),
        Err(_) => return ((Waited::Failed, marked), 0),
      }
    }
  }

  /// Lazily arms `(deadline_ns, overdue)` once per read wait.
  fn arm_once(
    &mut self,
    armed: &mut Option<(u64, Overdue)>,
    phase: Phase,
  ) -> Result<(u64, Overdue), ()> {
    if let Some(pair) = *armed {
      return Ok(pair);
    }
    let pair = self.armed(phase)?;
    *armed = Some(pair);
    Ok(pair)
  }

  /// Recycles `self.head_fields` into a fresh lifetime-scoped `Vec<Field<'a>>` in-place via
  /// std's `Vec::into_iter().map(...).collect()` specialization (zero heap allocations, zero
  /// `unsafe`).
  fn take_head_fields<'a>(&mut self) -> Vec<Field<'a>> {
    std::mem::take(&mut self.head_fields)
      .into_iter()
      .map(|_| (&[][..], &[][..]))
      .collect()
  }

  /// Returns a drained `Vec<Field<'_>>` back to `self.head_fields` for keep-alive reuse, dropping
  /// oversized allocations past `KEEP_ALIVE_BUF_CAP`.
  fn return_head_fields(&mut self, mut fields: Vec<Field<'_>>) {
    let cap_bytes = fields
      .capacity()
      .saturating_mul(core::mem::size_of::<Field<'static>>());
    if cap_bytes > KEEP_ALIVE_BUF_CAP {
      self.head_fields = Vec::new();
    } else {
      fields.clear();
      self.head_fields = fields.into_iter().map(|_| (&[][..], &[][..])).collect();
    }
  }

  /// Asks the site to decide the whole head, taking the zero-allocation cached fast path when
  /// available and falling through to the full async site decision otherwise.
  async fn decide(&mut self, connection: &mut Connection) -> Flow {
    let now = self.turn_ns.take().unwrap_or_else(now_ns);
    // The head is whole: its wait completed.
    let _ = self.learning(|tracker, waits| tracker.end(now, waits));
    let buffered_body = connection.buffered_body();
    let reused = self.take_head_fields();
    let (decided, is_head) = match connection.head_with(reused) {
      Some(head) => {
        if let Some(prepared) = self.site.try_prepare_fast(&head, buffered_body) {
          self.return_head_fields(head.fields);
          let _ = self.learning(|tracker, waits| tracker.prove(waits));
          return self.execute_fast_prepared(connection, prepared, now).await;
        }
        let is_head = head.method == HEAD;
        let decided = self.site.decide(&head, self.secure).await;
        self.return_head_fields(head.fields);
        (decided, is_head)
      }
      None => (
        Decided {
          answer: Answer::Refuse {
            status: Status::INTERNAL_SERVER_ERROR,
            fields: Fields::new(),
          },
          proven: false,
        },
        false,
      ),
    };
    if decided.proven {
      let _ = self.learning(|tracker, waits| tracker.prove(waits));
    }
    match decided.answer {
      Answer::Move { shard } => return Flow::Move(shard),
      Answer::Serve {
        fields,
        head_only,
        status,
        exchange,
      } => self.decide_serve(connection, fields, (head_only, is_head, status), exchange),
      Answer::Refuse { status, fields } => {
        self.site.set_route_stage(RouteStage::Initial);
        self.service = None;
        connection.decide(Decision::Refuse { status, fields });
      }
      Answer::RefuseWithBody {
        status,
        fields,
        body,
      } => {
        self.site.set_route_stage(RouteStage::Initial);
        self.service = None;
        connection.decide(Decision::RefuseWithBody {
          status,
          fields,
          body,
        });
      }
    }
    Flow::Go
  }

  /// Executes a pre-validated [`FastPrepared`] cached reply directly against `connection` and
  /// `self.socket`: uses single-syscall non-blocking `write_vectored_now` directly from the
  /// borrowed cache slice on cleartext (copying only an unwritten remainder on partial write or
  /// `WouldBlock`), and streams directly into rustls without intermediate body clones on TLS.
  async fn execute_fast_prepared(
    &mut self,
    connection: &mut Connection,
    prepared: FastPrepared,
    started_ns: u64,
  ) -> Flow {
    self.site.set_route_stage(RouteStage::Initial);
    self.service = None;
    let (fields, head_only, consume_body, body_len) = prepared.meta();
    let len_u64 = u64::try_from(body_len).unwrap_or(u64::MAX);
    connection.decide_fixed_static(Status::OK, fields, head_only, len_u64, consume_body);
    if connection.phase() != Phase::Reply {
      return Flow::Go;
    }
    if connection.secure() {
      let sealed = prepared.with_body(|body| {
        if !head_only && !body.is_empty() {
          connection.reply(body);
        }
        connection.reply_end();
      });
      if sealed.is_none() {
        connection.abort_fixed_write();
        return Flow::End(Why::Failed);
      }
      return Flow::Go;
    }
    self
      .execute_fast_cleartext(connection, prepared, head_only, body_len, started_ns)
      .await
  }

  /// Cleartext non-blocking `writev` path for [`Self::execute_fast_prepared`], falling back to
  /// async `Socket::write_future` only for unwritten remainder bytes on `WouldBlock`/short writes.
  async fn execute_fast_cleartext(
    &mut self,
    connection: &mut Connection,
    prepared: FastPrepared,
    head_only: bool,
    body_len: usize,
    started_ns: u64,
  ) -> Flow {
    let wire_body_len = if head_only { 0 } else { body_len };
    if !connection.admit_fixed_chunk(wire_body_len) {
      return Flow::Go;
    }
    let Some(fixed) = connection.begin_fixed_head() else {
      return Flow::Go;
    };
    let head = fixed.head;
    let send_body = fixed.send_body;
    let outcome = try_write_fast_prepared(
      &self.socket.stream,
      head,
      send_body,
      prepared,
      &mut self.reply,
    );
    match outcome {
      FastWrite::Whole { total, vectored } => {
        let total_u64 = u64::try_from(total).unwrap_or(u64::MAX);
        self.written = self.written.saturating_add(total_u64);
        let waited_ns = now_ns().saturating_sub(started_ns);
        let _ = self.learning(|tracker, waits| tracker.heard(Phase::Reply, waited_ns, waits));
        if connection.finish_fixed_write() && vectored {
          self.count_fixed_writev_reply();
        }
        Flow::Go
      }
      FastWrite::Partial { total, vectored } => {
        self
          .finish_fast_partial_write(connection, total, vectored)
          .await
      }
      FastWrite::Error => {
        self.tracker.abandon();
        connection.abort_fixed_write();
        Flow::End(Why::Failed)
      }
    }
  }

  /// Completes any unwritten remainder copied into `self.reply` after a partial or `WouldBlock`
  /// non-blocking `writev` in [`Self::execute_fast_cleartext`].
  async fn finish_fast_partial_write(
    &mut self,
    connection: &mut Connection,
    total: usize,
    vectored: bool,
  ) -> Flow {
    let total_u64 = u64::try_from(total).unwrap_or(u64::MAX);
    self.written = self.written.saturating_add(total_u64);
    let waited = {
      let Self {
        socket,
        state,
        slot,
        tracker,
        reply,
        ..
      } = self;
      let state = *state;
      let slot = *slot;
      let stream = &socket.stream;
      let notify = move |notice: WriteNotice| {
        if let WriteNotice::Overdue(overdue) = notice {
          let _ = state.with(|edge| edge.mark(slot, Some(overdue)));
        }
      };
      Socket::write_future(
        state,
        stream.write_all(reply.as_slice()),
        || arm_phase(stream, state, tracker, Phase::Reply),
        notify,
      )
      .await
    };
    clear_bounded_reply(&mut self.reply);
    let flow = self.finish_write_pacing(Phase::Reply, total_u64, waited);
    if matches!(flow, Flow::End(_)) {
      connection.abort_fixed_write();
      return flow;
    }
    if connection.finish_fixed_write() && vectored {
      self.count_fixed_writev_reply();
    }
    Flow::Go
  }

  /// Installs a served exchange on `connection`, promoting bodyless fixed-length replies straight
  /// into [`Decision::ServeFixed`] (exact `Content-Length` + cleartext `writev`).
  fn decide_serve(
    &mut self,
    connection: &mut Connection,
    fields: Fields,
    (head_only, is_head, status): (bool, bool, StatusMode),
    exchange: S::Exchange,
  ) {
    self.site.set_route_stage(RouteStage::Initial);
    let fixed_len = (!connection.has_request_body() && exchange.head_fields_complete())
      .then(|| exchange.fixed_reply_len())
      .flatten();
    if let Some(length) = fixed_len {
      let reply_status = exchange.reply_status();
      self.service = Some(Started {
        exchange,
        head_only: head_only || is_head,
        fields_given: true,
        body_runs: 0,
        streamed: false,
      });
      connection.decide(Decision::ServeFixed {
        status: reply_status,
        fields,
        head_only,
        length,
      });
    } else {
      let body_room = exchange.body_room();
      self.service = Some(Started {
        exchange,
        head_only: head_only || is_head,
        fields_given: false,
        body_runs: 0,
        streamed: false,
      });
      connection.decide(Decision::Serve {
        fields,
        head_only,
        status,
        body_room,
      });
    }
    if !matches!(connection.phase(), Phase::Body | Phase::Reply) {
      self.service = None;
    }
  }

  /// Hands one run of the request's body to the service.
  async fn take_body(&mut self, run: &[u8]) -> Result<(), Failed> {
    match self.service.as_mut() {
      Some(started) => started.exchange.body(run).await,
      None => Err(Failed(Status::INTERNAL_SERVER_ERROR)),
    }
  }

  /// Tells the engine whether the service took the body's run, yielding after the first run so multi-chunk uploads
  /// share the shard while single-packet POSTs avoid an extra queue round-trip before `body_end`.
  async fn body_taken(&mut self, connection: &mut Connection, taken: Result<(), Failed>) -> Flow {
    let mut should_yield = false;
    match taken {
      Ok(()) => {
        connection.body_taken();
        if let Some(started) = self.service.as_mut() {
          started.body_runs = started.body_runs.saturating_add(1);
          should_yield = started.body_runs > 1;
          self.reply.clear();
          started.exchange.interim(&mut self.reply);
          connection.interim(&self.reply);
        }
      }
      Err(Failed(status)) => {
        slates_machine::log_line!(
          "slates-server: a version-control HTTP request's body was refused {status:?}"
        );
        self.service = None;
        connection.fail(status);
      }
    }
    if should_yield {
      yield_now().await;
    }
    Flow::Go
  }

  /// Tells the service the request's body ended.
  async fn body_end(&mut self, connection: &mut Connection) -> Flow {
    let gone = ClientGone::watching(&self.socket.stream);
    let ended = match self.service.as_mut() {
      Some(started) => started.exchange.body_end(gone).await,
      None => Err(Failed(Status::INTERNAL_SERVER_ERROR)),
    };
    if let Err(Failed(status)) = ended {
      slates_machine::log_line!(
        "slates-server: a version-control HTTP request's end was refused {status:?}"
      );
      self.service = None;
      connection.fail(status);
    }
    Flow::Go
  }

  /// Sends the service's reply status and reply fields to the engine once before the first reply run; returns `false`
  /// when the request was failed or left the reply phase.
  async fn give_reply_fields(&mut self, connection: &mut Connection) -> bool {
    let Some(started) = self.service.as_mut() else {
      connection.fail(Status::INTERNAL_SERVER_ERROR);
      return false;
    };
    if started.fields_given {
      return true;
    }
    started.fields_given = true;
    connection.reply_status(started.exchange.reply_status());
    // A status the engine refused (another than `200` on a streamed route, or one no reply's content may follow)
    // failed the request.
    if connection.phase() != Phase::Reply {
      self.service = None;
      return false;
    }
    match started.exchange.reply_fields().await {
      Ok(fields) => {
        connection.reply_fields(fields);
        if connection.phase() != Phase::Reply {
          self.service = None;
          return false;
        }
        if let Some(length) = started.exchange.fixed_reply_len() {
          connection.reply_length(length);
          if connection.phase() != Phase::Reply {
            self.service = None;
            return false;
          }
        }
        true
      }
      Err(Failed(status)) => {
        self.service = None;
        connection.fail(status);
        false
      }
    }
  }

  /// Sizes a loopback socket's kernel send buffer (`SO_SNDBUF`) once per connection when it first
  /// enters multi-turn or fixed-chunk reply streaming: derives a multi-MiB target
  /// (`large_class_bytes * 4`, covering two in-flight write bursts plus two peer-drain bursts) and
  /// clamps directly against `TcpStream::probed_max_sockbuf_bytes(target)` (single `setsockopt`
  /// with one `Bounds::room` fallback; receive buffer left untouched for send-only streaming, and
  /// Linux TCP autotuning left unlocked). Non-loopback connections are left untouched so
  /// macOS/Windows kernel WAN TCP buffer autosizing stays active; failures are counted rather than
  /// discarded.
  fn reserve_stream_buffers(&mut self) {
    if self.stream_buffers_reserved {
      return;
    }
    self.stream_buffers_reserved = true;
    let Ok(local) = self.socket.stream.local_addr() else {
      return;
    };
    if !local.ip().is_loopback() {
      return;
    }
    if let Some(room) = self.state.with(|state| state.bounds.room)
      && let Ok(floor) = usize::try_from(room)
      && !reserve_loopback_stream_buffers(&self.socket.stream, floor)
    {
      crate::fleet::count_refusal(BUFFER_RESERVE_REFUSED);
    }
  }

  /// Passes the service's next reply run to the engine, or the reply's end, flushing ready socket
  /// bytes before yielding on streamed runs so the kernel drains data in parallel with the yield.
  /// On cleartext fixed-length replies, writes the exact `Content-Length` head and body directly
  /// via `send_records_vectored` / `write_all` without chunked framing or intermediate copies.
  async fn reply(&mut self, connection: &mut Connection) -> Flow {
    if !self.give_reply_fields(connection).await {
      return Flow::Go;
    }
    if connection.can_begin_fixed_head() {
      return self.reply_fixed_cleartext(connection).await;
    }
    let Some(started) = self.service.as_mut() else {
      connection.fail(Status::INTERNAL_SERVER_ERROR);
      return Flow::Go;
    };
    if started.head_only {
      self.service = None;
      connection.reply_end();
      return Flow::Go;
    }
    let gone = ClientGone::watching(&self.socket.stream);
    let was_streamed = started.streamed;
    let mut wrote_any = false;
    let outcome = started
      .exchange
      .reply_into(&mut self.reply, gone, |chunk| {
        if !chunk.is_empty() {
          wrote_any = true;
          connection.reply(chunk);
        }
      })
      .await;
    let should_yield = self.settle_reply_run(connection, outcome, (was_streamed, wrote_any));
    if should_yield {
      if matches!(connection.next_step(), Next::Write)
        && let Flow::End(why) = self.write(connection).await
      {
        return Flow::End(why);
      }
      yield_reply_run().await;
    }
    Flow::Go
  }

  /// Writes a cleartext fixed-length (`Content-Length: N`) reply directly to the socket, using one
  /// `writev` syscall (`TcpStream::send_records_vectored`) for contiguous cached slices or `[head,
  /// first_chunk]` + zero-chunked raw writes with fair `others_waiting()` pacing for large cached
  /// packs/bundles.
  async fn reply_fixed_cleartext(&mut self, connection: &mut Connection) -> Flow {
    let phase = connection.phase();
    let has_slices = self.service.as_ref().is_some_and(|started| {
      started.head_only
        || started.exchange.fixed_reply_len() == Some(0)
        || started.exchange.fixed_reply_slices().is_some()
    });
    if has_slices {
      self.reply_fixed_slices(connection, phase).await
    } else {
      self.reply_fixed_chunks(connection, phase).await
    }
  }

  /// Wire body byte length of a contiguous slice reply (`0` for `HEAD` or zero-length replies).
  fn fixed_slices_body_len(&self) -> usize {
    self
      .service
      .as_ref()
      .filter(|started| !started.head_only && started.exchange.fixed_reply_len() != Some(0))
      .and_then(|started| started.exchange.fixed_reply_slices())
      .map_or(0, |(first, second)| {
        first.len().saturating_add(second.len())
      })
  }

  /// Writes `[head]` (`HEAD`/empty via `write_all`) or `[head, first, second]` in one vectored
  /// `writev` syscall directly from borrowed cached buffers without copying into
  /// `Connection::output`. Validates body length via [`Connection::admit_fixed_chunk`] BEFORE
  /// emitting any wire bytes (answering a clean `500 Internal Server Error` on pre-head overrun),
  /// aborts explicitly on write failure (including `HEAD`), and counts `fixed_writev_replies`
  /// strictly on completed vectored writes.
  async fn reply_fixed_slices(&mut self, connection: &mut Connection, phase: Phase) -> Flow {
    if !connection.admit_fixed_chunk(self.fixed_slices_body_len()) {
      self.service = None;
      return Flow::Go;
    }
    let Some(fixed) = connection.begin_fixed_head() else {
      self.service = None;
      return Flow::Go;
    };
    let head = fixed.head;
    let send_body = fixed.send_body;
    let (vectored, total_bytes, waited, pended) = {
      let Self {
        socket,
        state,
        slot,
        tracker,
        service,
        ..
      } = self;
      let (first, second) = if send_body {
        service
          .as_ref()
          .and_then(|started| started.exchange.fixed_reply_slices())
          .unwrap_or((&[], &[]))
      } else {
        (&[][..], &[][..])
      };
      let vectored = !first.is_empty() || !second.is_empty();
      let body_written =
        u64::try_from(first.len().saturating_add(second.len())).unwrap_or(u64::MAX);
      let total_bytes = u64::try_from(head.len())
        .unwrap_or(u64::MAX)
        .saturating_add(body_written);
      let (waited, pended) = write_fixed_vectored(
        (&socket.stream, *state, *slot, tracker),
        phase,
        (head, first, second),
      )
      .await;
      (vectored, total_bytes, waited, pended)
    };
    self.written = self.written.saturating_add(total_bytes);
    let flow = self.finish_write_pacing(phase, total_bytes, waited);
    if pended && let Some(started) = self.service.as_mut() {
      started.exchange.write_waits();
    }
    if matches!(flow, Flow::End(_)) {
      self.service = None;
      connection.abort_fixed_write();
      return flow;
    }
    self.service = None;
    if connection.finish_fixed_write() && vectored {
      self.count_fixed_writev_reply();
    }
    Flow::Go
  }

  /// Streams a multi-chunk cleartext fixed-length reply (cached Git pack / Hg bulk bundle) directly
  /// via [`Exchange::reply_into`] (`[head, first_chunk]` in one non-blocking `writev` followed by
  /// direct non-blocking `write_now` slices straight from the borrowed chunk without copying into
  /// `self.reply`), reusing `self.reply` as the `WouldBlock` tail buffer across every chunk and
  /// admitting every chunk via [`Connection::admit_fixed_chunk`] BEFORE writing so an over-length
  /// chunk aborts cleanly without emitting excess bytes onto a keep-alive stream.
  async fn reply_fixed_chunks(&mut self, connection: &mut Connection, phase: Phase) -> Flow {
    self.reserve_stream_buffers();
    let mut head_written = false;
    let mut used_vectored = false;
    let mut burst_start_ns = now_ns();
    let mut pending_tail = core::mem::take(&mut self.reply);
    let mut scratch = Vec::new();
    let mut early = None;
    loop {
      pending_tail.clear();
      match self
        .emit_fixed_chunk_direct(
          connection,
          phase,
          (&mut head_written, &mut used_vectored),
          (&mut scratch, &mut pending_tail),
        )
        .await
      {
        FixedChunkStep::More => pace_fixed_chunks(&mut burst_start_ns).await,
        FixedChunkStep::Done => break,
        FixedChunkStep::Early(flow) => {
          early = Some(flow);
          break;
        }
      }
    }
    clear_bounded_reply(&mut pending_tail);
    self.reply = pending_tail;
    if let Some(flow) = early {
      return flow;
    }
    self.service = None;
    if connection.finish_fixed_write() && used_vectored {
      self.count_fixed_writev_reply();
    }
    Flow::Go
  }

  /// Pulls one chunk via [`Exchange::reply_into`] and writes it synchronously straight from the
  /// borrowed `&[u8]` slice (`write_vectored_now` / `write_now`), staging any unwritten tail on
  /// `WouldBlock` into the caller's reused `pending_tail` buffer (`self.reply`) without per-chunk
  /// allocation.
  async fn emit_fixed_chunk_direct(
    &mut self,
    connection: &mut Connection,
    phase: Phase,
    (head_written, used_vectored): (&mut bool, &mut bool),
    (scratch, pending_tail): (&mut Vec<u8>, &mut Vec<u8>),
  ) -> FixedChunkStep {
    let started_ns = now_ns();
    let mut direct = DirectChunk::None;
    let more = {
      let Self {
        socket, service, ..
      } = self;
      let Some(started) = service.as_mut() else {
        return FixedChunkStep::Early(self.abort_fixed_chunks(
          connection,
          *head_written,
          Status::INTERNAL_SERVER_ERROR,
        ));
      };
      let gone = ClientGone::watching(&socket.stream);
      let stream = &socket.stream;
      match started
        .exchange
        .reply_into(scratch, gone, |chunk| {
          direct = try_write_direct_chunk(
            stream,
            connection,
            chunk,
            head_written,
            used_vectored,
            pending_tail,
          );
        })
        .await
      {
        Ok(more) => more,
        Err(Failed(status)) => {
          return FixedChunkStep::Early(self.abort_fixed_chunks(connection, *head_written, status));
        }
      }
    };
    self
      .settle_direct_chunk(
        connection,
        phase,
        (direct, more, started_ns),
        head_written,
        pending_tail,
      )
      .await
  }

  /// Settles the outcome of one synchronous direct chunk write in [`Self::emit_fixed_chunk_direct`],
  /// finishing any unwritten tail asynchronously and updating pacing / `Exchange::sent`.
  async fn settle_direct_chunk(
    &mut self,
    connection: &mut Connection,
    phase: Phase,
    (direct, more, started_ns): (DirectChunk, bool, u64),
    head_written: &mut bool,
    pending_tail: &[u8],
  ) -> FixedChunkStep {
    match direct {
      DirectChunk::None => {
        if !more && !*head_written {
          return self
            .emit_empty_fixed_head(connection, phase, head_written)
            .await;
        }
      }
      DirectChunk::AdmitFailed => {
        if let Some(started) = self.service.as_mut() {
          started.exchange.reject_emitted_chunk();
        }
        self.service = None;
        return FixedChunkStep::Early(Flow::Go);
      }
      DirectChunk::HeadFailed | DirectChunk::SocketError => {
        if let Some(started) = self.service.as_mut() {
          started.exchange.reject_emitted_chunk();
        }
        self.service = None;
        connection.abort_fixed_write();
        return FixedChunkStep::Early(Flow::End(Why::Failed));
      }
      DirectChunk::Whole { total } => {
        self.record_whole_direct_write(phase, total, started_ns);
      }
      DirectChunk::Partial { total } => {
        let flow = self.finish_direct_partial(phase, total, pending_tail).await;
        if matches!(flow, Flow::End(_)) {
          self.service = None;
          connection.abort_fixed_write();
          return FixedChunkStep::Early(flow);
        }
      }
    }
    if more {
      FixedChunkStep::More
    } else {
      FixedChunkStep::Done
    }
  }

  /// Records pacing and `Exchange::sent` for a zero-copy direct chunk write that completed
  /// synchronously without pending on socket writability.
  fn record_whole_direct_write(&mut self, phase: Phase, total: usize, started_ns: u64) {
    if total == 0 {
      return;
    }
    let bytes = u64::try_from(total).unwrap_or(u64::MAX);
    self.written = self.written.saturating_add(bytes);
    let waited_ns = now_ns().saturating_sub(started_ns);
    let _ = self.learning(|tracker, waits| tracker.heard(phase, waited_ns, waits));
    if let Some(started) = self.service.as_mut() {
      started.exchange.sent(crate::vcs_store::upload::Sent {
        bytes,
        ns: waited_ns,
        waited: false,
      });
    }
  }

  /// Emits a bodyless fixed-length head if a chunk producer finished with zero body bytes emitted.
  async fn emit_empty_fixed_head(
    &mut self,
    connection: &mut Connection,
    phase: Phase,
    head_written: &mut bool,
  ) -> FixedChunkStep {
    if !connection.admit_fixed_chunk(0) {
      self.service = None;
      return FixedChunkStep::Early(Flow::Go);
    }
    let Some(fixed) = connection.begin_fixed_head() else {
      self.service = None;
      connection.abort_fixed_write();
      return FixedChunkStep::Early(Flow::End(Why::Failed));
    };
    *head_written = true;
    let head_bytes = fixed.head.to_vec();
    let flow = self
      .finish_direct_partial(phase, head_bytes.len(), &head_bytes)
      .await;
    if matches!(flow, Flow::End(_)) {
      self.service = None;
      connection.abort_fixed_write();
      return FixedChunkStep::Early(flow);
    }
    FixedChunkStep::Done
  }

  /// Asynchronously drains any unwritten tail bytes left after a partial or `WouldBlock` direct
  /// chunk write, preserving full overdue tracking and `Exchange::sent` learning.
  async fn finish_direct_partial(
    &mut self,
    phase: Phase,
    total: usize,
    pending_tail: &[u8],
  ) -> Flow {
    let total_bytes = u64::try_from(total).unwrap_or(u64::MAX);
    self.written = self.written.saturating_add(total_bytes);
    let waited = {
      let Self {
        socket,
        state,
        slot,
        tracker,
        service,
        ..
      } = self;
      let state = *state;
      let slot = *slot;
      let stream = &socket.stream;
      let notify = move |notice: WriteNotice| match notice {
        WriteNotice::Pending => {
          if let Some(started) = service.as_mut() {
            started.exchange.write_waits();
          }
        }
        WriteNotice::Overdue(overdue) => {
          let _ = state.with(|edge| edge.mark(slot, Some(overdue)));
          if let Some(started) = service.as_mut() {
            started.exchange.reply_overdue();
          }
        }
      };
      Socket::write_future(
        state,
        stream.write_all(pending_tail),
        || arm_phase(stream, state, tracker, phase),
        notify,
      )
      .await
    };
    self.finish_write_pacing(phase, total_bytes, waited)
  }

  /// Cleanly fails or aborts a multi-chunk fixed reply if chunk production errors mid-stream.
  fn abort_fixed_chunks(
    &mut self,
    connection: &mut Connection,
    head_written: bool,
    status: Status,
  ) -> Flow {
    self.service = None;
    if head_written {
      // Its head is out, so the client sees its connection end, not this status: logged (goal 93).
      slates_machine::log_line!(
        "slates-server: a version-control HTTP reply under way was failed {status:?}"
      );
      connection.abort_fixed_write();
      Flow::End(Why::Failed)
    } else {
      connection.fail(status);
      Flow::Go
    }
  }

  /// Records one completed cleartext fixed-length `writev` reply in both shard roofline counters
  /// and `EdgeState::Counts`.
  fn count_fixed_writev_reply(&self) {
    record_fixed_writev_reply();
    let _ = self.state.with(|edge| {
      edge.count(|counts| {
        counts.fixed_writev_replies = counts.fixed_writev_replies.saturating_add(1);
      });
    });
  }

  /// Applies the result of one [`Exchange::reply_into`] step to `connection` and returns whether
  /// this streamed reply turn should flush and yield.
  fn settle_reply_run(
    &mut self,
    connection: &mut Connection,
    outcome: Result<bool, Failed>,
    (was_streamed, wrote_any): (bool, bool),
  ) -> bool {
    match outcome {
      Ok(true) => {
        if let Some(started) = self.service.as_mut() {
          started.streamed = true;
        }
        if !was_streamed {
          self.reserve_stream_buffers();
        }
        if !wrote_any {
          connection.reply(&[]);
        }
        true
      }
      Ok(false) => {
        clear_bounded_reply(&mut self.reply);
        self.service = None;
        connection.reply_end();
        was_streamed
      }
      Err(Failed(status)) => {
        clear_bounded_reply(&mut self.reply);
        // Its head is out, so the client sees its connection end, not this status: logged (goal 93).
        slates_machine::log_line!(
          "slates-server: a version-control HTTP reply under way was failed {status:?}"
        );
        self.service = None;
        connection.fail(status);
        false
      }
    }
  }

  /// Closes the socket's write side for a staged close, which only a refusal begins: the refusal is counted here, as it
  /// ends the connection, before the client can read the end of it.
  fn close_write(&mut self) -> Flow {
    let _ = self.state.with(|state| {
      state.count(|counts| counts.refused = counts.refused.saturating_add(1));
    });
    match self.socket.stream.close_write() {
      Ok(()) => Flow::Go,
      Err(_) => Flow::End(Why::Failed),
    }
  }

  /// Reads and drops the client's bytes until it closes, within the drain's wait, a read a turn.
  async fn drain(&mut self) -> Why {
    loop {
      let started_ns = now_ns();
      self.observe_phase(Phase::Drain, started_ns);
      let waited = self.drain_read_once(started_ns).await;
      match self.settle(Phase::Drain, waited) {
        Ok(0) => {
          let now = now_ns();
          // The client closed: the drain's wait completed.
          let _ = self.learning(|tracker, waits| tracker.end(now, waits));
          return Why::Closed;
        }
        Ok(_) => yield_now().await,
        Err(why) => return why,
      }
    }
  }

  /// Drains one chunk (or EOF) from the socket, arming `Phase::Drain`'s deadline only on `WouldBlock`.
  async fn drain_read_once(&mut self, started_ns: u64) -> (Waited<usize>, bool) {
    let mut marked = false;
    let mut armed = None;
    loop {
      match self.socket.read_now_with(|_| {}) {
        Ok(Some(value)) => {
          return (
            Waited::Done {
              value,
              waited_ns: now_ns().saturating_sub(started_ns),
            },
            marked,
          );
        }
        Err(_) => return (Waited::Failed, marked),
        Ok(None) => {}
      }
      let Ok((deadline_ns, overdue)) = self.arm_once(&mut armed, Phase::Drain) else {
        return (Waited::Failed, marked);
      };
      let (state, slot) = (self.state, self.slot);
      let marker = move || {
        let _ = state.with(|edge| edge.mark(slot, Some(overdue)));
      };
      match awaited(self.socket.stream.wait_readable(), deadline_ns, marker).await {
        Ok((Ok(()), was_overdue)) => marked |= was_overdue,
        Ok((Err(_), was_overdue)) => return (Waited::Failed, marked | was_overdue),
        Err(_) => return (Waited::Failed, marked),
      }
    }
  }

  /// The module doc's loop: takes `connection`'s steps until it ends or moves to another shard.
  async fn serve(&mut self, connection: &mut Connection) -> Exit {
    loop {
      let phase = connection.phase();
      match self.step(connection).await {
        Flow::Go => {}
        Flow::End(why) => {
          // A connection that ends on a failure, not a close, ends a client's request it may be part way through
          // answering: logged with the phase it failed in, as nothing the client sees names it (goal 93, the
          // `v3_takeover` gate's push-0 disconnect).
          if matches!(why, Why::Failed) {
            slates_machine::log_line!(
              "slates-server: a version-control HTTP connection failed in {phase:?}"
            );
          }
          return Exit::Ended(why);
        }
        Flow::Move(shard) => return Exit::Moved(shard),
      }
    }
  }

  /// Takes `connection`'s next step.
  async fn step(&mut self, connection: &mut Connection) -> Flow {
    match connection.next_step() {
      Next::Write => self.write(connection).await,
      Next::Read => self.read(connection).await,
      Next::Decide => self.decide(connection).await,
      Next::Body(run) => {
        let taken = self.take_body(run).await;
        self.body_taken(connection, taken).await
      }
      Next::BodyEnd => self.body_end(connection).await,
      Next::Reply => self.reply(connection).await,
      Next::CloseWrite => self.close_write(),
      Next::Drain => Flow::End(self.drain().await),
      Next::Close => Flow::End(Why::Closed),
    }
  }
}

/// Writes `[head]` via `write_all` when no body slices exist, or `[head, first, second]` (omitting
/// empty slices) via `TcpStream::send_records_vectored` in a single vectored write.
async fn write_fixed_vectored(
  (stream, state, slot, tracker): (&TcpStream, Kept<EdgeState>, usize, &mut Tracker),
  phase: Phase,
  (head, first, second): (&[u8], &[u8], &[u8]),
) -> ((Waited<bool>, bool), bool) {
  let mut pended = false;
  let notify = |notice: WriteNotice| match notice {
    WriteNotice::Pending => pended = true,
    WriteNotice::Overdue(overdue) => {
      let _ = state.with(|edge| edge.mark(slot, Some(overdue)));
    }
  };
  let waited = match (first.is_empty(), second.is_empty()) {
    (true, true) => {
      Socket::write_future(
        state,
        stream.write_all(head),
        || arm_phase(stream, state, tracker, phase),
        notify,
      )
      .await
    }
    (false, true) => {
      let records = [head, first];
      Socket::write_future(
        state,
        stream.send_records_vectored(&records),
        || arm_phase(stream, state, tracker, phase),
        notify,
      )
      .await
    }
    (true, false) => {
      let records = [head, second];
      Socket::write_future(
        state,
        stream.send_records_vectored(&records),
        || arm_phase(stream, state, tracker, phase),
        notify,
      )
      .await
    }
    (false, false) => {
      let records = [head, first, second];
      Socket::write_future(
        state,
        stream.send_records_vectored(&records),
        || arm_phase(stream, state, tracker, phase),
        notify,
      )
      .await
    }
  };
  (waited, pended)
}

/// Yields cooperatively between large fixed-reply chunks when a step quantum has elapsed with
/// sibling tasks waiting on this shard (`others_waiting()`), or unconditionally once the hard
/// shard step ceiling (`step_ceiling_ns()`) elapses so long uncontended streams keep
/// `ShardPulse::steps` advancing and never trigger a watchdog stuck-shard kill.
async fn pace_fixed_chunks(burst_start_ns: &mut u64) {
  let elapsed = now_ns().saturating_sub(*burst_start_ns);
  let ceiling_hit = slates_rt::futures::step_ceiling_ns().is_some_and(|ceiling| elapsed >= ceiling);
  let budget_hit = step_budget_ns().is_some_and(|budget| elapsed >= budget);
  if ceiling_hit || (budget_hit && slates_rt::futures::others_waiting()) {
    yield_reply_run().await;
    *burst_start_ns = now_ns();
  }
}

/// Yields between streamed reply runs and records the gap to the next poll (`REPLY_YIELDS`,
/// `REPLY_YIELD_GAP_NS`, `REPLY_YIELD_GAP_MOST_NS`; main's hg leg at 608930048).
async fn yield_reply_run() {
  let yielded = now_ns();
  yield_now().await;
  let gap = now_ns().saturating_sub(yielded);
  let _ = crate::state::with_state(|state| {
    state.count(REPLY_YIELDS, 1);
    state.count(REPLY_YIELD_GAP_NS, gap);
    state.count_max(REPLY_YIELD_GAP_MOST_NS, gap);
  });
}

/// How a connection's loop left: it ended, or its connection moves to another shard.
enum Exit {
  /// It ended.
  Ended(Why),
  /// It moves to runtime shard `shard`.
  Moved(u16),
}

/// Derived: loopback stream socket send-buffer target covering four arena regions (two in-flight
/// write bursts plus two peer-drain bursts) so multi-MiB cached pack and bundle writes avoid
/// mid-slice `EAGAIN` stalls; clamped against the host kernel's boot-probed `SO_SNDBUF` ceiling.
const LOOPBACK_STREAM_REGIONS: usize = 4;

/// Computes the derived loopback socket buffer target (`large_class_bytes * 4`, floored at `floor`).
fn loopback_stream_buffer_target(floor: usize) -> usize {
  crate::state::with_state(|state| {
    let arena = usize::try_from(state.config.large_class_bytes).unwrap_or(floor);
    arena.saturating_mul(LOOPBACK_STREAM_REGIONS).max(floor)
  })
  .unwrap_or(floor)
}

/// Raises only the loopback socket's kernel send buffer (`SO_SNDBUF` on BSD/Windows; unlocked
/// autotuning no-op on Linux) clamped directly against `TcpStream::probed_max_sockbuf_bytes`,
/// avoiding redundant trial syscalls and receive-buffer waste on send-only HTTP streaming.
fn reserve_loopback_stream_buffers(stream: &TcpStream, floor: usize) -> bool {
  let target = loopback_stream_buffer_target(floor);
  let ceiling = TcpStream::probed_max_sockbuf_bytes(target);
  let clamped = if ceiling > 0 {
    target.min(ceiling).max(floor)
  } else {
    floor
  };
  if stream.reserve_send_buffer(clamped).is_ok() {
    return true;
  }
  clamped > floor && stream.reserve_send_buffer(floor).is_ok()
}

/// Step result from one turn of [`Parts::emit_fixed_chunk_direct`].
enum FixedChunkStep {
  /// More fixed-length body chunks follow.
  More,
  /// Final body chunk completed cleanly.
  Done,
  /// Aborted, refused, or failed; return this [`Flow`] immediately.
  Early(Flow),
}

/// Outcome of one synchronous non-blocking direct write inside [`Exchange::reply_into`].
enum DirectChunk {
  /// `emit` was not invoked on this turn.
  None,
  /// `Connection::admit_fixed_chunk` rejected an over-length chunk before writing wire bytes.
  AdmitFailed,
  /// `Connection::begin_fixed_head` returned `None`.
  HeadFailed,
  /// Non-blocking socket write failed fatally.
  SocketError,
  /// Every byte of `[head, chunk]` or `chunk` was accepted synchronously with zero tail copy.
  Whole { total: usize },
  /// Socket hit `WouldBlock`; remaining unwritten bytes were staged into `pending_tail`.
  Partial { total: usize },
}

/// Admits `chunk` against `connection` and writes `[head, chunk]` (first chunk) or `chunk`
/// (subsequent chunks) directly via non-blocking `write_vectored_now`, staging ONLY unwritten tail
/// bytes into `pending_tail` on `WouldBlock`.
fn try_write_direct_chunk(
  stream: &TcpStream,
  connection: &mut Connection,
  chunk: &[u8],
  head_written: &mut bool,
  used_vectored: &mut bool,
  pending_tail: &mut Vec<u8>,
) -> DirectChunk {
  if !connection.admit_fixed_chunk(chunk.len()) {
    return DirectChunk::AdmitFailed;
  }
  if !*head_written {
    let Some(fixed) = connection.begin_fixed_head() else {
      return DirectChunk::HeadFailed;
    };
    *head_written = true;
    *used_vectored = !chunk.is_empty();
    return write_head_and_chunk_now(stream, fixed.head, chunk, pending_tail);
  }
  if chunk.is_empty() {
    return DirectChunk::Whole { total: 0 };
  }
  write_slice_now(stream, chunk, chunk.len(), pending_tail)
}

/// Attempts one non-blocking `writev` of `[head, chunk]` and drains any remaining bytes of `chunk`
/// synchronously while kernel buffer space remains, staging ONLY unwritten bytes on `WouldBlock`.
fn write_head_and_chunk_now(
  stream: &TcpStream,
  head: &[u8],
  chunk: &[u8],
  pending_tail: &mut Vec<u8>,
) -> DirectChunk {
  let total = head.len().saturating_add(chunk.len());
  let result = if chunk.is_empty() {
    stream.write_vectored_now(&[head])
  } else {
    stream.write_vectored_now(&[head, chunk])
  };
  match result {
    Ok(Some(n)) if n >= total => DirectChunk::Whole { total },
    Ok(Some(0)) => DirectChunk::SocketError,
    Ok(Some(n)) if n >= head.len() => {
      let rest = chunk
        .get(n.saturating_sub(head.len())..)
        .unwrap_or_default();
      write_slice_now(stream, rest, total, pending_tail)
    }
    Ok(Some(n)) => {
      stage_unwritten_tail(head, chunk, n, pending_tail);
      DirectChunk::Partial { total }
    }
    Ok(None) => {
      stage_unwritten_tail(head, chunk, 0, pending_tail);
      DirectChunk::Partial { total }
    }
    Err(_) => DirectChunk::SocketError,
  }
}

/// Drains `slice` straight to `stream` via non-blocking `write_vectored_now` without copying until
/// completion or `WouldBlock`, staging ONLY unwritten bytes into `pending_tail` on `WouldBlock`.
fn write_slice_now(
  stream: &TcpStream,
  slice: &[u8],
  total: usize,
  pending_tail: &mut Vec<u8>,
) -> DirectChunk {
  let mut sent = 0usize;
  while sent < slice.len() {
    let rem = slice.get(sent..).unwrap_or_default();
    match stream.write_vectored_now(&[rem]) {
      Ok(Some(0)) | Err(_) => return DirectChunk::SocketError,
      Ok(Some(n)) => sent = sent.saturating_add(n),
      Ok(None) => {
        pending_tail.clear();
        pending_tail.extend_from_slice(rem);
        return DirectChunk::Partial { total };
      }
    }
  }
  DirectChunk::Whole { total }
}

/// Outcome of one synchronous non-blocking `writev` directly from a borrowed [`FastPrepared`]
/// cache slice.
enum FastWrite {
  /// Every byte of `[head, body]` was accepted by the kernel in one syscall (zero copies).
  Whole { total: usize, vectored: bool },
  /// Kernel accepted `0..n < total` bytes; the unwritten tail has been staged in `remainder`.
  Partial { total: usize, vectored: bool },
  /// Socket error or cache entry disappeared before write.
  Error,
}

/// Copies the unwritten byte range `[sent..]` of `head` followed by `body` into `remainder`.
fn stage_unwritten_tail(head: &[u8], body: &[u8], sent: usize, remainder: &mut Vec<u8>) {
  remainder.clear();
  if sent < head.len() {
    let head_tail = head.get(sent..).unwrap_or_default();
    remainder.reserve(head_tail.len().saturating_add(body.len()));
    remainder.extend_from_slice(head_tail);
    remainder.extend_from_slice(body);
  } else {
    let body_skip = sent.saturating_sub(head.len());
    let body_tail = body.get(body_skip..).unwrap_or_default();
    remainder.extend_from_slice(body_tail);
  }
}

/// Attempts one zero-copy non-blocking `writev` of `[head, body]` directly from `prepared`,
/// staging ONLY unwritten bytes into `remainder` when the socket send buffer is full or short.
fn try_write_fast_prepared(
  stream: &TcpStream,
  head: &[u8],
  send_body: bool,
  prepared: FastPrepared,
  remainder: &mut Vec<u8>,
) -> FastWrite {
  prepared
    .with_body(|body| {
      let wire_body = if send_body { body } else { &[] };
      let vectored = !wire_body.is_empty();
      let total = head.len().saturating_add(wire_body.len());
      let result = if vectored {
        stream.write_vectored_now(&[head, wire_body])
      } else {
        stream.write_vectored_now(&[head])
      };
      match result {
        Ok(Some(n)) if n >= total => FastWrite::Whole { total, vectored },
        Ok(Some(n)) => {
          stage_unwritten_tail(head, wire_body, n, remainder);
          FastWrite::Partial { total, vectored }
        }
        Ok(None) => {
          stage_unwritten_tail(head, wire_body, 0, remainder);
          FastWrite::Partial { total, vectored }
        }
        Err(_) => FastWrite::Error,
      }
    })
    .unwrap_or(FastWrite::Error)
}

/// Serves one connection until it ends or moves to its repository's shard (the module doc's loop), its seat here given
/// back however it leaves; `make` makes its site here, and there.
async fn drive<S, M>(
  stream: TcpStream,
  mut connection: Connection,
  make: M,
  seat: Seat,
  tracker: Tracker,
  stage: RouteStage,
) where
  S: Site + 'static,
  M: Fn() -> S + Clone + Send + 'static,
{
  let mut site = make();
  site.set_route_stage(stage);
  let mut parts = Parts {
    socket: Socket { stream },
    state: seat.state,
    slot: seat.slot,
    tracker,
    site,
    secure: connection.secure(),
    service: None,
    reply: Vec::new(),
    head_fields: Vec::new(),
    turn_ns: None,
    stream_buffers_reserved: false,
    written: 0,
  };
  match parts.serve(&mut connection).await {
    Exit::Ended(why) => {
      count_end(parts.state, why, (connection.ended(), parts.written));
      drop(seat);
    }
    Exit::Moved(shard) => {
      let next_stage = parts.site.route_stage();
      let Parts {
        socket,
        tracker,
        state,
        ..
      } = parts;
      let _ =
        state.with(|state| state.count(|counts| counts.moved = counts.moved.saturating_add(1)));
      // The seat here comes back before the connection leaves (the module doc).
      drop(seat);
      migrate::<S, M>(
        shard,
        Moving {
          stream: socket.stream.into_owned(),
          connection,
          tracker,
          make,
          stage: next_stage,
        },
      );
    }
  }
}

/// A connection on its way to the shard its repository lives on (the module doc): its socket's handle, its engine with
/// the head undecided, its waits, and what makes its site there. Each part is plain data, so it moves whole.
struct Moving<M> {
  /// The socket's handle, its readiness armed on no shard between awaits.
  stream: OwnedStream,
  /// The engine, its head whole and undecided.
  connection: Connection,
  /// Its waits.
  tracker: Tracker,
  /// What makes its site.
  make: M,
  /// Cross-shard routing stage for the undecided head in `connection`.
  stage: RouteStage,
}

/// Moves `moving` to runtime shard `shard`: one spawn on that shard's control channel carrying the connection, which
/// there adopts the socket and is seated and served ([`arrived`]). A spawn the channel refuses dropped the handle with
/// it, so the connection closed; it is counted, as the NFS export counts a refused move.
fn migrate<S, M>(shard: u16, moving: Moving<M>)
where
  S: Site + 'static,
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
    // Logged as well as counted (goal 93, the `v3_takeover` gate's push-0 disconnect named nothing): the client sees
    // only its connection end.
    slates_machine::log_line!(
      "slates-server: a version-control HTTP connection's move to shard {shard} was refused; the connection closed"
    );
    crate::fleet::count_refusal(MOVE_REFUSED);
  }
}

/// A connection arrived on this shard ([`migrate`]): its socket adopted here and its serving a task of this shard's,
/// which seats it ([`seat_arrival`]) and drives it on. Lost, and counted, on a shard keeping no edge state or where the
/// socket cannot be adopted.
fn arrived<S, M>(moving: Moving<M>)
where
  S: Site + 'static,
  M: Fn() -> S + Clone + Send + 'static,
{
  let Moving {
    stream,
    connection,
    tracker,
    make,
    stage,
  } = moving;
  let (Some(state), Ok(stream)) = (here(), TcpStream::from_owned(stream)) else {
    slates_machine::log_line!(
      "slates-server: a version-control HTTP connection moved here was lost: no edge state, or its socket not adopted"
    );
    crate::fleet::count_refusal(ARRIVAL_LOST);
    return;
  };
  match slates_rt::futures::spawn(serve_arrival::<S, M>(
    state, stream, connection, tracker, make, stage,
  )) {
    Ok(task) => {
      if detach(task).is_err() {
        slates_machine::log_line!(
          "slates-server: a version-control HTTP connection's task was not detached"
        );
        crate::fleet::count_refusal(NOT_DETACHED);
      }
    }
    Err(_) => {
      slates_machine::log_line!(
        "slates-server: a version-control HTTP connection's task could not be spawned; the connection closed"
      );
      crate::fleet::count_refusal(SPAWN_REFUSED);
    }
  }
}

/// Seats a connection that moved here and serves it on: its task is the seat's, so a reap here cancels it.
async fn serve_arrival<S, M>(
  state: Kept<EdgeState>,
  stream: TcpStream,
  connection: Connection,
  tracker: Tracker,
  make: M,
  stage: RouteStage,
) where
  S: Site + 'static,
  M: Fn() -> S + Clone + Send + 'static,
{
  let Ok(seat) = seat_arrival(state).await else {
    let _ = state.with(|state| {
      state.count(|counts| counts.arrivals_refused = counts.arrivals_refused.saturating_add(1));
    });
    crate::fleet::count_refusal(ARRIVAL_REFUSED);
    return;
  };
  let slot = seat.slot;
  let _ = state.with(|state| {
    if let Some(task) = slates_rt::futures::current_task() {
      state.set_task(slot, task);
    }
    state.count(|counts| counts.arrived = counts.arrived.saturating_add(1));
  });
  drive(stream, connection, make, seat, tracker, stage).await;
}

/// Why a connection that moved here was not seated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArrivalRefused {
  /// Every seat is taken and as many arrivals already wait as the shard has seats.
  Full,
  /// The edge's state is gone.
  Gone,
}

/// A seat for a connection that moved here (the module doc): a free one at once; with every seat taken, as a new
/// connection is seated by the listener ([`seat_for`]: the most overdue connection's, or the next to come back), while
/// fewer arrivals wait than the shard has seats; refused past that.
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

/// Counts how a connection ended: by its loop's reason, then by the engine's. Called before the connection's socket
/// closes, so its client cannot see the end before the count; a refusal was counted as it ended the connection
/// (`Parts::close_write`), a reap as it was chosen ([`EdgeState::seating`]).
fn count_end(state: Kept<EdgeState>, why: Why, (ended, written): (Option<Ended>, u64)) {
  if why == Why::Failed {
    crate::fleet::count_refusal(SOCKET_FAILED);
  }
  // Any end but a client's close between requests or a completed reply is logged with the engine's reason (goal 93:
  // the `v3_takeover` gate's push-0 disconnect ended where nothing said why).
  if why == Why::Failed || !matches!(ended, Some(Ended::Peer | Ended::Completed)) {
    slates_machine::log_line!(
      "slates-server: a version-control HTTP connection ended {why:?}, the engine's end {ended:?}, {written} bytes \
       written (a chunked reply has no length to set them against)"
    );
  }
  let failed = why == Why::Failed || matches!(ended, Some(Ended::Tls | Ended::Aborted));
  if failed {
    let _ =
      state.with(|state| state.count(|counts| counts.failed = counts.failed.saturating_add(1)));
  }
}

#[cfg(test)]
#[path = "vcs_http/tests/serve.rs"]
mod tests;

#[cfg(test)]
mod pace_fixed_tests {
  use std::io::{Read as _, Write as _};
  use std::net::{Ipv4Addr, SocketAddrV4};
  use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

  use slates_http::head::Head;
  use slates_http_edge::connection::{Fields, StatusMode};
  use slates_rt::tcp::TcpListener;

  use super::{
    Answer, Bounds, ClientGone, Decided, EdgeState, Exchange, Failed, REPLY_YIELDS, Site,
    keep_here, serve,
  };

  /// Test exchange emitting `CHUNK_COUNT` fixed-length chunks where each `reply` call spins for
  /// `CHUNK_WORK_NS` without awaiting or contending with any sibling task, recording `ShardPulse`
  /// steps and `others_waiting()` on each chunk to verify `pace_fixed_chunks` yields at
  /// `step_ceiling_ns()` even on an uncontended shard.
  struct UncontendedBurstExchange {
    remaining: usize,
    chunk_bytes: usize,
    chunk_work_ns: u64,
    shard: u16,
  }

  static BURST_FIRST_STEPS: AtomicU64 = AtomicU64::new(0);
  static BURST_LAST_STEPS: AtomicU64 = AtomicU64::new(0);
  static BURST_SAW_OTHERS_WAITING: AtomicBool = AtomicBool::new(false);

  impl Exchange for UncontendedBurstExchange {
    fn fixed_reply_len(&self) -> Option<u64> {
      u64::try_from(self.remaining.saturating_mul(self.chunk_bytes)).ok()
    }

    async fn body(&mut self, _run: &[u8]) -> Result<(), Failed> {
      Ok(())
    }

    async fn body_end(&mut self, _gone: ClientGone<'_>) -> Result<(), Failed> {
      Ok(())
    }

    async fn reply_fields(&mut self) -> Result<Fields, Failed> {
      Ok(vec![(
        b"Content-Type".to_vec(),
        b"application/octet-stream".to_vec(),
      )])
    }

    async fn reply(&mut self, out: &mut Vec<u8>, _gone: ClientGone<'_>) -> Result<bool, Failed> {
      if slates_rt::futures::others_waiting() {
        BURST_SAW_OTHERS_WAITING.store(true, Ordering::Relaxed);
      }
      let steps =
        slates_rt::registry::with_entry(self.shard, |entry| entry.pulse.steps()).unwrap_or(0);
      let _ =
        BURST_FIRST_STEPS.compare_exchange(0, steps.max(1), Ordering::Relaxed, Ordering::Relaxed);
      BURST_LAST_STEPS.store(steps, Ordering::Relaxed);
      let start = slates_rt::futures::now_ns();
      while slates_rt::futures::now_ns().saturating_sub(start) < self.chunk_work_ns {
        core::hint::spin_loop();
      }
      out.resize(self.chunk_bytes, b'x');
      self.remaining = self.remaining.saturating_sub(1);
      Ok(self.remaining > 0)
    }
  }

  #[derive(Clone)]
  struct UncontendedBurstSite {
    shard: u16,
    chunks: usize,
    chunk_bytes: usize,
    chunk_work_ns: u64,
  }

  impl Site for UncontendedBurstSite {
    type Exchange = UncontendedBurstExchange;

    async fn decide(
      &mut self,
      _head: &Head<'_>,
      _secure: bool,
    ) -> Decided<UncontendedBurstExchange> {
      Decided {
        answer: Answer::Serve {
          fields: Vec::new(),
          head_only: false,
          status: StatusMode::Streamed,
          exchange: UncontendedBurstExchange {
            remaining: self.chunks,
            chunk_bytes: self.chunk_bytes,
            chunk_work_ns: self.chunk_work_ns,
            shard: self.shard,
          },
        },
        proven: true,
      }
    }
  }

  /// R1 V2 Blocker #1 (`pace_fixed_chunks` missing `step_ceiling_ns()` yield):
  /// Do: start a 1-shard daemon, lower shard 0's `step_ceiling_ns` to `2 ms` (above its `1 ms`
  /// step budget), serve an uncontended multi-chunk cleartext fixed-length reply (`16` chunks ×
  /// `1 ms` work = `~16 ms` > `8 × step_ceiling_ns`, with `!others_waiting()`), and read the full
  /// HTTP response.
  /// Expect: `ShardPulse::steps` advances multiple times during the fixed-chunk stream and
  /// `REPLY_YIELDS` increments (`>= 3`), proving watchdog liveness on long uncontended streams.
  #[test]
  fn r1_blocker5_pace_fixed_chunks_yields_at_step_ceiling_on_uncontended_shard() {
    BURST_FIRST_STEPS.store(0, Ordering::Relaxed);
    BURST_LAST_STEPS.store(0, Ordering::Relaxed);
    BURST_SAW_OTHERS_WAITING.store(false, Ordering::Relaxed);

    let profile = crate::daemon::test_profile();
    let instance = format!("pace-fixed-{}", std::process::id());
    let mut config = crate::DaemonConfig::derive(&profile, &instance, Some(2));
    // Hold step_budget_ns (100 ms) well above the ~16 ms burst so `others_waiting() && elapsed >=
    // budget` CANNOT fire; ONLY `step_ceiling_ns` (2 ms) can trigger yields during the stream.
    config.runtime.step_budget_ns = 100_000_000;
    let daemon = crate::Daemon::start(
      &profile,
      config,
      crate::SegmentSource::Create {
        name: instance.clone(),
      },
    )
    .expect("start 2-shard daemon");
    let shard = daemon.shard_pulses()[1].shard;
    let bounds = Bounds::of_shard(4, 65_536, 1_000_000);
    let (address, yields_before) = crate::daemon::observe_at(&daemon, 1, move |state| {
      let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0), bounds.backlog())
        .expect("bind loopback");
      let address = listener.local_addr().expect("listener addr");
      slates_rt::futures::set_step_ceiling_ns(2_000_000);
      let edge_state = keep_here(EdgeState::new(bounds, None)).expect("keep edge state");
      let site = UncontendedBurstSite {
        shard,
        chunks: 16,
        chunk_bytes: 1_024,
        chunk_work_ns: 1_000_000,
      };
      let handle = slates_rt::futures::spawn(async move {
        let _ = serve(listener, edge_state, move || site.clone()).await;
      })
      .expect("spawn serve");
      let _ = slates_rt::futures::detach(handle);
      (
        address,
        state.refusals.get(REPLY_YIELDS).copied().unwrap_or(0),
      )
    });

    let mut stream = std::net::TcpStream::connect(address).expect("connect");
    stream
      .write_all(b"GET /burst HTTP/1.1\r\nHost: edge\r\nConnection: close\r\n\r\n")
      .expect("write request");
    let mut wire = Vec::new();
    stream.read_to_end(&mut wire).expect("read reply");

    let yields_after = crate::daemon::observe_at(&daemon, 1, |state| {
      state.refusals.get(REPLY_YIELDS).copied().unwrap_or(0)
    });
    daemon.stop();

    let expected_head = format!(
      "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
      16 * 1_024
    );
    assert!(
      wire.starts_with(expected_head.as_bytes()),
      "unexpected head: {:?}",
      String::from_utf8_lossy(&wire[..wire.len().min(128)])
    );
    assert_eq!(wire.len(), expected_head.len() + 16 * 1_024);

    let first_steps = BURST_FIRST_STEPS.load(Ordering::Relaxed);
    let last_steps = BURST_LAST_STEPS.load(Ordering::Relaxed);
    let yields_delta = yields_after.saturating_sub(yields_before);
    assert!(
      yields_delta >= 3,
      "pace_fixed_chunks must yield at step_ceiling_ns on an uncontended shard: yields_delta={yields_delta}"
    );
    assert!(
      last_steps >= first_steps.saturating_add(3),
      "ShardPulse::steps must advance during uncontended fixed-chunk stream: first={first_steps}, last={last_steps}"
    );

    // Also prove strict `!others_waiting()` (zero background daemon timers) on a standalone
    // 1-shard LocalRuntime: `ShardPulse::steps` must still advance within `step_ceiling_ns`.
    BURST_FIRST_STEPS.store(0, Ordering::Relaxed);
    BURST_LAST_STEPS.store(0, Ordering::Relaxed);
    BURST_SAW_OTHERS_WAITING.store(false, Ordering::Relaxed);
    let rt = slates_rt::runtime::LocalRuntime::new(&slates_rt::runtime::RuntimeConfig {
      shards: 1,
      tasks_per_shard: 16,
      timers_per_shard: 16,
      ring_entries: 8,
      step_budget_ns: 1_000_000,
      timer_tick_ns: 1_000_000,
      batch: 8,
      pin: false,
      cores: Vec::new(),
      page_bytes: 4096,
      spin_ns: 0,
      wake_tracking: None,
    })
    .expect("local runtime");
    let local_shard = rt.shard_id().0;
    rt.context().set_step_ceiling_ns(2_000_000);
    let local_listener =
      TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0), bounds.backlog())
        .expect("bind local");
    let local_addr = local_listener.local_addr().expect("local addr");
    let local_edge = rt
      .context()
      .keep(EdgeState::new(bounds, None))
      .expect("keep local edge");
    let local_site = UncontendedBurstSite {
      shard: local_shard,
      chunks: 16,
      chunk_bytes: 1_024,
      chunk_work_ns: 1_000_000,
    };
    rt.spawn(async move {
      let _ = serve(local_listener, local_edge, move || local_site.clone()).await;
    })
    .expect("spawn local serve");
    let client = std::thread::spawn(move || {
      let mut s = std::net::TcpStream::connect(local_addr).expect("connect local");
      s.write_all(b"GET /burst HTTP/1.1\r\nHost: edge\r\nConnection: close\r\n\r\n")
        .expect("write local");
      let mut out = Vec::new();
      s.read_to_end(&mut out).expect("read local");
      let _ = slates_rt::registry::send_control(local_shard, slates_rt::control::Control::Shutdown);
      out
    });
    rt.context().run();
    let local_wire = client.join().expect("join local client");
    assert_eq!(local_wire.len(), expected_head.len() + 16 * 1_024);
    assert!(
      !BURST_SAW_OTHERS_WAITING.load(Ordering::Relaxed),
      "standalone LocalRuntime burst must see !others_waiting()"
    );
    let local_first = BURST_FIRST_STEPS.load(Ordering::Relaxed);
    let local_last = BURST_LAST_STEPS.load(Ordering::Relaxed);
    assert!(
      local_last >= local_first.saturating_add(3),
      "ShardPulse::steps must advance with !others_waiting(): first={local_first}, last={local_last}"
    );
  }
}
