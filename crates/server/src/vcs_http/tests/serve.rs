use std::io::{Read, Write as _};
use std::net::TcpStream as ClientStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use slates_http::head::{Head, Target};
use slates_http::reply::Status;
use slates_http_edge::connection::{Fields, Phase, StatusMode};
use slates_http_edge::tls::ServingIdentity;
use slates_rt::control::Control;
use slates_rt::runtime::{LocalRuntime, RuntimeConfig};
use slates_rt::tcp::{Ipv4Addr, SocketAddrV4, TcpListener};

use super::{
  Answer, Bounds, ClientGone, Counts, Decided, EdgeState, Exchange, Failed, Site, admits_cleartext,
  serve,
};
use crate::daemon::LIVENESS_BUDGET_NS;

/// Shape: the bytes one client region holds in these tests: room for every request they send.
const ROOM_BYTES: usize = 1 << 20;
/// Shape: one seat: the edge of a shard that seats one client.
const ONE_SEAT: usize = 1;
/// Shape: two seats, one left free while the other is held.
const TWO_SEATS: usize = 2;
/// Shape: the test runtime's timer tick, its `RuntimeConfig::timer_tick_ns` ([`runtime`]).
const TIMER_TICK_NS: u64 = 100_000;
/// Shape: how long a client waits for an answer before it gives up: four liveness windows, past every learned bound these
/// tests reach.
const PATIENCE_NS: u64 = 4 * LIVENESS_BUDGET_NS;
/// Shape: how long a client listens for an answer it must not get: a tenth of a liveness window, far past a loopback
/// round trip and many times a connection's first RTO.
const MOMENT_NS: u64 = LIVENESS_BUDGET_NS / 10;
/// Shape: longer than any learned idle bound these tests reach (one quick idleness's tail plus a liveness window): a
/// liveness window and a half.
const PAST_IDLE_BOUND_NS: u64 = LIVENESS_BUDGET_NS + LIVENESS_BUDGET_NS / 2;
/// Shape: how often a supervising task looks for its client's word: a hundredth of a liveness window.
const TICK_NS: u64 = LIVENESS_BUDGET_NS / 100;
/// Shape: the body of a refused request, past one read of the edge's so the drain has bytes to drop.
const REFUSED_BODY: usize = 1 << 16;
/// Shape: the `Authorization` value that proves a principal to [`Echoes`].
const PROOF: &[u8] = b"Bearer proven";
/// Shape: the end of every chunked reply.
const LAST_CHUNK: &[u8] = b"0\r\n\r\n";
/// Every phase a connection waits on its client in, in [`Seen::learned`]'s order.
const PHASES: [Phase; 6] = [
  Phase::Handshake,
  Phase::Idle,
  Phase::Head,
  Phase::Body,
  Phase::Reply,
  Phase::Drain,
];
/// Shape: the handshake's place in [`PHASES`].
const HANDSHAKE: usize = 0;
/// Shape: idleness's place in [`PHASES`].
const IDLE: usize = 1;

/// A site that serves a request carrying [`PROOF`] (its credentials proved) with an exchange echoing its body, its status
/// decided after the body on [`AFTER_PATH`] and at its head elsewhere, and refuses any other `401`, unproven.
struct Echoes;

/// Shape: the path whose route decides its reply's status after the body.
const AFTER_PATH: &[u8] = b"/after";

impl Site for Echoes {
  type Exchange = Echo;

  async fn decide(&mut self, head: &Head<'_>, _secure: bool) -> Decided<Echo> {
    let proven = head.field(b"authorization").ok().flatten() == Some(PROOF);
    let status = match head.target {
      Target::Path { path, .. } if path == AFTER_PATH => StatusMode::AfterBody,
      _ => StatusMode::Streamed,
    };
    let answer = if proven {
      Answer::Serve {
        fields: Vec::new(),
        head_only: false,
        status,
        exchange: Echo::default(),
      }
    } else {
      Answer::Refuse {
        status: Status::UNAUTHORIZED,
        fields: Vec::new(),
      }
    };
    Decided { answer, proven }
  }
}

/// Shape: a body [`Echo`] names [`ECHO_TYPE`] for as its reply begins, failing if its fields are asked again, as
/// Mercurial's exchange fails once its answer is taken.
const TYPED: &[u8] = b"typed";
/// Shape: a body [`Echo`] fails for as its reply begins, `503`.
const FAILS_AS_IT_BEGINS: &[u8] = b"fails";
/// Shape: the media type [`Echo`] names for [`TYPED`].
const ECHO_TYPE: &[u8] = b"text/x-echo";
/// Shape: a body [`Echo`] names `201 Created` for as its reply begins, as Git LFS names a lock it created (A-629).
const NAMES_CREATED: &[u8] = b"created";
/// Shape: a body [`Echo`] names `204 No Content` for, a status no served reply may carry.
const NAMES_NO_CONTENT: &[u8] = b"empty";
/// Shape: `201 Created`.
const CREATED: Status = Status {
  code: 201,
  reason: "Created",
};
/// Shape: `204 No Content`.
const NO_CONTENT: Status = Status {
  code: 204,
  reason: "No Content",
};

/// Shape: a body [`Echo`] answers only once its client has gone, as a git hook runs until its client goes (A-665 part 4),
/// marking [`SAW_ITS_CLIENT_GO`].
const WATCHES_ITS_CLIENT: &[u8] = b"watch";
/// Whether an [`Echo`] of [`WATCHES_ITS_CLIENT`] saw its client go: one test's alone.
static SAW_ITS_CLIENT_GO: AtomicBool = AtomicBool::new(false);

/// Shape: a body [`Echo`] answers with [`LARGE_RUNS`] runs of [`LARGE_RUN`] bytes, many times a socket's send buffer, so
/// a client that waits before it reads makes the edge's writes wait for it (A-859 part A).
const LARGE: &[u8] = b"large";
/// Shape: the runs of [`LARGE`]'s reply.
const LARGE_RUNS: u32 = 64;
/// Shape: the bytes of each run of [`LARGE`]'s reply, 128 KiB.
const LARGE_RUN: usize = 128 << 10;

/// The most writes waiting on their clients the edge counted when an [`Echo`] answering [`LARGE`] heard one wait
/// ([`Exchange::write_waits`]): set on the shard's thread, read by the client's, which reads nothing until it moves.
static WAITING_SEEN: AtomicU64 = AtomicU64::new(0);

std::thread_local! {
  /// The writes an [`Echo`] heard ([`Exchange::sent`]), on the shard's thread, which the test's thread runs.
  static SENT: std::cell::RefCell<Vec<crate::vcs_store::upload::Sent>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// An exchange replying `echo:` and the body it took, in one run; naming its reply's fields, or failing as its reply
/// begins, for the bodies [`TYPED`] and [`FAILS_AS_IT_BEGINS`].
#[derive(Default)]
struct Echo {
  /// The body taken.
  body: Vec<u8>,
  /// Whether it replied.
  replied: bool,
  /// How many times its reply's fields were asked for.
  asked: u32,
  /// How many runs of [`LARGE`]'s reply it wrote.
  runs: u32,
}

impl Exchange for Echo {
  async fn body(&mut self, run: &[u8]) -> Result<(), Failed> {
    self.body.extend_from_slice(run);
    Ok(())
  }

  async fn body_end(&mut self, gone: ClientGone<'_>) -> Result<(), Failed> {
    if self.body == WATCHES_ITS_CLIENT {
      gone.gone().await;
      SAW_ITS_CLIENT_GO.store(true, Ordering::SeqCst);
    }
    Ok(())
  }

  fn reply_status(&self) -> Status {
    match self.body.as_slice() {
      NAMES_CREATED => CREATED,
      NAMES_NO_CONTENT => NO_CONTENT,
      _ => Status::OK,
    }
  }

  async fn reply_fields(&mut self) -> Result<Fields, Failed> {
    self.asked = self.asked.saturating_add(1);
    match (self.body.as_slice(), self.asked) {
      (TYPED, 1) => Ok(vec![(b"Content-Type".to_vec(), ECHO_TYPE.to_vec())]),
      (TYPED, _) => Err(Failed(Status::INTERNAL_SERVER_ERROR)),
      (FAILS_AS_IT_BEGINS, _) => Err(Failed(Status::SERVICE_UNAVAILABLE)),
      _ => Ok(Fields::new()),
    }
  }

  async fn reply(&mut self, out: &mut Vec<u8>, _gone: ClientGone<'_>) -> Result<bool, Failed> {
    if self.body == LARGE {
      self.runs = self.runs.saturating_add(1);
      out.resize(LARGE_RUN, b'x');
      return Ok(self.runs < LARGE_RUNS);
    }
    if self.replied {
      return Ok(false);
    }
    self.replied = true;
    out.extend_from_slice(b"echo:");
    out.extend_from_slice(&self.body);
    Ok(true)
  }

  fn sent(&mut self, sent: crate::vcs_store::upload::Sent) {
    SENT.with(|log| log.borrow_mut().push(sent));
  }

  fn write_waits(&mut self) {
    if self.body == LARGE {
      WAITING_SEEN.fetch_max(super::writes_waiting_here(), Ordering::SeqCst);
    }
  }
}

/// What a test reads of an edge once its client has finished.
#[derive(Debug)]
struct Seen {
  /// The counts.
  counts: Counts,
  /// The seats still taken.
  serving: usize,
  /// Each phase's completed waits and reaps, in [`PHASES`]' order.
  learned: [(u64, u64); 6],
  /// Learned `Phase::Reply` bound (`tail_ns + LIVENESS_BUDGET_NS`) once at least one reply completed.
  reply_bound_ns: Option<u64>,
  /// The writes still counted waiting on their clients ([`super::WRITES_WAITING`]).
  writes_waiting: u64,
}

/// What `state` holds now.
fn seen(state: &EdgeState) -> Seen {
  Seen {
    counts: state.counts(),
    serving: state.serving(),
    learned: PHASES.map(|phase| state.learned(phase)),
    reply_bound_ns: state
      .with_waits(|waits| waits.bound_ns(Phase::Reply))
      .flatten(),
    writes_waiting: state.writes_waiting(),
  }
}

/// Shape: a runtime for one edge: one shard, room for its listener, its connections and their timers.
fn runtime() -> LocalRuntime {
  LocalRuntime::new(&RuntimeConfig {
    shards: 1,
    tasks_per_shard: 32,
    timers_per_shard: 32,
    ring_entries: 8,
    step_budget_ns: 1_000_000,
    timer_tick_ns: TIMER_TICK_NS,
    batch: 8,
    pin: false,
    cores: Vec::new(),
    page_bytes: 4096,
    spin_ns: 0,
    wake_tracking: None,
  })
  .expect("a local runtime")
}

/// Stops shard `0` when dropped, however its client's thread ends (a failed expectation included), so a test never hangs
/// on a shard nobody stops.
struct StopsShard(u16);

impl Drop for StopsShard {
  fn drop(&mut self) {
    let _ = slates_rt::registry::send_control(self.0, Control::Shutdown);
  }
}

/// A loopback listener for an edge of `bounds`, and its address.
fn listener(bounds: Bounds) -> (TcpListener, SocketAddrV4) {
  let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0), bounds.backlog())
    .expect("a loopback listener");
  let address = listener.local_addr().expect("the listener's address");
  (listener, address)
}

/// Serves an edge of `seats` presenting `identity` (cleartext on loopback without one) with sites
/// built by `make`, runs `client` against it on a thread of its own, and stops the shard once the
/// client returns: what the client returned, and what the edge then held.
fn served_with<S, M, C, R>(
  seats: usize,
  identity: Option<ServingIdentity>,
  make: M,
  client: C,
) -> (R, Seen)
where
  S: Site + 'static,
  M: Fn() -> S + Clone + Send + 'static,
  C: FnOnce(SocketAddrV4) -> R + Send + 'static,
  R: Send + 'static,
{
  let runtime = runtime();
  let bounds = Bounds::of_shard(seats, ROOM_BYTES, TIMER_TICK_NS);
  let (listener, address) = listener(bounds);
  let state = runtime
    .context()
    .keep(EdgeState::new(bounds, identity))
    .expect("the edge's state kept on its shard");
  // Named this shard's edge, as the daemon's `keep_here` names it, so the shard's readings find it.
  super::HERE.with(|here| here.set(Some(state)));
  runtime
    .spawn(async move {
      let _ = serve(listener, state, make).await;
    })
    .expect("the listener's task");
  let shard = runtime.shard_id().0;
  let client = std::thread::spawn(move || {
    let _stops = StopsShard(shard);
    client(address)
  });
  runtime.context().run();
  let result = client.join().expect("the client's thread");
  let seen = state
    .with_in(runtime.context(), seen)
    .expect("the edge's state");
  super::HERE.with(|here| here.set(None));
  (result, seen)
}

/// Serves an edge of `seats` presenting `identity` (cleartext on loopback without one) with [`Echoes`], runs `client`
/// against it on a thread of its own, and stops the shard once the client returns: what the client returned, and what
/// the edge then held.
fn served<C, R>(seats: usize, identity: Option<ServingIdentity>, client: C) -> (R, Seen)
where
  C: FnOnce(SocketAddrV4) -> R + Send + 'static,
  R: Send + 'static,
{
  served_with(seats, identity, || Echoes, client)
}

/// A client's connection to `address`, its reads giving up after [`PATIENCE_NS`].
fn connect(address: SocketAddrV4) -> ClientStream {
  let stream = ClientStream::connect(address).expect("the edge's listener takes the connection");
  stream
    .set_read_timeout(Some(Duration::from_nanos(PATIENCE_NS)))
    .expect("a read timeout");
  stream
}

/// Reads from `stream` until what it read ends with `end`, or the stream ends, fails or times out: everything read.
fn read_until(stream: &mut impl Read, end: &[u8]) -> Vec<u8> {
  let mut read = Vec::new();
  let mut chunk = [0u8; 4096];
  while !read.ends_with(end) {
    match stream.read(&mut chunk) {
      Ok(0) | Err(_) => break,
      Ok(count) => read.extend_from_slice(&chunk[..count]),
    }
  }
  read
}

/// Whether `stream` stays open and silent for `for_ns`: its read times out rather than ending or bringing bytes. Its read
/// timeout is [`PATIENCE_NS`] again after.
fn stays_open(stream: &mut ClientStream, for_ns: u64) -> bool {
  stream
    .set_read_timeout(Some(Duration::from_nanos(for_ns)))
    .expect("a read timeout");
  let open = matches!(
    stream.read(&mut [0u8; 1]),
    Err(error) if matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut)
  );
  stream
    .set_read_timeout(Some(Duration::from_nanos(PATIENCE_NS)))
    .expect("the read timeout");
  open
}

/// Whether `stream` ends cleanly: its next read is the end of the stream.
fn ends(stream: &mut ClientStream) -> bool {
  matches!(stream.read(&mut [0u8; 1]), Ok(0))
}

/// Reads until the stream ends: everything read, and whether it ended cleanly rather than failed, reset or timed out.
fn read_to_end(stream: &mut impl Read) -> (Vec<u8>, bool) {
  let mut read = Vec::new();
  let mut chunk = [0u8; 4096];
  loop {
    match stream.read(&mut chunk) {
      Ok(0) => return (read, true),
      Ok(count) => read.extend_from_slice(&chunk[..count]),
      Err(_) => return (read, false),
    }
  }
}

/// A POST of `body`, carrying [`PROOF`] when `proven`.
fn post(body: &[u8], proven: bool) -> Vec<u8> {
  post_to("/echo", body, proven)
}

/// A POST of `body` to `path`, carrying [`PROOF`] when `proven`.
fn post_to(path: &str, body: &[u8], proven: bool) -> Vec<u8> {
  let mut head = format!(
    "POST {path} HTTP/1.1\r\nHost: edge\r\nContent-Length: {}\r\n",
    body.len()
  );
  if proven {
    head.push_str("Authorization: Bearer proven\r\n");
  }
  head.push_str("\r\n");
  [head.as_bytes(), body].concat()
}

/// The reply the edge gives a proven POST of `body`: `200`, chunked, kept.
fn echoed(body: &[u8]) -> Vec<u8> {
  let data = [b"echo:", body].concat();
  let head = format!(
    "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n",
    data.len()
  );
  [head.as_bytes(), &data, b"\r\n", LAST_CHUNK].concat()
}

/// A self-signed identity for `localhost`, and its certificate for a client to trust.
fn identity() -> (ServingIdentity, CertificateDer<'static>) {
  let key = rcgen::KeyPair::generate().expect("a key");
  let certificate = rcgen::CertificateParams::new(vec!["localhost".to_owned()])
    .expect("parameters")
    .self_signed(&key)
    .expect("a self-signed certificate");
  let der = certificate.der().clone();
  let private = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der()));
  (
    ServingIdentity::new(vec![der.clone()], private).expect("an identity"),
    der,
  )
}

/// A rustls client's connection to `address`, trusting `certificate`.
#[allow(clippy::disallowed_types)] // rustls takes its configuration and provider as `Arc` by signature (D-8's test-harness exception).
fn tls_client(
  address: SocketAddrV4,
  certificate: &CertificateDer<'static>,
) -> StreamOwned<ClientConnection, ClientStream> {
  let mut roots = RootCertStore::empty();
  roots
    .add(certificate.clone())
    .expect("the certificate trusted");
  let provider = std::sync::Arc::new(rustls::crypto::aws_lc_rs::default_provider());
  let config = ClientConfig::builder_with_provider(provider)
    .with_safe_default_protocol_versions()
    .expect("TLS's versions")
    .with_root_certificates(roots)
    .with_no_client_auth();
  let connection = ClientConnection::new(
    std::sync::Arc::new(config),
    ServerName::try_from("localhost").expect("a server name"),
  )
  .expect("a client connection");
  StreamOwned::new(connection, connect(address))
}

/// A-625 part 2. Do: on one cleartext loopback connection send a proven POST and read its reply, then a second, then
/// close. Expect: both echoed in chunks on the one connection (one accepted), nothing cut or refused, no seat left taken;
/// and the proven connection's waits taught the edge: its idleness and its heads one sample a request (the first folded
/// in at its proof), its reply's writes one each, nothing else.
#[test]
fn a_kept_connection_is_answered_twice_and_its_proven_waits_teach_the_edge() {
  let (replies, seen) = served(ONE_SEAT, None, |address| {
    let mut stream = connect(address);
    stream
      .write_all(&post(b"one", true))
      .expect("the first request");
    let first = read_until(&mut stream, LAST_CHUNK);
    stream.write_all(&post(b"two", true)).expect("the second");
    (first, read_until(&mut stream, LAST_CHUNK))
  });
  assert_eq!(replies, (echoed(b"one"), echoed(b"two")));
  assert_eq!(
    (
      seen.counts.accepted,
      seen.counts.reaped,
      seen.counts.refused,
      seen.counts.failed,
      seen.serving
    ),
    (1, 0, 0, 0, 0)
  );
  assert_eq!(
    seen.learned,
    [(0, 0), (2, 0), (2, 0), (0, 0), (2, 0), (0, 0)]
  );
}

/// A-625 part 2 (the listener at its bound). Do: with one seat, a first client sends a proven POST, reads its reply and
/// keeps its connection open, idle within the bound its request taught the edge (so not overdue); a second client sends a
/// proven POST and listens a moment; then the first closes. Expect: the second accepted but unanswered while the first
/// holds the seat, the listener's wait for a seat counted, and the second answered once the first has closed.
#[test]
fn at_its_bound_the_listener_holds_a_new_connection_until_a_seat_comes_back() {
  let ((first, early, answered), seen) = served(ONE_SEAT, None, |address| {
    let mut holder = connect(address);
    holder
      .write_all(&post(b"first", true))
      .expect("the first request");
    let first = read_until(&mut holder, LAST_CHUNK);
    let mut waiting = connect(address);
    waiting
      .write_all(&post(b"next", true))
      .expect("the request");
    waiting
      .set_read_timeout(Some(Duration::from_nanos(MOMENT_NS)))
      .expect("a short read timeout");
    let early = waiting.read(&mut [0u8; 1]).is_ok_and(|count| count > 0);
    drop(holder);
    waiting
      .set_read_timeout(Some(Duration::from_nanos(PATIENCE_NS)))
      .expect("the read timeout");
    (first, early, read_until(&mut waiting, LAST_CHUNK))
  });
  assert_eq!(
    (first, early, answered),
    (echoed(b"first"), false, echoed(b"next"))
  );
  assert!(
    seen.counts.full >= 1,
    "the listener waited for a seat: {seen:?}"
  );
  assert_eq!(seen.counts.accepted, 2);
}

/// A-625 part 2 (main's ruling, its first side: no cut while seats are free). Do: on an edge of two seats that has learned
/// nothing, connect a client that sends nothing and keep it a moment, many times its first RTO. Expect: the connection
/// still open, though its wait passed its bound and marked it overdue (counted); nothing reaped, nothing learned.
#[test]
fn a_silent_client_is_not_cut_while_seats_are_free() {
  let (open, seen) = served(TWO_SEATS, None, |address| {
    let mut silent = connect(address);
    stays_open(&mut silent, MOMENT_NS)
  });
  assert!(
    open,
    "the silent client kept its seat while another was free"
  );
  assert_eq!((seen.counts.reaped, seen.learned), (0, [(0, 0); 6]));
  assert!(
    seen.counts.overdue >= 1,
    "its wait passed its bound: {seen:?}"
  );
}

/// A-625 part 2 (main's ruling, its second side: a silent client never holds a seat a new connection needs). Do: on an
/// edge of one seat, connect a client that sends nothing and keep it a moment; then a second client sends a proven POST.
/// Expect: the silent client kept through the moment, then reaped for the second, reading its connection's clean end; the
/// second answered; one reap, counted in idleness beside the second's one idle sample.
#[test]
fn a_silent_client_is_reaped_when_a_new_connection_needs_its_seat() {
  let ((kept, answered, reaped), seen) = served(ONE_SEAT, None, |address| {
    let mut silent = connect(address);
    let kept = stays_open(&mut silent, MOMENT_NS);
    let mut needing = connect(address);
    needing
      .write_all(&post(b"needs a seat", true))
      .expect("the request");
    let answered = read_until(&mut needing, LAST_CHUNK);
    (kept, answered, ends(&mut silent))
  });
  assert_eq!(
    (kept, answered, reaped),
    (true, echoed(b"needs a seat"), true)
  );
  assert_eq!((seen.counts.reaped, seen.learned[IDLE]), (1, (1, 1)));
}

/// A-625 part 2 (main's ruling: the most overdue first). Do: on an edge of two seats, connect a silent client and keep it
/// a moment, then a second silent client and keep it a moment; then a third client sends a proven POST. Expect: the first,
/// overdue the longest, reaped for the third, which is answered; the second still open; one reap.
#[test]
fn the_most_overdue_connection_is_reaped_first() {
  let ((first_reaped, answered, second_open), seen) = served(TWO_SEATS, None, |address| {
    let mut first = connect(address);
    let first_kept = stays_open(&mut first, MOMENT_NS);
    let mut second = connect(address);
    let second_kept = stays_open(&mut second, MOMENT_NS);
    let mut needing = connect(address);
    needing
      .write_all(&post(b"third", true))
      .expect("the request");
    let answered = read_until(&mut needing, LAST_CHUNK);
    let second_open = first_kept && second_kept && stays_open(&mut second, MOMENT_NS);
    (ends(&mut first), answered, second_open)
  });
  assert_eq!(
    (first_reaped, answered, second_open),
    (true, echoed(b"third"), true)
  );
  assert_eq!(seen.counts.reaped, 1);
}

/// A-625 part 2 (main's ruling over a learned bound). Do: on an edge of one seat, a client sends a proven POST, reads its
/// reply and stays silent past its learned idle bound (its first idleness's tail plus a liveness window) while no one
/// needs the seat; then a second client sends a proven POST. Expect: the first kept past its bound, then reaped for the
/// second (its clean end read), the second answered; the reap counted, and idleness learned from both clients' first
/// waits beside the one reap.
#[test]
fn a_proven_client_past_its_learned_idle_bound_is_kept_until_its_seat_is_needed() {
  let ((reply, kept, answered, reaped), seen) = served(ONE_SEAT, None, |address| {
    let mut first = connect(address);
    first.write_all(&post(b"once", true)).expect("the request");
    let reply = read_until(&mut first, LAST_CHUNK);
    let kept = stays_open(&mut first, PAST_IDLE_BOUND_NS);
    let mut second = connect(address);
    second
      .write_all(&post(b"twice", true))
      .expect("the request");
    let answered = read_until(&mut second, LAST_CHUNK);
    (reply, kept, answered, ends(&mut first))
  });
  assert_eq!(
    (reply, kept, answered, reaped),
    (echoed(b"once"), true, echoed(b"twice"), true)
  );
  assert_eq!((seen.counts.reaped, seen.learned[IDLE]), (1, (2, 1)));
}

/// A-625 part 2 (RFC 9112 §9.6; A-183's staged close). Do: send a POST without the proof, its body past one of the edge's
/// reads, which the site refuses `401`, and read to the end. Expect: the whole refusal with `Connection: close`, then the
/// connection's clean end: the edge half-closed and drained the body rather than reset it. The refusal counted, nothing
/// learned from a connection that proved no one.
#[test]
fn a_refusal_with_its_body_unread_ends_the_connection_in_stages() {
  let ((reply, clean), seen) = served(ONE_SEAT, None, |address| {
    let mut stream = connect(address);
    stream
      .write_all(&post(&[b'x'; REFUSED_BODY], false))
      .expect("the request");
    read_to_end(&mut stream)
  });
  assert_eq!(
    reply,
    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
  );
  assert!(clean, "the connection ended cleanly, never reset");
  assert_eq!(seen.counts.refused, 1);
  assert_eq!(seen.learned, [(0, 0); 6]);
}

/// A-625 part 2 (§4.17.2: "TLS is rustls over aws-lc-rs"). Do: over an HTTPS edge, a rustls client completes its handshake
/// and sends a proven POST. Expect: the reply over TLS as over cleartext, and the handshake's wait folded in at the proof:
/// one sample.
#[test]
fn an_https_connection_is_served_and_its_handshake_teaches_the_edge() {
  let (identity, certificate) = identity();
  let (reply, seen) = served(ONE_SEAT, Some(identity), move |address| {
    let mut tls = tls_client(address, &certificate);
    tls.write_all(&post(b"sealed", true)).expect("the request");
    read_until(&mut tls, LAST_CHUNK)
  });
  assert_eq!(reply, echoed(b"sealed"));
  assert_eq!(seen.learned[HANDSHAKE], (1, 0));
}

/// A-625 part 2 (banned item 9: no connection outlives its listener). Do: serve a proven request on a connection that
/// then stays open, and cancel the listener's task. Expect: the connection's task cancelled and joined with its listener:
/// the client reads the connection's clean end, no seat is left taken once the listener's join returns, and nothing was
/// reaped.
#[test]
fn ending_the_listener_cancels_and_joins_its_connections() {
  let runtime = runtime();
  let bounds = Bounds::of_shard(ONE_SEAT, ROOM_BYTES, TIMER_TICK_NS);
  let (listener, address) = listener(bounds);
  let state = runtime
    .context()
    .keep(EdgeState::new(bounds, None))
    .expect("the edge's state kept on its shard");
  let (answered_tx, answered_rx) = std::sync::mpsc::channel::<()>();
  let (joined_tx, joined_rx) = std::sync::mpsc::channel::<usize>();
  runtime
    .spawn(async move {
      let edge = slates_rt::futures::spawn(async move {
        let _ = serve(listener, state, || Echoes).await;
      })
      .expect("the listener's task");
      while answered_rx.try_recv().is_err() {
        let _ = slates_rt::futures::sleep(TICK_NS).await;
      }
      slates_rt::futures::cancel(edge).expect("the listener cancelled");
      let _ = slates_rt::futures::join(edge).await;
      let _ = joined_tx.send(state.with(EdgeState::serving).unwrap_or(usize::MAX));
    })
    .expect("the supervising task");
  let shard = runtime.shard_id().0;
  let client = std::thread::spawn(move || {
    let _stops = StopsShard(shard);
    let mut stream = connect(address);
    stream.write_all(&post(b"held", true)).expect("the request");
    let reply = read_until(&mut stream, LAST_CHUNK);
    answered_tx.send(()).expect("the supervisor listens");
    let (_, ended) = read_to_end(&mut stream);
    let serving = joined_rx
      .recv_timeout(Duration::from_nanos(PATIENCE_NS))
      .ok();
    (reply, ended, serving)
  });
  runtime.context().run();
  let (reply, ended, serving) = client.join().expect("the client's thread");
  assert_eq!((reply, ended, serving), (echoed(b"held"), true, Some(0)));
  let reaped = state.with_in(runtime.context(), |state| state.counts().reaped);
  assert_eq!(reaped, Some(0));
}

/// A-625 part 2 (RFC 7617 §4, RFC 6750 §5.3). Do: ask whether a cleartext edge may serve on loopback addresses and on
/// others. Expect: every loopback address admitted, the unspecified address and a private one refused.
#[test]
fn a_cleartext_edge_serves_on_loopback_alone() {
  let admitted = [
    Ipv4Addr::LOCALHOST,
    Ipv4Addr::new(127, 0, 0, 2),
    Ipv4Addr::UNSPECIFIED,
    Ipv4Addr::new(10, 0, 0, 1),
  ]
  .map(|ip| admits_cleartext(SocketAddrV4::new(ip, 0)));
  assert_eq!(admitted, [true, true, false, false]);
}

/// A-650 part 1 (the reply's fields named as it begins). Do: on one connection send a proven POST whose exchange names
/// its media type as its reply begins and replies in two runs, failing if its fields are asked again, as Mercurial's
/// exchange fails once its answer is taken; on a second, one whose exchange fails as its reply begins. Expect: the
/// first reply's head carrying the media type after the decision's fields, its fields asked once, the reply whole; the
/// second answered `503` in stages, nothing of a `200` sent, and the connection ended cleanly.
#[test]
fn a_service_names_its_reply_fields_once_and_a_failure_there_is_the_status() {
  let ((typed, failed), _) = served(TWO_SEATS, None, |address| {
    let mut stream = connect(address);
    stream
      .write_all(&post(TYPED, true))
      .expect("the typed request");
    let typed = read_until(&mut stream, LAST_CHUNK);
    drop(stream);
    let mut stream = connect(address);
    stream
      .write_all(&post(FAILS_AS_IT_BEGINS, true))
      .expect("the request that fails");
    (typed, read_to_end(&mut stream))
  });
  let data = [b"echo:", TYPED].concat();
  let head = format!(
    "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n",
    String::from_utf8_lossy(ECHO_TYPE),
    data.len()
  );
  let whole = [head.as_bytes(), &data, b"\r\n", LAST_CHUNK].concat();
  let refused =
    "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
  assert_eq!(
    (
      String::from_utf8_lossy(&typed),
      String::from_utf8_lossy(&failed.0),
      failed.1
    ),
    (
      String::from_utf8_lossy(&whole),
      String::from_utf8_lossy(refused.as_bytes()),
      true
    )
  );
}

/// A-629 part 2c (main's ruling, 2026-11-19: a route decides its status at its head or after its body). Do: on one
/// connection send a proven POST to a route deciding its status after the body, whose exchange names `201`; on a second,
/// one whose exchange names `204`; on a third, a POST naming `201` to a streamed route. Expect: the first reply's head
/// carrying `201`, the reply whole; the second's head `204` alone, no framing field and nothing after it (A-681: a
/// WebDAV `DELETE`'s answer); the third answered `500` in stages, nothing of a reply sent, the connection ended
/// cleanly.
#[test]
fn a_status_named_after_the_body_heads_the_reply_and_one_no_reply_may_carry_fails_it() {
  let ((created, empty, streamed), _) = served(TWO_SEATS, None, |address| {
    let mut stream = connect(address);
    stream
      .write_all(&post_to("/after", NAMES_CREATED, true))
      .expect("the request answered 201");
    let created = read_until(&mut stream, LAST_CHUNK);
    drop(stream);
    let mut stream = connect(address);
    stream
      .write_all(&post_to("/after", NAMES_NO_CONTENT, true))
      .expect("the request naming 204");
    let empty = read_until(&mut stream, b"\r\n\r\n");
    drop(stream);
    let mut stream = connect(address);
    stream
      .write_all(&post(NAMES_CREATED, true))
      .expect("the streamed request naming 201");
    (created, empty, read_to_end(&mut stream))
  });
  let data = [b"echo:", NAMES_CREATED].concat();
  let head = format!(
    "HTTP/1.1 201 Created\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n",
    data.len()
  );
  let whole = [head.as_bytes(), &data, b"\r\n", LAST_CHUNK].concat();
  let refused =
    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
  assert_eq!(
    (
      String::from_utf8_lossy(&created),
      String::from_utf8_lossy(&empty),
      String::from_utf8_lossy(&streamed.0),
      streamed.1
    ),
    (
      String::from_utf8_lossy(&whole),
      String::from_utf8_lossy(b"HTTP/1.1 204 No Content\r\n\r\n"),
      String::from_utf8_lossy(refused.as_bytes()),
      true
    )
  );
}

/// Whether the edge counts a write waiting on its client within `for_ns` ([`WAITING_SEEN`]), looked at every
/// [`TICK_NS`].
fn a_write_waits_within(for_ns: u64) -> bool {
  let until = Instant::now() + Duration::from_nanos(for_ns);
  while WAITING_SEEN.load(Ordering::SeqCst) == 0 && Instant::now() < until {
    std::thread::park_timeout(Duration::from_nanos(TICK_NS));
  }
  WAITING_SEEN.load(Ordering::SeqCst) > 0
}

/// The body of the chunked reply `reply`: its head, then each chunk's size line, bytes and line end, to the last chunk;
/// none where its framing is not whole.
fn dechunked(reply: &[u8]) -> Option<Vec<u8>> {
  let head_end = reply.windows(4).position(|end| end == b"\r\n\r\n")?;
  let mut rest = reply.get(head_end + 4..)?;
  let mut body = Vec::new();
  loop {
    let line_end = rest.windows(2).position(|end| end == b"\r\n")?;
    let size = core::str::from_utf8(rest.get(..line_end)?).ok()?;
    let size = usize::from_str_radix(size.split(';').next()?.trim(), 16).ok()?;
    rest = rest.get(line_end + 2..)?;
    if size == 0 {
      return Some(body);
    }
    body.extend_from_slice(rest.get(..size)?);
    rest = rest.get(size + 2..)?;
  }
}

/// Whether [`SAW_ITS_CLIENT_GO`] is marked within `for_ns`, looked at every [`TICK_NS`].
fn marked_within(for_ns: u64) -> bool {
  let until = Instant::now() + Duration::from_nanos(for_ns);
  while !SAW_ITS_CLIENT_GO.load(Ordering::SeqCst) && Instant::now() < until {
    std::thread::park_timeout(Duration::from_nanos(TICK_NS));
  }
  SAW_ITS_CLIENT_GO.load(Ordering::SeqCst)
}

#[test]
fn a_service_answering_after_the_body_learns_its_client_has_gone() {
  let ((while_there, once_gone), _) = served(ONE_SEAT, None, |address| {
    let mut stream = connect(address);
    stream
      .write_all(&post(WATCHES_ITS_CLIENT, true))
      .expect("the request");
    let while_there = marked_within(MOMENT_NS);
    drop(stream);
    (while_there, marked_within(PATIENCE_NS))
  });
  assert_eq!(
    (while_there, once_gone),
    (false, true),
    "the signal is quiet while the client waits for its answer, and resolves once it closes"
  );
}

/// A-859 part A (main 01a20182's ruling of 2026-11-22 06:32: a link's price learned from the time the edge's writes
/// waited for the peer, from the first write that found the socket full), the client's late read gated on the edge's own
/// word (main 01a20182's ruling (a) of 2026-11-23 20:08). Do: ask for [`LARGE`]'s reply, 8 MiB, and read nothing until
/// the edge counts a write waiting on the client ([`super::WRITES_WAITING`], told to the exchange,
/// [`Exchange::write_waits`]); then read it all. Expect: a write counted waiting before the client read a byte; the reply
/// read whole, every byte its runs'; the exchange hears every write of its reply but its last run's, written after the
/// exchange is let go; some found the socket full and waited, the first of them after writes that did not, which a
/// buffer with room takes at once; what a fetch's pacing learns from them, the bytes from that first wait on, past a MiB;
/// and no write counted waiting once the reply has ended. Red before: the client read a tenth of a liveness window late,
/// which the TSan lane's slowed edge outlasted before its socket filled (diag run 45315777446: no write waited).
#[test]
fn a859_a_reply_to_a_client_that_reads_late_waits_for_it_and_the_edge_hears_each_write() {
  SENT.with(|log| log.borrow_mut().clear());
  WAITING_SEEN.store(0, Ordering::SeqCst);
  let ((gated, read), seen) = served(TWO_SEATS, None, |address| {
    let mut stream = connect(address);
    stream.write_all(&post(LARGE, true)).expect("the request");
    // Nothing is read until the edge says a write waits on this client, however slowly the edge runs.
    let gated = a_write_waits_within(PATIENCE_NS);
    (gated, read_until(&mut stream, LAST_CHUNK))
  });
  let sent = SENT.with(|log| log.borrow().clone());
  let reply = u64::from(LARGE_RUNS) * u64::try_from(LARGE_RUN).unwrap();
  let written: u64 = sent.iter().map(|sent| sent.bytes).sum();
  let first_wait = sent.iter().position(|sent| sent.waited);
  let mut pacing = crate::vcs_store::upload::Pacing::default();
  let learned: u64 = sent
    .iter()
    .filter_map(|sent| pacing.sent(*sent))
    .map(|(_, bytes)| bytes)
    .sum();
  let body = dechunked(&read).unwrap_or_default();
  assert!(
    gated,
    "a write counted waiting before the client read a byte"
  );
  assert_eq!(
    u64::try_from(body.len()).unwrap(),
    reply,
    "the reply read whole"
  );
  assert!(
    body.iter().all(|byte| *byte == b'x'),
    "every byte its runs'"
  );
  assert!(
    written.saturating_add(u64::try_from(LARGE_RUN).unwrap()) >= reply,
    "{written} written of a {reply}-byte reply"
  );
  assert!(
    first_wait.is_some(),
    "a write waited for the client: {sent:?}"
  );
  assert!(learned > 1 << 20, "learned {learned} bytes");
  assert_eq!(
    seen.writes_waiting, 0,
    "no write counted waiting once the reply ended"
  );
}

/// Shape: diagnostic body returned by [`RefusesWithBody`] through real `serve` / `Parts::decide`.
const REFUSE_BODY: &[u8] =
  b"repository recovery failed: Unlanded; ask the server operator to run a reviewed recovery\n";

/// A site that immediately refuses every request via [`Answer::RefuseWithBody`] (`503`, plain text).
struct RefusesWithBody;

impl Site for RefusesWithBody {
  type Exchange = Echo;

  async fn decide(&mut self, _head: &Head<'_>, _secure: bool) -> Decided<Echo> {
    Decided {
      answer: Answer::RefuseWithBody {
        status: Status::SERVICE_UNAVAILABLE,
        fields: vec![(
          b"Content-Type".to_vec(),
          b"text/plain; charset=utf-8".to_vec(),
        )],
        body: REFUSE_BODY.to_vec(),
      },
      proven: true,
    }
  }
}

/// Sends a `POST` with `Content-Length: 4` and `Expect: 100-continue` (writing zero body bytes)
/// and reads the immediate `503` staged-close response to EOF.
fn run_expect_continue_refusal(address: SocketAddrV4) -> (Vec<u8>, bool) {
  let mut stream = connect(address);
  stream
    .write_all(
      b"POST /repo HTTP/1.1\r\nHost: edge\r\nContent-Length: 4\r\nExpect: 100-continue\r\n\r\n",
    )
    .expect("the expect-continue request head");
  read_to_end(&mut stream)
}

/// Sends pipelined `HEAD /first` + `GET /second` on one keep-alive connection and reads both
/// responses before shutting down the client write side.
fn run_pipelined_head_get_refusal(address: SocketAddrV4) -> (Vec<u8>, Vec<u8>, bool) {
  let mut stream = connect(address);
  stream
    .write_all(
      b"HEAD /first HTTP/1.1\r\nHost: edge\r\n\r\nGET /second HTTP/1.1\r\nHost: edge\r\n\r\n",
    )
    .expect("the pipelined HEAD+GET");
  let both = read_until(&mut stream, REFUSE_BODY);
  stream
    .shutdown(std::net::Shutdown::Write)
    .expect("client half-close");
  let (tail, clean) = read_to_end(&mut stream);
  (both, tail, clean)
}

/// A-945: Do: drive [`RefusesWithBody`] through real `serve` / `Parts::decide` + `Connection`
/// over loopback TCP with (1) a `POST` carrying `Content-Length: 4` and `Expect: 100-continue`
/// without sending any body bytes, and (2) pipelined `HEAD /first` + `GET /second` on one
/// keep-alive connection.
/// Expect: (1) client receives `503` + `Content-Type` + `Content-Length` + `Connection: close` +
/// body immediately with zero `100 Continue`, zero body bytes sent/read, clean EOF,
/// `seen.counts.refused == 1`, `seen.serving == 0`; (2) `HEAD` gets `503` with `Content-Length`
/// and zero body bytes, and `GET` gets `503` with `Content-Length` and full body on the same
/// keep-alive connection with zero trailing bytes.
#[test]
fn a_refuse_with_body_answers_expect_continue_and_pipelined_head_get_over_tcp() {
  let (((post_wire, post_clean), (pipe_wire, pipe_tail, pipe_clean)), seen) = served_with(
    TWO_SEATS,
    None,
    || RefusesWithBody,
    |address| {
      let post_res = run_expect_continue_refusal(address);
      let pipe_res = run_pipelined_head_get_refusal(address);
      (post_res, pipe_res)
    },
  );
  let body_text = String::from_utf8_lossy(REFUSE_BODY);
  let expected_post = format!(
    "HTTP/1.1 503 Service Unavailable\r\nContent-Type: text/plain; charset=utf-8\r\n\
     Content-Length: {}\r\nConnection: close\r\n\r\n{body_text}",
    REFUSE_BODY.len(),
  );
  let head_reply = format!(
    "HTTP/1.1 503 Service Unavailable\r\nContent-Type: text/plain; charset=utf-8\r\n\
     Content-Length: {}\r\n\r\n",
    REFUSE_BODY.len(),
  );
  let expected_pipe = format!("{head_reply}{head_reply}{body_text}");
  assert_eq!(String::from_utf8(post_wire).unwrap(), expected_post);
  assert!(post_clean, "POST refusal ended cleanly in stages");
  assert_eq!(String::from_utf8(pipe_wire).unwrap(), expected_pipe);
  assert!(
    pipe_tail.is_empty(),
    "unexpected trailing bytes: {pipe_tail:?}"
  );
  assert!(pipe_clean, "kept HEAD+GET connection closed cleanly");
  assert_eq!((seen.counts.refused, seen.serving), (1, 0));
}

/// An exchange that fails with `500` if [`Exchange::reply`] is invoked (used to verify that
/// `Parts::reply` never calls `exchange.reply()` on a `HEAD` request).
enum HeadOrEcho {
  /// Fails if `reply()` is called.
  FailOnReply,
  /// Delegates to [`Echo`].
  Echo(Echo),
}

impl Exchange for HeadOrEcho {
  async fn body(&mut self, run: &[u8]) -> Result<(), Failed> {
    match self {
      Self::FailOnReply => Ok(()),
      Self::Echo(echo) => echo.body(run).await,
    }
  }

  async fn body_end(&mut self, gone: ClientGone<'_>) -> Result<(), Failed> {
    match self {
      Self::FailOnReply => Ok(()),
      Self::Echo(echo) => echo.body_end(gone).await,
    }
  }

  async fn reply(&mut self, out: &mut Vec<u8>, gone: ClientGone<'_>) -> Result<bool, Failed> {
    match self {
      Self::FailOnReply => Err(Failed(Status::INTERNAL_SERVER_ERROR)),
      Self::Echo(echo) => echo.reply(out, gone).await,
    }
  }
}

/// A site returning `Answer::Serve { head_only: false, .. }` even for `HEAD` requests, using
/// [`HeadOrEcho::FailOnReply`] on `HEAD` and [`HeadOrEcho::Echo`] on `GET`.
struct ServesHeadUnchecked;

impl Site for ServesHeadUnchecked {
  type Exchange = HeadOrEcho;

  async fn decide(&mut self, head: &Head<'_>, _secure: bool) -> Decided<HeadOrEcho> {
    let exchange = if head.method == super::HEAD {
      HeadOrEcho::FailOnReply
    } else {
      HeadOrEcho::Echo(Echo::default())
    };
    Decided {
      answer: Answer::Serve {
        fields: vec![(b"Content-Type".to_vec(), b"text/plain".to_vec())],
        head_only: false,
        status: StatusMode::Streamed,
        exchange,
      },
      proven: true,
    }
  }
}

/// A-945: Do: pipeline `HEAD /first` + `GET /second` over loopback TCP against
/// [`ServesHeadUnchecked`], which returns `Answer::Serve { head_only: false, .. }` for both and
/// fails with `500` if `Exchange::reply` runs on `HEAD`.
/// Expect: `Parts::decide` ORs parsed `HEAD` into `Started.head_only` so `Exchange::reply` is
/// never called for `HEAD /first`, `HEAD /first` receives `200 OK` headers with no wire body or
/// last chunk, and `GET /second` receives `200 OK` + chunked `"echo:"` on the kept connection.
#[test]
fn a_head_request_never_invokes_exchange_reply_even_when_site_sets_head_only_false() {
  let ((both, tail, clean), seen) = served_with(
    TWO_SEATS,
    None,
    || ServesHeadUnchecked,
    |address| {
      let mut stream = connect(address);
      stream
        .write_all(
          b"HEAD /first HTTP/1.1\r\nHost: edge\r\n\r\nGET /second HTTP/1.1\r\nHost: edge\r\n\r\n",
        )
        .expect("pipelined HEAD+GET");
      let both = read_until(&mut stream, LAST_CHUNK);
      stream
        .shutdown(std::net::Shutdown::Write)
        .expect("client half-close");
      let (tail, clean) = read_to_end(&mut stream);
      (both, tail, clean)
    },
  );
  let head_part =
    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\n\r\n";
  let expected = format!("{head_part}{head_part}5\r\necho:\r\n0\r\n\r\n");
  assert_eq!(String::from_utf8(both).unwrap(), expected);
  assert!(tail.is_empty(), "unexpected trailing bytes: {tail:?}");
  assert!(clean, "kept connection closed cleanly");
  assert_eq!((seen.counts.refused, seen.serving), (0, 0));
}

/// Counts invocations of `Exchange::reply` on [`FramingRejectExchange`].
static FRAMING_REJECT_REPLY_CALLS: AtomicU64 = AtomicU64::new(0);
/// Counts invocations of `Exchange::sent` on [`FramingRejectExchange`].
static FRAMING_REJECT_SENT_CALLS: AtomicU64 = AtomicU64::new(0);

/// An exchange that either returns an edge-owned framing header (`Content-Length`) from
/// `reply_fields` or serves a rejected `Answer::Serve`, counting any unexpected `reply` or `sent`
/// callbacks after the engine rejects the head.
struct FramingRejectExchange {
  /// Whether `reply_fields` emits a forbidden `Content-Length` header.
  bad_reply_fields: bool,
}

impl Exchange for FramingRejectExchange {
  async fn body(&mut self, _run: &[u8]) -> Result<(), Failed> {
    Ok(())
  }

  async fn body_end(&mut self, _gone: ClientGone<'_>) -> Result<(), Failed> {
    Ok(())
  }

  async fn reply_fields(&mut self) -> Result<Fields, Failed> {
    if self.bad_reply_fields {
      Ok(vec![(b"Content-Length".to_vec(), b"5".to_vec())])
    } else {
      Ok(Fields::new())
    }
  }

  async fn reply(&mut self, _out: &mut Vec<u8>, _gone: ClientGone<'_>) -> Result<bool, Failed> {
    FRAMING_REJECT_REPLY_CALLS.fetch_add(1, Ordering::SeqCst);
    Ok(false)
  }

  fn sent(&mut self, _sent: crate::vcs_store::upload::Sent) {
    FRAMING_REJECT_SENT_CALLS.fetch_add(1, Ordering::SeqCst);
  }
}

/// Site serving `/bad-reply-fields` (forbidden `Content-Length` returned from
/// `Exchange::reply_fields`) and `/bad-serve-fields` (forbidden `Content-Length` returned from
/// `Answer::Serve`).
struct FramingRejectSite;

impl Site for FramingRejectSite {
  type Exchange = FramingRejectExchange;

  async fn decide(&mut self, head: &Head<'_>, _secure: bool) -> Decided<FramingRejectExchange> {
    let bad_serve = matches!(
      head.target,
      Target::Path {
        path: b"/bad-serve-fields",
        ..
      }
    );
    let fields = if bad_serve {
      vec![(b"Content-Length".to_vec(), b"5".to_vec())]
    } else {
      Fields::new()
    };
    Decided {
      answer: Answer::Serve {
        fields,
        head_only: false,
        status: StatusMode::Streamed,
        exchange: FramingRejectExchange {
          bad_reply_fields: !bad_serve,
        },
      },
      proven: true,
    }
  }
}

/// Sends one `GET` to `path` and reads the `500` staged-close response to EOF.
fn get_staged_close(address: SocketAddrV4, path: &str) -> (Vec<u8>, bool) {
  let mut stream = connect(address);
  stream
    .write_all(format!("GET {path} HTTP/1.1\r\nHost: edge\r\n\r\n").as_bytes())
    .expect("GET request");
  read_to_end(&mut stream)
}

/// A-945: Do: drive [`FramingRejectSite`] over loopback TCP with (1) `GET /bad-reply-fields`
/// where `Exchange::reply_fields` returns an edge-owned `Content-Length` header, and (2)
/// `GET /bad-serve-fields` where `Answer::Serve` returns an edge-owned `Content-Length` header.
/// Expect: both connections drop `Parts::service` immediately upon `500` staged close —
/// `Exchange::reply` and `Exchange::sent` are NEVER called (`0` calls each), both clients receive
/// the exact `500 Internal Server Error` staged close cleanly, `seen.counts.refused == 2`, and
/// `seen.serving == 0`.
#[test]
fn rejected_framing_fields_drop_exchange_immediately_without_calling_reply_or_sent() {
  FRAMING_REJECT_REPLY_CALLS.store(0, Ordering::SeqCst);
  FRAMING_REJECT_SENT_CALLS.store(0, Ordering::SeqCst);
  let (((reply_wire, reply_clean), (serve_wire, serve_clean)), seen) = served_with(
    TWO_SEATS,
    None,
    || FramingRejectSite,
    |address| {
      let reply_rejected = get_staged_close(address, "/bad-reply-fields");
      let serve_rejected = get_staged_close(address, "/bad-serve-fields");
      (reply_rejected, serve_rejected)
    },
  );
  let expected =
    "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
  assert_eq!(String::from_utf8(reply_wire).unwrap(), expected);
  assert!(reply_clean, "/bad-reply-fields ended cleanly in stages");
  assert_eq!(String::from_utf8(serve_wire).unwrap(), expected);
  assert!(serve_clean, "/bad-serve-fields ended cleanly in stages");
  assert_eq!(FRAMING_REJECT_REPLY_CALLS.load(Ordering::SeqCst), 0);
  assert_eq!(FRAMING_REJECT_SENT_CALLS.load(Ordering::SeqCst), 0);
  assert_eq!((seen.counts.refused, seen.serving), (2, 0));
}

/// Shape: multi-MiB payload (`4 MiB`) larger than loopback socket buffers, testing partial-write
/// vectored/raw resumption and abrupt client disconnect mid-write.
const LARGE_FIXED_BYTES: usize = 4 << 20;

/// Shape: per-chunk slice size (`64 KiB`) emitted by [`FixedReplyExchange::Chunked`].
const LARGE_FIXED_CHUNK: usize = 64 << 10;

/// Fixed-length test exchange exercising contiguous borrowed slices (`writev`), multi-chunk
/// streaming (`[head, chunk_0]` `writev` + raw chunks), and hostile over-length replies (both
/// post-head chunk overrun and pre-head slice / first-chunk overrun).
enum FixedReplyExchange {
  /// Contiguous slice answered via `fixed_reply_slices()`.
  Slices { body: Vec<u8>, sent: bool },
  /// Multi-chunk fixed body (`fixed_reply_slices() == None`, `fixed_reply_len() == Some(total)`).
  Chunked { total: usize, sent: usize },
  /// Multi-chunk stream announcing 8 bytes, emitting `b"abcd"` then overrunning with `b"efghij"`.
  Overrun { step: u8 },
  /// Contiguous slice announcing 4 bytes while returning a 14-byte slice (pre-head violation).
  OverrunSlices,
  /// Multi-chunk stream announcing 4 bytes while emitting a 14-byte first chunk (pre-head violation).
  OverrunFirstChunk,
}

impl Exchange for FixedReplyExchange {
  async fn body(&mut self, _run: &[u8]) -> Result<(), Failed> {
    Ok(())
  }

  async fn body_end(&mut self, _gone: ClientGone<'_>) -> Result<(), Failed> {
    Ok(())
  }

  fn head_fields_complete(&self) -> bool {
    true
  }

  fn fixed_reply_len(&self) -> Option<u64> {
    match self {
      Self::Slices { body, sent: false } => u64::try_from(body.len()).ok(),
      Self::Chunked { total, sent: 0 } => u64::try_from(*total).ok(),
      Self::Overrun { step: 0 } => Some(8),
      Self::OverrunSlices | Self::OverrunFirstChunk => Some(4),
      _ => None,
    }
  }

  fn fixed_reply_slices(&self) -> Option<(&[u8], &[u8])> {
    match self {
      Self::Slices { body, sent: false } => Some((body.as_slice(), &[])),
      Self::OverrunSlices => Some((b"too-long-slice", &[])),
      _ => None,
    }
  }

  async fn reply(&mut self, out: &mut Vec<u8>, _gone: ClientGone<'_>) -> Result<bool, Failed> {
    match self {
      Self::Slices { body, sent } => {
        if !*sent {
          out.extend_from_slice(body);
          *sent = true;
        }
        Ok(false)
      }
      Self::Chunked { total, sent } => {
        let left = total.saturating_sub(*sent);
        let take = left.min(LARGE_FIXED_CHUNK);
        let fill = u8::try_from((*sent / LARGE_FIXED_CHUNK) % 251).unwrap_or(0);
        out.resize(out.len().saturating_add(take), fill);
        *sent = sent.saturating_add(take);
        Ok(*sent < *total)
      }
      Self::Overrun { step } => match *step {
        0 => {
          *step = 1;
          out.extend_from_slice(b"abcd");
          Ok(true)
        }
        _ => {
          *step = 2;
          out.extend_from_slice(b"efghij");
          Ok(false)
        }
      },
      Self::OverrunSlices | Self::OverrunFirstChunk => {
        out.extend_from_slice(b"too-long-chunk");
        Ok(false)
      }
    }
  }
}

/// Site serving `/small` (contiguous fixed slice), `/large` (`4 MiB` multi-chunk fixed),
/// `/close` (contiguous fixed slice), `/overrun` (post-head chunk overrun), `/overrun-slices`
/// (pre-head slice overrun), and `/overrun-first-chunk` (pre-head first-chunk overrun).
struct FixedSite;

impl Site for FixedSite {
  type Exchange = FixedReplyExchange;

  async fn decide(&mut self, head: &Head<'_>, _secure: bool) -> Decided<FixedReplyExchange> {
    let path = match head.target {
      Target::Path { path, .. } => path,
      Target::Asterisk => b"/",
    };
    let exchange = match path {
      b"/large" => FixedReplyExchange::Chunked {
        total: LARGE_FIXED_BYTES,
        sent: 0,
      },
      b"/overrun" => FixedReplyExchange::Overrun { step: 0 },
      b"/overrun-slices" => FixedReplyExchange::OverrunSlices,
      b"/overrun-first-chunk" => FixedReplyExchange::OverrunFirstChunk,
      b"/close" => FixedReplyExchange::Slices {
        body: b"closing-now".to_vec(),
        sent: false,
      },
      _ => FixedReplyExchange::Slices {
        body: b"fixed-writev-ok".to_vec(),
        sent: false,
      },
    };
    Decided {
      answer: Answer::Serve {
        fields: vec![(
          b"Content-Type".to_vec(),
          b"application/octet-stream".to_vec(),
        )],
        head_only: head.method == super::HEAD,
        status: StatusMode::Streamed,
        exchange,
      },
      proven: true,
    }
  }
}

/// Reads one HTTP/1.1 `Content-Length` response from `stream` (handling `HEAD` with 0 body bytes).
fn read_fixed_response(stream: &mut impl Read, is_head: bool) -> (String, Vec<u8>) {
  let mut head_bytes = Vec::new();
  let mut byte = [0u8; 1];
  while !head_bytes.ends_with(b"\r\n\r\n") {
    let n = stream.read(&mut byte).expect("read head byte");
    assert!(n > 0, "unexpected EOF while reading response head");
    head_bytes.push(byte[0]);
  }
  let head = String::from_utf8(head_bytes).expect("utf-8 head");
  assert!(
    !head.to_ascii_lowercase().contains("transfer-encoding:"),
    "expected Content-Length framing, got: {head}"
  );
  let len: usize = head
    .lines()
    .find_map(|line| {
      let (name, value) = line.split_once(':')?;
      name
        .eq_ignore_ascii_case("content-length")
        .then(|| value.trim().parse().expect("numeric content-length"))
    })
    .expect("Content-Length header present");
  if is_head || len == 0 {
    return (head, Vec::new());
  }
  let mut body = vec![0u8; len];
  stream.read_exact(&mut body).expect("read exact fixed body");
  (head, body)
}

/// Checks that `body` matches the `4 MiB` pattern emitted by [`FixedReplyExchange::Chunked`].
fn matches_large_fixed_pattern(body: &[u8]) -> bool {
  body.len() == LARGE_FIXED_BYTES
    && body
      .chunks(LARGE_FIXED_CHUNK)
      .enumerate()
      .all(|(idx, chunk)| {
        let expected = u8::try_from(idx % 251).unwrap_or(0);
        chunk.iter().all(|b| *b == expected)
      })
}

/// Runs the cleartext keep-alive + 4 MiB + abrupt mid-write disconnect scenario against `FixedSite`.
fn drive_cleartext_fixed_client(address: SocketAddrV4) -> (Vec<u8>, String, bool, Vec<u8>, bool) {
  let mut stream = connect(address);
  stream
    .write_all(b"GET /small HTTP/1.1\r\nHost: edge\r\n\r\n")
    .expect("send small");
  let (_, small) = read_fixed_response(&mut stream, false);

  stream
    .write_all(b"HEAD /small HTTP/1.1\r\nHost: edge\r\n\r\n")
    .expect("send head");
  let (head_wire, head_body) = read_fixed_response(&mut stream, true);
  assert!(head_wire.contains("Content-Length: 15\r\n"), "{head_wire}");
  assert!(head_body.is_empty());

  stream
    .write_all(b"GET /large HTTP/1.1\r\nHost: edge\r\n\r\n")
    .expect("send large");
  let (large_head, large_body) = read_fixed_response(&mut stream, false);
  assert!(
    large_head.contains(&format!("Content-Length: {LARGE_FIXED_BYTES}\r\n")),
    "{large_head}"
  );
  let large_ok = matches_large_fixed_pattern(&large_body);

  stream
    .write_all(b"GET /close HTTP/1.1\r\nHost: edge\r\nConnection: close\r\n\r\n")
    .expect("send close");
  let (close_head, closed_body) = read_fixed_response(&mut stream, false);
  assert!(close_head.contains("Connection: close\r\n"), "{close_head}");
  let mut tail = Vec::new();
  let closed_eof = stream.read_to_end(&mut tail).is_ok() && tail.is_empty();

  let mut cut = connect(address);
  cut
    .write_all(b"GET /large HTTP/1.1\r\nHost: edge\r\n\r\n")
    .expect("send cut large");
  let mut partial = vec![0u8; LARGE_FIXED_CHUNK];
  cut.read_exact(&mut partial).expect("read partial prefix");
  drop(cut);

  let mut probe = connect(address);
  probe
    .write_all(b"GET /small HTTP/1.1\r\nHost: edge\r\nConnection: close\r\n\r\n")
    .expect("send probe");
  let (_, probe_body) = read_fixed_response(&mut probe, false);
  assert_eq!(probe_body, b"fixed-writev-ok");

  (small, head_wire, large_ok, closed_body, closed_eof)
}

/// Runs the TLS keep-alive fixed `Content-Length` scenario against `FixedSite`.
fn drive_tls_fixed_client(address: SocketAddrV4, cert: &CertificateDer<'static>) -> bool {
  let mut tls = tls_client(address, cert);
  tls
    .write_all(b"HEAD /small HTTP/1.1\r\nHost: localhost\r\n\r\n")
    .expect("tls head");
  let (h_wire, h_body) = read_fixed_response(&mut tls, true);
  assert!(h_wire.contains("Content-Length: 15\r\n"));
  assert!(h_body.is_empty());

  tls
    .write_all(b"GET /small HTTP/1.1\r\nHost: localhost\r\n\r\n")
    .expect("tls get");
  let (_, g_body) = read_fixed_response(&mut tls, false);
  assert_eq!(g_body, b"fixed-writev-ok");

  tls
    .write_all(b"GET /large HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
    .expect("tls large");
  let (_, l_body) = read_fixed_response(&mut tls, false);
  matches_large_fixed_pattern(&l_body)
}

/// Wall 1 & Wall 4: Do: over loopback TCP (cleartext and TLS), drive `FixedSite` with:
/// (1) cleartext keep-alive `GET /small` + `HEAD /small` + `GET /large` (`4 MiB`) +
///     `GET /close` (`Connection: close`),
/// (2) abrupt client disconnect mid-write after reading only `64 KiB` of `GET /large`,
/// (3) TLS keep-alive `HEAD /small` + `GET /small` + `GET /large` (`4 MiB`).
/// Expect: exact `Content-Length` framing with zero chunked headers, bit-exact `4 MiB` payloads,
/// non-vacuous `fixed_writev_replies` counter movement, clean `Connection: close` EOF, and zero
/// leaked seats (`serving == 0`) even after abrupt mid-write disconnect.
#[test]
fn fixed_writev_keepalive_head_close_large_partial_and_disconnect_mid_write() {
  let global_before = super::fixed_writev_replies();
  let ((small, head_only, large_ok, closed_body, closed_eof), seen) =
    served_with(TWO_SEATS, None, || FixedSite, drive_cleartext_fixed_client);
  assert_eq!(
    (
      small.as_slice(),
      head_only.starts_with("HTTP/1.1 200 OK\r\n"),
      large_ok,
      closed_body.as_slice(),
      closed_eof,
      seen.serving,
    ),
    (
      b"fixed-writev-ok".as_slice(),
      true,
      true,
      b"closing-now".as_slice(),
      true,
      0,
    )
  );
  assert_eq!(seen.counts.fixed_writev_replies, 4);
  assert!(super::fixed_writev_replies() >= global_before.saturating_add(4));

  let (id, cert) = identity();
  let (tls_ok, tls_seen) = served_with(
    TWO_SEATS,
    Some(id),
    || FixedSite,
    move |address| drive_tls_fixed_client(address, &cert),
  );
  assert_eq!((tls_ok, tls_seen.serving), (true, 0));
}

/// R1 P3 (`observable-by-default`): Do: issue a scalar `HEAD /small` alone on one edge instance,
/// then issue `HEAD /small` followed by body-bearing fixed `GET /small` on another edge instance.
/// Expect: scalar `HEAD` (`write_all(head)`) leaves `fixed_writev_replies` at `0`, while
/// body-bearing fixed `GET` (`send_records_vectored`) increments `fixed_writev_replies` by `+1`.
#[test]
fn head_fixed_reply_does_not_count_writev_while_body_get_does() {
  let (_, head_seen) = served_with(
    TWO_SEATS,
    None,
    || FixedSite,
    |address| {
      let mut stream = connect(address);
      stream
        .write_all(b"HEAD /small HTTP/1.1\r\nHost: edge\r\nConnection: close\r\n\r\n")
        .expect("send head");
      let (head_wire, body) = read_fixed_response(&mut stream, true);
      assert!(head_wire.contains("Content-Length: 15\r\n"), "{head_wire}");
      assert!(body.is_empty());
    },
  );
  assert_eq!(
    (head_seen.counts.fixed_writev_replies, head_seen.serving),
    (0, 0)
  );

  let global_before = super::fixed_writev_replies();
  let (_, both_seen) = served_with(
    TWO_SEATS,
    None,
    || FixedSite,
    |address| {
      let mut stream = connect(address);
      stream
        .write_all(b"HEAD /small HTTP/1.1\r\nHost: edge\r\n\r\n")
        .expect("send head");
      let (head_wire, head_body) = read_fixed_response(&mut stream, true);
      assert!(head_wire.contains("Content-Length: 15\r\n"), "{head_wire}");
      assert!(head_body.is_empty());
      stream
        .write_all(b"GET /small HTTP/1.1\r\nHost: edge\r\nConnection: close\r\n\r\n")
        .expect("send get");
      let (_, get_body) = read_fixed_response(&mut stream, false);
      assert_eq!(get_body, b"fixed-writev-ok");
    },
  );
  assert_eq!(
    (both_seen.counts.fixed_writev_replies, both_seen.serving),
    (1, 0)
  );
  assert!(super::fixed_writev_replies() >= global_before.saturating_add(1));
}

/// R1 P4 (`fail-safely`, pre-write length guard on cleartext `reply_fixed_chunks`): Do: drive a
/// cleartext HTTP/1.1 keep-alive `GET /overrun` whose exchange announces `Content-Length: 8`,
/// yields `"abcd"` (4 bytes), and then yields `"efghij"` (6 bytes -> total 10 > 8).
/// Expect: the edge aborts via `Connection::admit_fixed_chunk` BEFORE emitting a single byte of
/// `"efghij"`, closing the socket after only the head + `"abcd"`, leaving `fixed_writev_replies`
/// at `0` and `serving` at `0`.
#[test]
fn cleartext_fixed_chunk_overrun_aborts_before_emitting_excess_bytes() {
  let (raw_wire, seen) = served_with(
    TWO_SEATS,
    None,
    || FixedSite,
    |address| {
      let mut stream = connect(address);
      stream
        .write_all(b"GET /overrun HTTP/1.1\r\nHost: edge\r\n\r\n")
        .expect("send overrun");
      let mut wire = Vec::new();
      let _ = stream.read_to_end(&mut wire);
      wire
    },
  );
  let expected =
    b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: 8\r\n\r\nabcd";
  assert_eq!(
    raw_wire.as_slice(),
    expected.as_slice(),
    "overrunning chunk must never reach the wire: {:?}",
    String::from_utf8_lossy(&raw_wire)
  );
  assert_eq!(
    (
      seen.counts.fixed_writev_replies,
      seen.serving,
      seen.counts.failed
    ),
    (0, 0, 1)
  );
}

/// R2 Nit 4 (`fail-safely`): Do: issue cleartext requests to both `/overrun-slices` (slice body
/// exceeds announced `fixed_reply_len` before head emission) and `/overrun-first-chunk` (first
/// streamed chunk exceeds announced `fixed_reply_len` before head emission).
/// Expect: both answer cleanly with `HTTP/1.1 500 Internal Server Error` (`Content-Length: 0`,
/// `Connection: close`) instead of silent socket abort, leaving `fixed_writev_replies == 0` and
/// `serving == 0`.
#[test]
fn cleartext_fixed_pre_head_overrun_answers_500_for_both_slices_and_chunks() {
  let expected =
    b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
  for path in ["/overrun-slices", "/overrun-first-chunk"] {
    let request = format!("GET {path} HTTP/1.1\r\nHost: edge\r\n\r\n");
    let (raw_wire, seen) = served_with(
      TWO_SEATS,
      None,
      || FixedSite,
      move |address| {
        let mut stream = connect(address);
        stream.write_all(request.as_bytes()).expect("send request");
        let mut wire = Vec::new();
        let _ = stream.read_to_end(&mut wire);
        wire
      },
    );
    assert_eq!(
      raw_wire.as_slice(),
      expected.as_slice(),
      "pre-head overrun on {path} must answer clean 500: {:?}",
      String::from_utf8_lossy(&raw_wire)
    );
    assert_eq!(
      (seen.counts.fixed_writev_replies, seen.serving),
      (0, 0),
      "path={path}"
    );
  }
}

/// Exchange whose `body_end` sleeps [`MOMENT_NS`] before answering `slow-ok`, simulating a slow
/// POST whose body read happens in `Phase::Body` with a pipelined request right behind it.
#[derive(Default)]
struct SlowBodyExchange {
  body: Vec<u8>,
  replied: bool,
}

impl Exchange for SlowBodyExchange {
  async fn body(&mut self, run: &[u8]) -> Result<(), Failed> {
    self.body.extend_from_slice(run);
    Ok(())
  }

  async fn body_end(&mut self, _gone: ClientGone<'_>) -> Result<(), Failed> {
    let _ = slates_rt::futures::sleep(MOMENT_NS).await;
    Ok(())
  }

  async fn reply(&mut self, out: &mut Vec<u8>, _gone: ClientGone<'_>) -> Result<bool, Failed> {
    if self.replied {
      return Ok(false);
    }
    self.replied = true;
    out.extend_from_slice(b"slow:");
    out.extend_from_slice(&self.body);
    Ok(true)
  }
}

/// Site serving `POST /slow-body` through [`SlowBodyExchange`] and `GET /fast` through the
/// zero-alloc `FastPrepared::Static` cleartext fast path.
struct PipelinedFastSite;

impl Site for PipelinedFastSite {
  type Exchange = SlowBodyExchange;

  fn try_prepare_fast(
    &mut self,
    head: &Head<'_>,
    _buffered_body: Option<&[u8]>,
  ) -> Option<super::FastPrepared> {
    let Target::Path { path: b"/fast", .. } = head.target else {
      return None;
    };
    Some(super::FastPrepared::Static {
      fields: &[],
      head_only: false,
      body: b"fast-ok",
    })
  }

  async fn decide(&mut self, _head: &Head<'_>, _secure: bool) -> Decided<SlowBodyExchange> {
    Decided {
      answer: Answer::Serve {
        fields: Vec::new(),
        head_only: false,
        status: StatusMode::Streamed,
        exchange: SlowBodyExchange::default(),
      },
      proven: true,
    }
  }
}

/// R1 P3 (`Parts::turn_ns` stale timestamp across pipelined `Phase::Body` -> next `Phase::Head`):
/// Do: send `POST /slow-body` with `Expect: 100-continue`, wait for `100 Continue` so the server
/// is guaranteed to be reading in `Phase::Body`, then send Request 1's body plus pipelined
/// `GET /fast` in one TCP write while Request 1's `body_end` sleeps [`MOMENT_NS`].
/// Expect: both replies arrive byte-for-byte intact (`slow:body` then `fast-ok`), `GET /fast`
/// executes `execute_fast_cleartext` (`fixed_writev_replies == 1`), and `Phase::Reply`'s learned
/// tail excludes Request 1's [`MOMENT_NS`] body delay (`reply_tail_ns < MOMENT_NS / 2`).
#[test]
fn pipelined_body_read_does_not_leak_stale_turn_ns_into_fast_reply_bound() {
  let ((slow_reply, fast_reply), seen) = served_with(
    TWO_SEATS,
    None,
    || PipelinedFastSite,
    |address| {
      let mut stream = connect(address);
      stream
        .write_all(
          b"POST /slow-body HTTP/1.1\r\nHost: edge\r\nContent-Length: 4\r\n\
            Expect: 100-continue\r\n\r\n",
        )
        .expect("send slow POST head");
      let cont = read_until(&mut stream, b"\r\n\r\n");
      assert_eq!(cont, b"HTTP/1.1 100 Continue\r\n\r\n");
      stream
        .write_all(b"bodyGET /fast HTTP/1.1\r\nHost: edge\r\nConnection: close\r\n\r\n")
        .expect("send body + pipelined fast GET");
      let first = read_until(&mut stream, LAST_CHUNK);
      let (second, clean) = read_to_end(&mut stream);
      assert!(
        clean,
        "connection must end cleanly after pipelined fast GET"
      );
      (first, second)
    },
  );
  assert_eq!(
    dechunked(&slow_reply).as_deref(),
    Some(b"slow:body".as_slice())
  );
  assert_eq!(
    fast_reply,
    b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\nfast-ok"
  );
  assert_eq!((seen.counts.fixed_writev_replies, seen.serving), (1, 0));
  let reply_tail_ns = seen
    .reply_bound_ns
    .expect("Phase::Reply must record completed waits")
    .saturating_sub(LIVENESS_BUDGET_NS);
  assert!(
    reply_tail_ns < MOMENT_NS / 2,
    "pipelined fast GET must not inherit stale Phase::Body turn_ns ({MOMENT_NS} ns delay), got reply tail {reply_tail_ns} ns"
  );
}
