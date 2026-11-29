use std::io::{Read, Write as _};
use std::net::TcpStream as ClientStream;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair};
use slates_db::HostId;
use slates_db::catalog::Principal;
use slates_ipc::protocol::{
  CredentialMaterial, ObjectFormat, Principal as WirePrincipal, ReplyBody, RequestBody, VcsTool,
};
use slates_rt::control::Control;
use slates_rt::runtime::{LocalRuntime, RuntimeConfig};
use slates_rt::tcp::{Ipv4Addr, SocketAddrV4, TcpListener};
use slates_ssh::command::Command as Asked;
use slates_ssh::keylife::RECOMMENDED_KEY_TIME_NS;
use slates_ssh::userauth::{Holding, KeyHolders, UserKey};

use super::site::{
  ClientGone, Command, Dispatched, Next, RecordKeys, Refused, Services, SshSite, Start, Stepped,
  ToolSite, Unserved,
};
use super::ssh_client::{Client, ClientOptions, put_string, read_string};
use super::svn::tests as svn_tests;
use super::waits::PHASES;
use super::{Bounds, Counts, EdgeState, here, keep_here, serve};
use crate::daemon::{Daemon, LIVENESS_BUDGET_NS};
use crate::vcs_http::ShardRepositories;
use crate::vcs_http::git::Located;

#[path = "receive.rs"]
mod receive;

#[path = "hg.rs"]
mod hg;

/// Shape: one seat: the edge of a shard that seats one client.
const ONE_SEAT: usize = 1;
/// Shape: two seats: a connection, and the one that needs the other's seat.
const TWO_SEATS: usize = 2;
/// Shape: the bytes one client region holds in these tests: room for everything they send.
const ROOM_BYTES: usize = 1 << 20;
/// Shape: the tests' runtime's timer tick, 100 µs: the least clock granularity their waits are floored by.
const TICK_NS: u64 = 100_000;
/// Shape: how long a client waits for an answer before it gives up: four liveness windows, past every bound these tests
/// reach.
const PATIENCE_NS: u64 = 4 * LIVENESS_BUDGET_NS;
/// Shape: a client's pause past every first value these tests reach: two liveness windows (a first value is a window
/// and about three handshakes).
const PAUSE_NS: u64 = 2 * LIVENESS_BUDGET_NS;
/// Shape: the host key's seed, RFC 8032 §7.1 test 1's.
const HOST_SEED: [u8; 32] = [
  0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60, 0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec, 0x2c, 0xc4,
  0x44, 0x49, 0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19, 0x70, 0x3b, 0xac, 0x03, 0x1c, 0xae, 0x7f, 0x60,
];
/// Shape: the held user key's seed, RFC 8032 §7.1 test 2's.
const HELD_SEED: [u8; 32] = [
  0x4c, 0xcd, 0x08, 0x9b, 0x28, 0xff, 0x96, 0xda, 0x9d, 0xb6, 0xc3, 0x46, 0xec, 0x11, 0x4e, 0x0f,
  0x5b, 0x8a, 0x31, 0x9f, 0x35, 0xab, 0xa6, 0x24, 0xda, 0x8c, 0xf6, 0xed, 0x4f, 0xb8, 0xa6, 0xfb,
];
/// Shape: a key no principal holds, RFC 8032 §7.1 test 3's.
const STRANGER_SEED: [u8; 32] = [
  0xc5, 0xaa, 0x8d, 0xf4, 0x3f, 0x9f, 0x83, 0x7b, 0xed, 0xb7, 0x44, 0x2f, 0x31, 0xdc, 0xb7, 0xb1,
  0x66, 0xd3, 0x85, 0x35, 0x07, 0x6f, 0x09, 0x4b, 0x85, 0xce, 0x3a, 0x2e, 0x0b, 0x44, 0x58, 0xf7,
];
/// Shape: the principal the held key proves.
const HOLDER: Principal = Principal::Certificate { hash: [7; 32] };
/// Shape: the user name the client gives, as git's does.
const USER: &[u8] = b"git";
/// Shape: the client's channel number.
const CLIENT_CHANNEL: u32 = 7;
/// Shape: the client's window: room for everything these tests' commands write, twice [`STREAMED`], the most of them.
const CLIENT_WINDOW: u32 = 16 << 20;
/// Shape: the client's packet, OpenSSH's session default (32 KiB).
const CLIENT_PACKET: u32 = 1 << 15;
/// Shape: what the tests' command writes first, before it waits for its client.
const READY: &[u8] = b"ready\n";
/// Shape: what the tests' client sends the command, as a push sends its pack.
const PACK: &[u8] = b"pack";
/// Shape: the input on which a [`Scripted`] command waits for its client to go, as a hook's run waits (A-665 part 4a's
/// signal, on this edge), marking [`SAW_ITS_CLIENT_GO`].
const WATCHES_ITS_CLIENT: &[u8] = b"watch";
/// Whether a [`Scripted`] command given [`WATCHES_ITS_CLIENT`] saw its client go: one test's alone.
static SAW_ITS_CLIENT_GO: AtomicBool = AtomicBool::new(false);
/// Shape: how long a client listens for a signal it must not cause: a tenth of a liveness window, far past a loopback
/// round trip.
const MOMENT_NS: u64 = LIVENESS_BUDGET_NS / 10;

/// The blob of the Ed25519 key of `seed` (RFC 8709 §4).
fn blob(seed: &[u8; 32]) -> Vec<u8> {
  let key = Ed25519KeyPair::from_seed_unchecked(seed).expect("an Ed25519 key");
  let mut blob = Vec::new();
  put_string(&mut blob, b"ssh-ed25519");
  put_string(&mut blob, key.public_key().as_ref());
  blob
}

/// The held key proves [`HOLDER`]; no other key proves anyone.
#[derive(Clone)]
struct Keys;

impl KeyHolders for Keys {
  type Principal = Principal;

  fn holding(&mut self, _user: &[u8], _key: &UserKey, key_blob: &[u8]) -> Holding<Principal> {
    if key_blob == blob(&HELD_SEED) {
      Holding::Holds {
        principal: HOLDER,
        keys_required: 1,
      }
    } else {
      Holding::Nobody
    }
  }
}

/// A site that runs git's two services as [`Scripted`] commands and refuses everything else as git refuses.
struct Site;

impl SshSite for Site {
  type Keys = Keys;
  type Command = Scripted;

  fn keys(&mut self) -> Keys {
    Keys
  }

  async fn lookup(&mut self, user: &[u8], key: &UserKey, key_blob: &[u8]) -> Holding<Principal> {
    Keys.holding(user, key, key_blob)
  }

  fn locate(&self, _command: &Asked) -> Located {
    Located::Here
  }

  fn dispatch(
    &mut self,
    _principal: &Principal,
    command: &Asked,
    _git_protocol: Option<&[u8]>,
  ) -> Dispatched<Scripted> {
    match command {
      Asked::GitUploadPack { .. } | Asked::GitReceivePack { .. } => {
        Dispatched::Run(Scripted::default())
      }
      _ => Dispatched::Refuse(Refused {
        stderr: b"fatal: refused\n".to_vec(),
        exit_status: super::site::GIT_DIE_STATUS,
      }),
    }
  }
}

/// A connection lookup that cannot say of any key: every key is looked up where its record lives.
#[derive(Clone)]
struct Asking;

impl KeyHolders for Asking {
  type Principal = Principal;

  fn holding(&mut self, _user: &[u8], _key: &UserKey, _key_blob: &[u8]) -> Holding<Principal> {
    Holding::Unknown
  }
}

/// [`Site`], its keys looked up away from the session (A-651 part 3): the held key proves [`HOLDER`] once the lookup
/// answers.
struct LooksUp;

impl SshSite for LooksUp {
  type Keys = Asking;
  type Command = Scripted;

  fn keys(&mut self) -> Asking {
    Asking
  }

  async fn lookup(&mut self, user: &[u8], key: &UserKey, key_blob: &[u8]) -> Holding<Principal> {
    Keys.holding(user, key, key_blob)
  }

  fn locate(&self, command: &Asked) -> Located {
    Site.locate(command)
  }

  fn dispatch(
    &mut self,
    principal: &Principal,
    command: &Asked,
    git_protocol: Option<&[u8]>,
  ) -> Dispatched<Scripted> {
    Site.dispatch(principal, command, git_protocol)
  }
}

/// A command shaped as a push: it writes [`READY`], waits for its client's input, consumes it, answers `got:` and the
/// input, and exits with status 0. Given [`WATCHES_ITS_CLIENT`], it first waits in that step until its client has gone,
/// as a hook's run waits, and marks [`SAW_ITS_CLIENT_GO`].
#[derive(Default)]
struct Scripted {
  /// Whether it wrote [`READY`].
  greeted: bool,
  /// The input held, not yet consumed.
  input: Vec<u8>,
  /// What it wrote and the channel has not taken.
  out: Vec<u8>,
}

impl Command for Scripted {
  fn input(&mut self, run: &[u8]) -> Result<(), Refused> {
    self.input.extend_from_slice(run);
    Ok(())
  }

  fn input_end(&mut self) {}

  async fn step(&mut self, gone: ClientGone<'_>) -> Result<Stepped, Refused> {
    if self.input == WATCHES_ITS_CLIENT {
      gone.gone().await;
      SAW_ITS_CLIENT_GO.store(true, Ordering::SeqCst);
    }
    if !self.greeted {
      self.greeted = true;
      self.out.extend_from_slice(READY);
      return Ok(Stepped {
        consumed: 0,
        next: Next::Input,
      });
    }
    if self.input.is_empty() {
      return Ok(Stepped {
        consumed: 0,
        next: Next::Input,
      });
    }
    let consumed = self.input.len();
    self.out.extend_from_slice(b"got:");
    self.out.append(&mut self.input);
    Ok(Stepped {
      consumed,
      next: Next::Exited(0),
    })
  }

  fn output(&self) -> (&[u8], &[u8]) {
    (&[], &self.out)
  }

  fn sent(&mut self, _stderr: usize, stdout: usize) {
    self.out.drain(..stdout.min(self.out.len()));
  }
}

/// What a test reads of an edge once its clients have finished.
#[derive(Debug)]
struct Seen {
  /// The counts.
  counts: Counts,
  /// The seats still taken.
  serving: usize,
  /// Each phase's completed waits and reaped connections, in [`PHASES`]' order.
  learned: [(u64, u64); 5],
  /// Each phase's back-offs, in [`PHASES`]' order.
  backoffs: [u64; 5],
  /// The key time a new session would take.
  key_time_ns: u64,
  /// The writes still counted waiting on their clients ([`super::WRITES_WAITING`]).
  writes_waiting: u64,
}

/// What `state` holds now.
fn seen(state: &EdgeState) -> Seen {
  Seen {
    counts: state.counts(),
    serving: state.serving(),
    learned: PHASES.map(|phase| state.learned(phase)),
    backoffs: PHASES.map(|phase| state.backoffs(phase)),
    key_time_ns: state.key_time_ns(),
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
    timer_tick_ns: TICK_NS,
    batch: 8,
    pin: false,
    cores: Vec::new(),
    page_bytes: 4096,
    spin_ns: 0,
    wake_tracking: None,
  })
  .expect("a local runtime")
}

/// Stops shard `0` when dropped, however its client's thread ends, so a test never hangs on a shard nobody stops.
struct StopsShard(u16);

impl Drop for StopsShard {
  fn drop(&mut self) {
    let _ = slates_rt::registry::send_control(self.0, Control::Shutdown);
  }
}

/// Serves an edge of `seats` with [`Site`], runs `client` against it on a thread of its own, and stops the shard once the
/// client returns: what the client returned, and what the edge then held.
fn served<C, R>(seats: usize, client: C) -> (R, Seen)
where
  C: FnOnce(SocketAddrV4) -> R + Send + 'static,
  R: Send + 'static,
{
  served_by(seats, || Site, client)
}

/// As [`served`], with sites `make` makes.
fn served_by<S, M, C, R>(seats: usize, make: M, client: C) -> (R, Seen)
where
  S: SshSite + 'static,
  S::Keys: Send + 'static,
  S::Command: Send + 'static,
  M: Fn() -> S + Clone + Send + 'static,
  C: FnOnce(SocketAddrV4) -> R + Send + 'static,
  R: Send + 'static,
{
  served_keyed((seats, None), make, client)
}

/// As [`served_by`], its sessions' keys replaced after `key_time_ns` where one is given (`EdgeState::with_key_time_ns`).
fn served_keyed<S, M, C, R>(
  (seats, key_time_ns): (usize, Option<u64>),
  make: M,
  client: C,
) -> (R, Seen)
where
  S: SshSite + 'static,
  S::Keys: Send + 'static,
  S::Command: Send + 'static,
  M: Fn() -> S + Clone + Send + 'static,
  C: FnOnce(SocketAddrV4) -> R + Send + 'static,
  R: Send + 'static,
{
  let runtime = runtime();
  let bounds = Bounds::of_shard(seats, ROOM_BYTES, TICK_NS);
  let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0), bounds.backlog())
    .expect("a loopback listener");
  let address = listener.local_addr().expect("the listener's address");
  let edge = EdgeState::new(bounds, HOST_SEED);
  let edge = match key_time_ns {
    Some(key_time_ns) => edge.with_key_time_ns(key_time_ns),
    None => edge,
  };
  let state = runtime
    .context()
    .keep(edge)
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

/// One SSH client over a loopback socket: slates-ssh's client written from the RFCs, its messages read in order.
struct Peer {
  /// The socket, read at a fixed patience of [`PATIENCE_NS`]. Not a patient read (`test_patience`, main 01a20182's
  /// sweep of 2026-11-28 13:23): this harness's edge waits on its own bounds by design (a seat's connection overdue
  /// before a new one takes its seat, a phase's wait), its shard parked with nothing to step meanwhile, so the daemon's
  /// steps cannot tell it waiting from stuck (`a_passphrase_pause_is_reaped_when_a_new_connection_needs_its_seat` gave up
  /// on such a wait at load 84 to 90 read patiently). Its bound is the test's.
  stream: ClientStream,
  /// The client.
  client: Client,
  /// The client's messages already read.
  seen: usize,
  /// The server's channel number, once a session is open.
  channel: u32,
  /// Whether a read that waited out the client's patience reads again rather than ends the session (A-745: a session
  /// whose answer is long work waits for it while the daemon lives, as a git client over SSH waits, A-232's rule): the
  /// server's own phase waits close a session that is stuck, so the connection's end still ends the wait.
  patient: bool,
}

impl Peer {
  /// A client connected to `address` that has finished its first key exchange; none if it could not.
  fn connect(address: SocketAddrV4) -> Option<Peer> {
    let stream = ClientStream::connect(address).ok()?;
    stream
      .set_read_timeout(Some(Duration::from_nanos(PATIENCE_NS)))
      .ok()?;
    let mut peer = Peer {
      stream,
      client: Client::new(ClientOptions::openssh_like(
        "chacha20-poly1305@openssh.com",
        true,
      )),
      seen: 0,
      channel: 0,
      patient: false,
    };
    while peer.client.session_id.is_none() || peer.client.server_newkeys == 0 {
      if !peer.pump() {
        return None;
      }
    }
    Some(peer)
  }

  /// Sends what the client has to send, then reads once and feeds it: whether the connection is still open.
  fn pump(&mut self) -> bool {
    let out = self.client.take_output();
    if !out.is_empty() && self.stream.write_all(&out).is_err() {
      return false;
    }
    let mut chunk = [0u8; 4096];
    loop {
      match self.stream.read(&mut chunk) {
        Err(error)
          if self.patient
            && matches!(
              error.kind(),
              std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
            ) => {}
        Ok(0) | Err(_) => return false,
        Ok(count) => {
          self.client.feed(&chunk[..count]);
          return true;
        }
      }
    }
  }

  /// [`Peer::connect`], its reads patient (the field's doc).
  fn connect_patient(address: SocketAddrV4) -> Option<Peer> {
    let mut peer = Peer::connect(address)?;
    peer.patient = true;
    Some(peer)
  }

  /// Sends `payload` as the client's next message.
  fn send(&mut self, payload: &[u8]) {
    self.client.send(payload);
    let out = self.client.take_output();
    let _ = self.stream.write_all(&out);
  }

  /// The next message the server sent whose number is one of `numbers`, the others passed over; none once the
  /// connection ends.
  fn next(&mut self, numbers: &[u8]) -> Option<Vec<u8>> {
    loop {
      while let Some(payload) = self.client.received.get(self.seen) {
        self.seen += 1;
        if payload
          .first()
          .is_some_and(|number| numbers.contains(number))
        {
          return Some(payload.clone());
        }
      }
      if !self.pump() {
        return None;
      }
    }
  }

  /// Waits until the connection ends: whether it ended before the client's patience ran out.
  fn ended(&mut self) -> bool {
    self.ended_waited().0
  }

  /// [`Peer::ended`], and how long the client waited for the connection to end.
  fn ended_waited(&mut self) -> (bool, Duration) {
    let started = Instant::now();
    let out = self.client.take_output();
    if !out.is_empty() {
      let _ = self.stream.write_all(&out);
    }
    let client = &mut self.client;
    let ended = read_until_closed(&mut self.stream, |bytes| client.feed(bytes));
    (ended, started.elapsed())
  }
}

/// Reads `stream` until its peer closes it, each byte handed to `feed`: whether it ended by the peer's close (or a reset),
/// never by how long it took. A read that waits out the socket's timeout reads again (A-745, A-232's rule): the SSH
/// edge's own phase waits close a session that is stuck, so a stuck server still ends the wait. Judged instead by the
/// client's patience (four liveness windows), a whole session whose close the loaded server sent past it read as not
/// ended (main 01a20182's 8a loop at 228d0dc97, round 4: the three seat tests, each `order [94, 98, 96, 97]`, status 0,
/// `ended: false`).
fn read_until_closed(stream: &mut ClientStream, mut feed: impl FnMut(&[u8])) -> bool {
  let mut chunk = [0u8; 4096];
  loop {
    match stream.read(&mut chunk) {
      Ok(0) => return true,
      Ok(count) => feed(&chunk[..count]),
      Err(error)
        if matches!(
          error.kind(),
          std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
        ) => {}
      Err(error) => {
        return matches!(
          error.kind(),
          std::io::ErrorKind::ConnectionReset | std::io::ErrorKind::ConnectionAborted
        );
      }
    }
  }
}

/// Shape: the read timeout [`read_until_closed`]'s test reads with: a tenth of a liveness window, so it runs in under a
/// second; it pins the order of events, not their lengths.
const TEST_LOOK: Duration = Duration::from_nanos(LIVENESS_BUDGET_NS / 10);

/// The 8a loop's seat tests (`ended: false` on whole sessions under load). Do: from a loopback listener that writes a
/// byte at once and closes its connection three read timeouts later, read the connection once judging its end by one
/// timeout, as the seat tests' client did, and once with [`read_until_closed`]. Expect: the first judges it not ended;
/// the second sees it closed, the byte fed. The first judgement is the read's own answer (its timeout, not the close),
/// never a second clock's. Until 2026-11-27 it compared `Instant`'s elapsed time with the timeout, and on Windows x86_64
/// (diag CI 9, job 140570009931: `(true, true, [120])`) the read ended under one timeout by `Instant`, though the close
/// comes three timeouts later by `Instant` itself: the read answered its own timeout, which the socket's timer judged
/// shorter than `Instant` did. The clock family of section 3 of
/// `docs/bugs/2026-11-27-four-windows-reds-of-diag-ci-2.md`.
#[test]
fn a_connection_closed_past_the_clients_patience_is_seen_ended() {
  let closing = || {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a listener");
    let port = listener.local_addr().expect("its address").port();
    let serving = std::thread::spawn(move || {
      let (mut taken, _) = listener.accept().expect("the connection");
      taken.write_all(b"x").expect("a byte");
      let until = Instant::now() + 3 * TEST_LOOK;
      while Instant::now() < until {
        std::thread::park_timeout(until.saturating_duration_since(Instant::now()));
      }
    });
    let stream =
      ClientStream::connect(std::net::SocketAddr::from(([127, 0, 0, 1], port))).expect("connected");
    stream
      .set_read_timeout(Some(TEST_LOOK))
      .expect("a read timeout");
    (stream, serving)
  };
  let (mut stream, serving) = closing();
  let mut chunk = [0u8; 16];
  // The seat tests' judgement: ended where the end came within the patience, the socket's timeout; not ended where the
  // timeout answered first.
  let judged_by_patience = loop {
    match stream.read(&mut chunk) {
      Ok(0) => break true,
      Ok(_) => {}
      Err(_) => break false,
    }
  };
  drop(stream);
  serving.join().expect("the listener's thread");
  let (mut stream, serving) = closing();
  let mut fed = Vec::new();
  let ended = read_until_closed(&mut stream, |bytes| fed.extend_from_slice(bytes));
  serving.join().expect("the listener's thread");
  assert_eq!(
    (judged_by_patience, ended, fed),
    (false, true, b"x".to_vec()),
    "a fixed patience judged the end too early; the end itself is seen"
  );
}

/// RFC 4252 §7's signed data for the key `key_blob` of `user`, under `session_id`.
fn signed_data(session_id: &[u8], user: &[u8], key_blob: &[u8]) -> Vec<u8> {
  let mut data = Vec::new();
  put_string(&mut data, session_id);
  data.push(50);
  put_string(&mut data, user);
  put_string(&mut data, b"ssh-connection");
  put_string(&mut data, b"publickey");
  data.push(1);
  put_string(&mut data, b"ssh-ed25519");
  put_string(&mut data, key_blob);
  data
}

/// A publickey request for the key of `seed`: a query, or signed under `session_id`.
fn userauth(seed: &[u8; 32], session_id: Option<&[u8]>) -> Vec<u8> {
  let key_blob = blob(seed);
  let mut request = vec![50];
  put_string(&mut request, USER);
  put_string(&mut request, b"ssh-connection");
  put_string(&mut request, b"publickey");
  request.push(u8::from(session_id.is_some()));
  put_string(&mut request, b"ssh-ed25519");
  put_string(&mut request, &key_blob);
  if let Some(session_id) = session_id {
    let key = Ed25519KeyPair::from_seed_unchecked(seed).expect("an Ed25519 key");
    let signature = key.sign(&signed_data(session_id, USER, &key_blob));
    let mut signature_blob = Vec::new();
    put_string(&mut signature_blob, b"ssh-ed25519");
    put_string(&mut signature_blob, signature.as_ref());
    put_string(&mut request, &signature_blob);
  }
  request
}

/// Asks for `ssh-userauth` and queries the key of `seed`: the server's answer's number (60, `PK_OK`, for a held key).
fn query(peer: &mut Peer, seed: &[u8; 32]) -> Option<u8> {
  let mut service = vec![5];
  put_string(&mut service, b"ssh-userauth");
  peer.send(&service);
  peer.next(&[6])?;
  peer.send(&userauth(seed, None));
  peer.next(&[51, 60])?.first().copied()
}

/// Signs with the key of `seed`: the server's answer's number (52, success).
fn sign(peer: &mut Peer, seed: &[u8; 32]) -> Option<u8> {
  let session_id = peer.client.session_id?;
  peer.send(&userauth(seed, Some(&session_id)));
  peer.next(&[51, 52])?.first().copied()
}

/// Opens a session and asks it to run `command`: whether the server accepted.
fn exec(peer: &mut Peer, command: &[u8]) -> bool {
  let mut open = vec![90];
  put_string(&mut open, b"session");
  for word in [CLIENT_CHANNEL, CLIENT_WINDOW, CLIENT_PACKET] {
    open.extend_from_slice(&word.to_be_bytes());
  }
  peer.send(&open);
  let Some(confirmation) = peer.next(&[91, 92]) else {
    return false;
  };
  if confirmation.first() != Some(&91) {
    return false;
  }
  peer.channel = u32::from_be_bytes(confirmation[5..9].try_into().expect("a channel number"));
  let mut request = vec![98];
  request.extend_from_slice(&peer.channel.to_be_bytes());
  put_string(&mut request, b"exec");
  request.push(1);
  put_string(&mut request, command);
  peer.send(&request);
  peer
    .next(&[99, 100])
    .and_then(|reply| reply.first().copied())
    == Some(99)
}

/// Sends `data` on the session.
fn send_data(peer: &mut Peer, data: &[u8]) {
  let mut message = vec![94];
  message.extend_from_slice(&peer.channel.to_be_bytes());
  put_string(&mut message, data);
  peer.send(&message);
}

/// Ends the client's input on the session (RFC 4254 §5.3: `SSH_MSG_CHANNEL_EOF`).
fn send_eof(peer: &mut Peer) {
  let mut message = vec![96];
  message.extend_from_slice(&peer.channel.to_be_bytes());
  peer.send(&message);
}

/// What a session gave its client.
#[derive(Debug, Default, PartialEq, Eq)]
struct Transcript {
  /// Standard output.
  out: Vec<u8>,
  /// Standard error.
  err: Vec<u8>,
  /// The exit status.
  status: Option<u32>,
  /// The channel messages' numbers, in order (each data message once in a row).
  order: Vec<u8>,
  /// Whether the server ended the connection after the client's close, within the client's patience.
  ended: bool,
}

/// Reads the session until the server closes it, then closes it too and waits for the server to end the connection:
/// everything it gave. The edge counts a connection and learns its closing wait before its socket closes (`ended` in the
/// edge), and a shard drains its controls before it polls a task, so a client that returned at its own close let
/// [`StopsShard`] cancel the edge's task before it read that close
/// (`docs/bugs/2026-11-19-the-ssh-edge-tests-stopped-the-shard-before-the-edge-read-the-close.md`).
fn transcript(peer: &mut Peer) -> Transcript {
  let mut transcript = Transcript::default();
  while let Some(message) = peer.next(&[94, 95, 96, 97, 98]) {
    let number = message[0];
    if transcript.order.last() != Some(&number) {
      transcript.order.push(number);
    }
    let mut at = 5;
    match number {
      94 => transcript.out.extend(read_string(&message, &mut at)),
      95 => {
        at += 4;
        transcript.err.extend(read_string(&message, &mut at));
      }
      98 if read_string(&message, &mut at) == b"exit-status" => {
        let status = message.get(at + 1..at + 5).expect("the status");
        transcript.status = Some(u32::from_be_bytes(status.try_into().expect("four bytes")));
      }
      97 => {
        let mut close = vec![97];
        close.extend_from_slice(&peer.channel.to_be_bytes());
        peer.send(&close);
        transcript.ended = peer.ended();
        break;
      }
      _ => {}
    }
  }
  transcript
}

/// The transcript of a command that took [`PACK`] and exited 0: [`READY`], `got:` and the pack, then exit-status, EOF and
/// close, in that order, and the connection ended.
fn pushed() -> Transcript {
  Transcript {
    out: [READY, b"got:", PACK].concat(),
    err: Vec::new(),
    status: Some(0),
    order: vec![94, 98, 96, 97],
    ended: true,
  }
}

/// Lets `ns` pass on the runtime's timer, on a runtime of the client's own: the pause is the test's input, the time a
/// slow client takes between two steps, so nothing else could stand in for it.
fn pause(ns: u64) {
  if ns == 0 {
    return;
  }
  let runtime = runtime();
  runtime
    .spawn(async move {
      slates_rt::futures::sleep(ns)
        .await
        .expect("the client's pause on its runtime's timer");
    })
    .expect("the pause's task");
  runtime.run_until_idle();
}

/// A whole session with the held key: authenticate (pausing `auth_pause_ns` between the server's `PK_OK` and the
/// signature), run `git-receive-pack`, read [`READY`], pause `push_pause_ns`, send [`PACK`], and read to the end.
fn session(address: SocketAddrV4, auth_pause_ns: u64, push_pause_ns: u64) -> Option<Transcript> {
  let mut peer = Peer::connect(address)?;
  (query(&mut peer, &HELD_SEED)? == 60).then_some(())?;
  pause(auth_pause_ns);
  (sign(&mut peer, &HELD_SEED)? == 52).then_some(())?;
  exec(&mut peer, b"git-receive-pack '/r.git'").then_some(())?;
  let ready = peer.next(&[94])?;
  let mut at = 5;
  (read_string(&ready, &mut at) == READY).then_some(())?;
  pause(push_pause_ns);
  send_data(&mut peer, PACK);
  let mut transcript = transcript(&mut peer);
  transcript.out.splice(0..0, READY.iter().copied());
  Some(transcript)
}

/// A-651 (§4.17.2 "Transports" item 2; RFC 4252, RFC 4254). Do: with one seat, connect, authenticate with a held key, run
/// a command that writes, waits for the client's pack and answers it, and read to the end. Expect: the command's output,
/// exit-status, EOF and close in order; one command run and nothing reaped, refused or failed; every phase taught by the
/// proven connection (one sample each but the command's, whose silences are several); and the edge's key time now the
/// lifetime's tail, below the hour.
#[test]
fn a_held_key_runs_its_command_and_its_connection_teaches_the_edge() {
  let (transcript, seen) = served(ONE_SEAT, |address| session(address, 0, 0));
  assert_eq!(transcript, Some(pushed()));
  assert_eq!(
    (
      seen.counts.accepted,
      seen.counts.commands_run,
      seen.counts.reaped,
      seen.counts.refused,
      seen.counts.failed,
      seen.serving
    ),
    (1, 1, 0, 0, 0, 0)
  );
  let samples = seen.learned.map(|(samples, _)| samples);
  assert_eq!(
    (
      samples[0],
      samples[1],
      samples[2],
      samples[4],
      seen.counts.reaped
    ),
    (1, 1, 1, 1, 0)
  );
  assert!(samples[3] >= 1, "{samples:?}");
  // RFC 4253 §9: new keys after a gigabyte or an hour, never sooner for a lifetime an earlier session measured (A-745:
  // a short session's tail rekeyed every long clone every few seconds).
  assert_eq!(seen.key_time_ns, RECOMMENDED_KEY_TIME_NS);
}

/// Whether [`SAW_ITS_CLIENT_GO`] is marked within `for_ns`, looked at every [`TICK_NS`].
fn marked_within(for_ns: u64) -> bool {
  let until = Instant::now() + Duration::from_nanos(for_ns);
  while !SAW_ITS_CLIENT_GO.load(Ordering::SeqCst) && Instant::now() < until {
    std::thread::park_timeout(Duration::from_nanos(TICK_NS));
  }
  SAW_ITS_CLIENT_GO.load(Ordering::SeqCst)
}

/// Kiln goal 90's slates piece: the SSH edge's signal of its client gone (A-730's owed item; the HTTP edge's since A-665
/// part 4a), which ends a hook's run over SSH. Do: run a command that, once given [`WATCHES_ITS_CLIENT`], waits within
/// its step for its client to go; watch for a moment while the client is there; then send the channel's EOF (an
/// encrypted packet the edge does not read while the command steps, queued ahead of the close, as a client's last
/// packets are) and close the socket. Expect: the signal quiet while the client is there, and resolved once it closed,
/// behind its EOF, within the client's patience.
#[test]
fn g90_a_command_waiting_within_its_step_learns_its_ssh_client_has_gone() {
  let ((while_there, once_gone), _) = served(ONE_SEAT, |address| {
    let watched = (|| {
      let mut peer = Peer::connect(address)?;
      (query(&mut peer, &HELD_SEED)? == 60).then_some(())?;
      (sign(&mut peer, &HELD_SEED)? == 52).then_some(())?;
      exec(&mut peer, b"git-receive-pack '/r.git'").then_some(())?;
      peer.next(&[94])?;
      send_data(&mut peer, WATCHES_ITS_CLIENT);
      Some(peer)
    })();
    let Some(mut peer) = watched else {
      return (true, false);
    };
    let while_there = marked_within(MOMENT_NS);
    send_eof(&mut peer);
    drop(peer);
    (while_there, marked_within(PATIENCE_NS))
  });
  assert_eq!(
    (while_there, once_gone),
    (false, true),
    "the signal is quiet while the client is there, and resolves once it closes behind its EOF"
  );
}

/// A-651 (a refused `exec`, as the tool's program refuses). Do: authenticate and ask the site for a command it refuses.
/// Expect: the refusal on standard error, then its exit status, EOF and close, in order; counted as refused, not run.
#[test]
fn a_refused_exec_is_answered_on_standard_error_with_its_exit_status() {
  let (transcript, seen) = served(ONE_SEAT, |address| {
    let mut peer = Peer::connect(address)?;
    (query(&mut peer, &HELD_SEED)? == 60).then_some(())?;
    (sign(&mut peer, &HELD_SEED)? == 52).then_some(())?;
    exec(&mut peer, b"svnserve -t").then_some(())?;
    Some(transcript(&mut peer))
  });
  assert_eq!(
    transcript,
    Some(Transcript {
      out: Vec::new(),
      err: b"fatal: refused\n".to_vec(),
      status: Some(super::site::GIT_DIE_STATUS),
      order: vec![95, 98, 96, 97],
      ended: true,
    })
  );
  assert_eq!(
    (seen.counts.commands_refused, seen.counts.commands_run),
    (1, 0)
  );
}

/// A-651 (§4.13: a key proves a principal only through the site's lookup). Do: query a key no principal holds, then
/// leave. Expect: `USERAUTH_FAILURE`, not `PK_OK`; and nothing taught, since no key proved anyone.
#[test]
fn a_key_no_principal_holds_is_refused_and_teaches_nothing() {
  let (answer, seen) = served(ONE_SEAT, |address| {
    let mut peer = Peer::connect(address)?;
    query(&mut peer, &STRANGER_SEED)
  });
  assert_eq!(answer, Some(51));
  assert_eq!(seen.learned, [(0, 0); 5]);
}

/// A-651 (main's ruling: an overdue connection is not cut while no new connection needs its seat). Do: with two seats and
/// one client, pause past the connection's bound between the server's `PK_OK` and the signature, as OpenSSH does while a
/// person types a key's passphrase; then run the command. Expect: the connection served to its end, marked overdue and
/// not reaped.
#[test]
fn a_passphrase_pause_is_not_cut_while_a_seat_is_free() {
  let (transcript, seen) = served(TWO_SEATS, |address| session(address, PAUSE_NS, 0));
  assert_eq!(transcript, Some(pushed()));
  assert_eq!((seen.counts.reaped, seen.counts.overdue >= 1), (0, true));
}

/// A-651 (main's ruling: the most overdue is reaped when a new connection needs its seat). Do: with one seat, pause a
/// client after the server's `PK_OK` until its connection ends; meanwhile connect a second client, which needs the seat,
/// and run its command. Expect: the paused connection reaped well before its patience ran out and the second served to
/// its end; the reap counted in authentication, which backs nothing off, since the reaped connection had proved no one.
#[test]
fn a_passphrase_pause_is_reaped_when_a_new_connection_needs_its_seat() {
  let ((first_cut, second), seen) = served(ONE_SEAT, |address| {
    let (paused, go) = mpsc::channel();
    let first = std::thread::spawn(move || {
      let mut peer = Peer::connect(address)?;
      (query(&mut peer, &HELD_SEED)? == 60).then_some(())?;
      paused.send(()).ok()?;
      Some(peer.ended())
    });
    let second = go
      .recv_timeout(Duration::from_nanos(PATIENCE_NS))
      .ok()
      .and_then(|()| session(address, 0, 0));
    (first.join().ok().flatten(), second)
  });
  assert_eq!((first_cut, second), (Some(true), Some(pushed())));
  assert_eq!(
    (seen.counts.reaped, seen.learned[1].1, seen.backoffs[1]),
    (1, 1, 0)
  );
}

/// A-651 (main's ruling; a push's client compresses before it sends). Do: with two seats and one client, run the command
/// and pause past the bound before sending the pack. Expect: the push served to its end, marked overdue and not reaped.
#[test]
fn a_slow_push_is_not_cut_while_a_seat_is_free() {
  let (transcript, seen) = served(TWO_SEATS, |address| session(address, 0, PAUSE_NS));
  assert_eq!(transcript, Some(pushed()));
  assert_eq!((seen.counts.reaped, seen.counts.overdue >= 1), (0, true));
}

/// A-651 (main's ruling). Do: with one seat, run a command and pause before the pack until the connection ends; meanwhile
/// connect a second client, which needs the seat, and run its command. Expect: the paused push reaped and the second
/// served; the reap counted in the running phase, which, since the reaped connection was proven, backs off once.
#[test]
fn a_slow_push_is_reaped_when_a_new_connection_needs_its_seat() {
  let ((first_cut, second), seen) = served(ONE_SEAT, |address| {
    let (paused, go) = mpsc::channel();
    let first = std::thread::spawn(move || {
      let mut peer = Peer::connect(address)?;
      (query(&mut peer, &HELD_SEED)? == 60).then_some(())?;
      (sign(&mut peer, &HELD_SEED)? == 52).then_some(())?;
      exec(&mut peer, b"git-receive-pack '/r.git'").then_some(())?;
      peer.next(&[94])?;
      paused.send(()).ok()?;
      Some(peer.ended())
    });
    let second = go
      .recv_timeout(Duration::from_nanos(PATIENCE_NS))
      .ok()
      .and_then(|()| session(address, 0, 0));
    (first.join().ok().flatten(), second)
  });
  assert_eq!((first_cut, second), (Some(true), Some(pushed())));
  assert_eq!(
    (
      seen.counts.reaped,
      seen.counts.full >= 1,
      seen.learned[3].1,
      seen.backoffs[3]
    ),
    (1, true, 1, 1)
  );
}

/// A-651 part 3 (a key whose record lives elsewhere). Do: with a site whose connection lookup cannot say of any key and
/// whose record lookup holds the held key, authenticate and run the command. Expect: the session waits for the lookup,
/// then proves the principal, and the command runs to its end as with a lookup that answers at once.
#[test]
fn a_key_looked_up_where_its_record_lives_proves_its_principal() {
  let (transcript, seen) = served_by(ONE_SEAT, || LooksUp, |address| session(address, 0, 0));
  assert_eq!(transcript, Some(pushed()));
  assert_eq!(seen.counts.commands_run, 1);
}

/// Shape: the shards of the daemon the cross-shard test runs: two, so a repository can live on a shard other than the
/// listener's.
const SHARDS: u16 = 2;
/// Shape: the partition of the listener's shard.
const LISTENER: usize = 0;
/// Shape: the partition of the shard the listener's connections move to.
const AWAY: usize = 1;
/// Shape: the uid of the repositories' owner, whose key the credential record proves.
const OWNER: u32 = 1234;

/// The repositories' owner, the principal of the human's channel that created them.
fn owner() -> Principal {
  Principal::Uid {
    host: HostId(0),
    uid: OWNER,
  }
}

/// Starts every service as [`SaysWhere`].
#[derive(Clone, Copy)]
struct StartsEvery;

impl Services for StartsEvery {
  type Command = SaysWhere;

  fn start(&mut self, start: &Start<'_>) -> Result<SaysWhere, Unserved> {
    let name = start
      .repository
      .map_or("", |repository| repository.name.as_str());
    let shard = slates_rt::futures::shard_id().map_or(u16::MAX, |shard| shard.0);
    Ok(SaysWhere {
      out: format!("{name} on shard {shard}\n").into_bytes(),
    })
  }
}

/// A command that writes the repository it was started for and the runtime shard it was started on, then exits 0:
/// where its `exec` was dispatched.
struct SaysWhere {
  /// What it wrote and the channel has not taken.
  out: Vec<u8>,
}

impl Command for SaysWhere {
  fn input(&mut self, _run: &[u8]) -> Result<(), Refused> {
    Ok(())
  }

  fn input_end(&mut self) {}

  async fn step(&mut self, _gone: ClientGone<'_>) -> Result<Stepped, Refused> {
    Ok(Stepped {
      consumed: 0,
      next: Next::Exited(0),
    })
  }

  fn output(&self) -> (&[u8], &[u8]) {
    (&[], &self.out)
  }

  fn sent(&mut self, _stderr: usize, stdout: usize) {
    self.out.drain(..stdout.min(self.out.len()));
  }
}

/// Shape: what [`Streams`] writes, within the test client's channel window ([`CLIENT_WINDOW`], never adjusted) and past
/// what a loopback socket pair buffers while its reader reads nothing, so a client that reads late leaves the edge's
/// writes waiting: 8 MiB, as the HTTP edge's `LARGE` reply. 960 KiB was not: with the client gated on a write waiting,
/// none waited in 20 runs of 20 (2026-11-23, adacachy2).
const STREAMED: usize = 8 << 20;

thread_local! {
  /// Each write [`Streams`] heard of, as the connection reported it (`Command::paced`), on this thread: an edge runs on
  /// the test's own thread ([`served_keyed`] runs its runtime there), so each test reads only its own command's writes.
  static PACED: std::cell::RefCell<Vec<crate::vcs_store::upload::Sent>> =
    const { std::cell::RefCell::new(Vec::new()) };
  /// How many times a [`Streams`] heard a write wait (`Command::write_waits`), on this thread.
  static HEARD_WAITING: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The most writes waiting on their clients the edge counted when a [`Streams`] heard one wait (`Command::write_waits`):
/// set on the shard's thread, read by the client's, which reads nothing until it moves.
static WAITING_SEEN: AtomicU64 = AtomicU64::new(0);

/// Whether the edge counts a write waiting on its client within `for_ns` ([`WAITING_SEEN`]), looked at every
/// [`TICK_NS`].
fn a_write_waits_within(for_ns: u64) -> bool {
  let until = Instant::now() + Duration::from_nanos(for_ns);
  while WAITING_SEEN.load(Ordering::SeqCst) == 0 && Instant::now() < until {
    std::thread::park_timeout(Duration::from_nanos(TICK_NS));
  }
  WAITING_SEEN.load(Ordering::SeqCst) > 0
}

/// What [`Streams`] writes: [`STREAMED`] bytes, each its offset modulo 251.
fn streamed() -> Vec<u8> {
  (0..STREAMED)
    .map(|at| u8::try_from(at % 251).unwrap())
    .collect()
}

/// A command that writes [`STREAMED`] bytes and exits 0, keeping every write of the connection it hears of in [`PACED`].
#[derive(Default)]
struct Streams {
  /// What it wrote and the channel has not taken.
  out: Vec<u8>,
  /// Whether it wrote.
  wrote: bool,
}

impl Command for Streams {
  fn input(&mut self, _run: &[u8]) -> Result<(), Refused> {
    Ok(())
  }

  fn input_end(&mut self) {}

  async fn step(&mut self, _gone: ClientGone<'_>) -> Result<Stepped, Refused> {
    if !self.wrote {
      self.wrote = true;
      self.out = streamed();
    }
    Ok(Stepped {
      consumed: 0,
      next: Next::Exited(0),
    })
  }

  fn output(&self) -> (&[u8], &[u8]) {
    (&[], &self.out)
  }

  fn sent(&mut self, _stderr: usize, stdout: usize) {
    self.out.drain(..stdout.min(self.out.len()));
  }

  fn paced(&mut self, sent: crate::vcs_store::upload::Sent) {
    PACED.with_borrow_mut(|paced| paced.push(sent));
  }

  fn write_waits(&mut self) {
    HEARD_WAITING.with(|heard| heard.set(heard.get().saturating_add(1)));
    WAITING_SEEN.fetch_max(super::writes_waiting_here(), Ordering::SeqCst);
  }
}

/// [`Site`] running git's upload service as [`Streams`].
struct StreamsSite;

impl SshSite for StreamsSite {
  type Keys = Keys;
  type Command = Streams;

  fn keys(&mut self) -> Keys {
    Keys
  }

  async fn lookup(&mut self, user: &[u8], key: &UserKey, key_blob: &[u8]) -> Holding<Principal> {
    Keys.holding(user, key, key_blob)
  }

  fn locate(&self, _command: &Asked) -> Located {
    Located::Here
  }

  fn dispatch(
    &mut self,
    _principal: &Principal,
    _command: &Asked,
    _git_protocol: Option<&[u8]>,
  ) -> Dispatched<Streams> {
    Dispatched::Run(Streams::default())
  }
}

/// A-859 part A on SSH (GAPS: "the SSH edge's writes heard (SSH fetches price cold)"; main 01a20182's ruling of
/// 2026-11-22 06:32: a link's price learned from the time the edge's writes waited for the peer, from the first that
/// found the socket full), the client's late read gated on the edge's own word (main 01a20182's ruling (a) of 2026-11-23
/// 20:08). Do: run a command writing [`STREAMED`] bytes for a client that reads nothing until the edge counts a write
/// waiting on it ([`super::WRITES_WAITING`], told to the command, `Command::write_waits`), then reads it all. Expect: a write
/// counted waiting before the client read a byte; the client reads every byte, each the command's; the command hears
/// the connection's writes while it runs (`Command::paced`), their bytes at least what it wrote; some found the socket
/// full and waited; what a fetch's pacing learns from them, the bytes from that first wait on, past 256 KiB; and no write
/// counted waiting once the session ends. Red before: the client read a tenth of a liveness window late, which a loaded
/// box (adacachy2, load 35 to 70) and the TSan lane outlasted before the socket filled.
#[test]
fn a859_an_ssh_commands_writes_to_a_client_that_reads_late_are_heard_with_their_waits() {
  PACED.with_borrow_mut(Vec::clear);
  WAITING_SEEN.store(0, Ordering::SeqCst);
  let (session, seen) = served_by(
    ONE_SEAT,
    || StreamsSite,
    |address| {
      let mut peer = Peer::connect(address)?;
      (query(&mut peer, &HELD_SEED)? == 60).then_some(())?;
      (sign(&mut peer, &HELD_SEED)? == 52).then_some(())?;
      exec(&mut peer, b"git-upload-pack '/r.git'").then_some(())?;
      // Nothing is read until the edge says a write waits on this client, however slowly the edge runs.
      let gated = a_write_waits_within(PATIENCE_NS);
      Some((gated, transcript(&mut peer)))
    },
  );
  let (gated, transcript) = session.expect("the session");
  let paced = PACED.with_borrow(Vec::clone);
  let written: u64 = paced.iter().map(|sent| sent.bytes).sum();
  let mut pacing = crate::vcs_store::upload::Pacing::default();
  let learned: u64 = paced
    .iter()
    .filter_map(|sent| pacing.sent(*sent))
    .map(|(_, bytes)| bytes)
    .sum();
  assert!(
    gated,
    "a write counted waiting before the client read a byte"
  );
  assert!(
    transcript.out == streamed(),
    "every byte read, each the command's: {} of {STREAMED}",
    transcript.out.len()
  );
  assert!(
    written >= STREAMED as u64,
    "{written} bytes heard written of {STREAMED}"
  );
  assert!(
    paced.iter().any(|sent| sent.waited),
    "a write waited for the client: {} writes heard",
    paced.len()
  );
  assert!(learned > 256 << 10, "learned {learned} bytes");
  assert_eq!(
    seen.writes_waiting, 0,
    "no write counted waiting once the session ended"
  );
}

/// A-859 part A on SSH, through the daemon's own command (w-svn's agreement of 2026-11-23): the daemon's SSH services wrap
/// git's commands in the Subversion tunnel's `svn::EitherCommand`. Do: wrap a [`Streams`] as another service's command
/// and tell the wrapper of a write (`Command::paced`), then of a write's wait (`Command::write_waits`, main 01a20182's
/// ruling (a) of 2026-11-23 20:08). Expect: the command inside hears both. Red before: the wrapper kept the trait's no-op
/// default and the write was lost, so the daemon's git fetches over SSH priced cold.
#[test]
fn a859_a_write_heard_by_the_svn_sites_command_reaches_the_git_command_it_wraps() {
  let sent = crate::vcs_store::upload::Sent {
    bytes: 7_771,
    ns: 31_337,
    waited: true,
  };
  let mut wrapped: super::svn::EitherCommand<Streams, Streams> =
    super::svn::EitherCommand::Other(Streams::default());
  wrapped.paced(sent);
  assert!(
    PACED.with_borrow(|paced| paced.contains(&sent)),
    "the write reached the command the wrapper carries"
  );
  let heard = HEARD_WAITING.with(std::cell::Cell::get);
  wrapped.write_waits();
  assert_eq!(
    HEARD_WAITING.with(std::cell::Cell::get),
    heard + 1,
    "a write's wait reached the command the wrapper carries"
  );
}

/// The production site over the record's keys and the repositories' partitions, its services [`StartsEvery`].
fn production_site() -> ToolSite<RecordKeys, ShardRepositories, StartsEvery> {
  ToolSite::new(RecordKeys, ShardRepositories, StartsEvery)
}

/// The SSH edge on `daemon`: an edge's state kept on every shard, and on the listener's shard its listener serving
/// [`production_site`]. The listener's address.
fn ssh_edge(daemon: &Daemon) -> SocketAddrV4 {
  let bounds = Bounds::of_shard(TWO_SEATS, ROOM_BYTES, TICK_NS);
  let kept = crate::daemon::observe_at(daemon, AWAY, move |_state| {
    keep_here(EdgeState::arrivals(bounds)).is_ok()
  });
  assert!(kept, "the other shard keeps an edge");
  crate::daemon::observe_at(daemon, LISTENER, move |_state| {
    let listener =
      TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0), bounds.backlog()).ok()?;
    let address = listener.local_addr().ok()?;
    let state = keep_here(EdgeState::new(bounds, HOST_SEED)).ok()?;
    let task = slates_rt::futures::spawn(async move {
      let _ = serve(listener, state, production_site).await;
    })
    .ok()?;
    slates_rt::futures::detach(task).ok()?;
    Some(address)
  })
  .expect("the listener's shard serves the edge")
}

/// A git repository's name that routes to partition `partition` of the daemon's.
fn name_on(partition: usize) -> String {
  (0u32..)
    .map(|serial| format!("ssh-{serial}.git"))
    .find(|name| usize::from(crate::verbs::owner_of_name(name, usize::from(SHARDS))) == partition)
    .expect("a name routes there")
}

/// Creates the git repository `name` on its partition `partition`, owned by [`owner`], as a client's creation is made:
/// answered from a task of the shard while this thread waits for its record ([`crate::test_store::create_on`]), so the
/// shard is never held through the store's commit
/// (docs/bugs/2026-11-24-a-test-creation-held-its-shard-through-the-stores-commit.md).
fn create(daemon: &Daemon, partition: usize, name: &str) {
  crate::test_store::create_on(
    daemon,
    partition,
    &owner(),
    (name, VcsTool::Git, ObjectFormat::Sha1, "main"),
  );
}

/// Enrolls the held key for [`owner`] on the partition its id routes to, as the human surface enrolls one (§4.13).
fn enroll_held_key(daemon: &Daemon) {
  let material = CredentialMaterial::SshKey {
    blob: blob(&HELD_SEED),
  };
  let id = crate::credentials::id_of(&material);
  let partition = usize::from(crate::credentials::owner_of(&id, usize::from(SHARDS)));
  let reply = crate::daemon::observe_at(daemon, partition, move |state| {
    let proves = WirePrincipal::Uid {
      host: 0,
      uid: OWNER,
    };
    let proof = crate::credentials::enroll_proof(&state.issuer_secret, &proves, &material, None);
    crate::verbs::dispatch(
      state,
      1,
      &owner(),
      RequestBody::EnrollCredential {
        principal: proves,
        material,
        expires_ns: None,
        proof,
      },
    )
  });
  assert_eq!(reply, ReplyBody::CredentialEnrolled { id });
}

/// A whole session with the held key that runs `git-upload-pack` on the repository `name`: everything it gave.
fn upload(address: SocketAddrV4, name: &str) -> Option<Transcript> {
  let mut peer = Peer::connect(address)?;
  (query(&mut peer, &HELD_SEED)? == 60).then_some(())?;
  (sign(&mut peer, &HELD_SEED)? == 52).then_some(())?;
  exec(&mut peer, format!("git-upload-pack '/{name}'").as_bytes()).then_some(())?;
  Some(transcript(&mut peer))
}

/// The edge's counts on partition `partition`'s shard.
fn counts_on(daemon: &Daemon, partition: usize) -> Counts {
  crate::daemon::observe_at(daemon, partition, |_state| {
    here().and_then(|edge| edge.with(EdgeState::counts))
  })
  .expect("the shard keeps an edge")
}

/// The transcript of [`SaysWhere`] started for the repository `name` on runtime shard `shard`: its words, then
/// exit-status, EOF and close, in that order, and the connection ended.
fn said_where(name: &str, shard: u16) -> Transcript {
  Transcript {
    out: format!("{name} on shard {shard}\n").into_bytes(),
    err: Vec::new(),
    status: Some(0),
    order: vec![94, 98, 96, 97],
    ended: true,
  }
}

/// A-651 part 4 (main's ruling for the HTTP edge, A-625 part 3: a connection moves to its repository's owner shard;
/// D-14). Do: on a two-shard daemon whose SSH edge listens on the first shard, enroll the owner's key in the credential
/// record and create a git repository on each shard's partition; then, on a connection each, authenticate with the key
/// and run `git-upload-pack` on each repository. Expect: each command started for its own repository on the shard that
/// holds it, its words and exit 0 in order; the listener's shard accepted both, ran its own repository's command and
/// moved the other connection, which the other shard seated and ran, so every `exec` was dispatched where its
/// repository's partition lives.
#[test]
fn an_exec_moves_its_connection_to_the_shard_that_holds_its_repository() {
  let (_store, daemon) = crate::test_store::audit_daemon_of_stored(SHARDS);
  let address = ssh_edge(&daemon);
  enroll_held_key(&daemon);
  let names = [name_on(LISTENER), name_on(AWAY)];
  create(&daemon, LISTENER, &names[0]);
  create(&daemon, AWAY, &names[1]);
  let shards = [LISTENER, AWAY]
    .map(|partition| crate::daemon::observe_at(&daemon, partition, |state| state.shard));
  let transcripts = [upload(address, &names[0]), upload(address, &names[1])];
  let counts = [LISTENER, AWAY].map(|partition| {
    let counts = counts_on(&daemon, partition);
    (
      counts.accepted,
      counts.moved,
      counts.arrived,
      counts.commands_run,
    )
  });
  daemon.stop();
  assert_eq!(
    (transcripts, counts),
    (
      [
        Some(said_where(&names[0], shards[0])),
        Some(said_where(&names[1], shards[1]))
      ],
      [(2, 1, 0, 1), (0, 0, 1, 1)]
    )
  );
}

/// A-688 (§4.17.4 "svn+ssh": over slates' own SSH server `svnserve -t` is read from the `exec` request and served in
/// the daemon, the principal the one the client's key proved). Do: authenticate with the held key, run `svnserve -t`
/// through the site with Subversion's tunnel over an empty repository the key's principal owns, send a scripted stock
/// client's session (its answer to the greeting naming the repository, `EXTERNAL`, `get-latest-rev`) and EOF, and read
/// to the end. Expect: what stock `svnserve -t` 1.15.0 wrote on that session (`super::svn::tests`' recording), its
/// greeting less `svndiff1`, as standard output; nothing on standard error; exit-status 0, EOF and close, in order; one
/// command run.
#[test]
fn an_svnserve_tunnel_serves_a_stock_session_over_the_channel() {
  let site = || svn_tests::tunnel_site(Keys, HOLDER);
  let (transcript, seen) = served_by(ONE_SEAT, site, |address| {
    let mut peer = Peer::connect(address)?;
    (query(&mut peer, &HELD_SEED)? == 60).then_some(())?;
    (sign(&mut peer, &HELD_SEED)? == 52).then_some(())?;
    exec(&mut peer, b"svnserve -t").then_some(())?;
    send_data(&mut peer, &svn_tests::latest_client());
    send_eof(&mut peer);
    Some(transcript(&mut peer))
  });
  assert_eq!(
    transcript,
    Some(Transcript {
      out: svn_tests::latest_answer(),
      err: Vec::new(),
      status: Some(0),
      order: vec![94, 98, 96, 97],
      ended: true,
    })
  );
  assert_eq!(
    (seen.counts.commands_run, seen.counts.commands_refused),
    (1, 0)
  );
}

/// Multi-shard `svn+ssh://` compliance: `svnserve -t` learns the repository name only after the SSH channel carries
/// the client's ra_svn greeting reply, so the running tunnel must migrate to the repository's owner shard rather than
/// refusing repos owned by non-listener shards. Do: on a two-shard daemon whose SSH edge listens on `LISTENER`, enroll
/// the owner's key and create a Subversion repository on each shard; connect over SSH for each, exec `svnserve -t`,
/// send the greeting reply naming each repository plus `EXTERNAL` and `get-latest-rev`. Expect: both tunnels answer
/// `( success ( 0 ) )` with exit-status 0 and empty stderr, and `LISTENER` moved one connection that `AWAY` received.
#[test]
fn an_svnserve_tunnel_moves_to_the_shard_that_holds_its_repository() {
  let (_store, daemon) = crate::test_store::audit_daemon_of_stored(SHARDS);
  let bounds = Bounds::of_shard(TWO_SEATS, ROOM_BYTES, TICK_NS);
  let kept = crate::daemon::observe_at(&daemon, AWAY, move |_state| {
    keep_here(EdgeState::arrivals(bounds)).is_ok()
  });
  assert!(kept, "the other shard keeps an edge");
  let address = crate::daemon::observe_at(&daemon, LISTENER, move |_state| {
    let listener =
      TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0), bounds.backlog()).ok()?;
    let address = listener.local_addr().ok()?;
    let state = keep_here(EdgeState::new(bounds, HOST_SEED)).ok()?;
    let room = u64::try_from(ROOM_BYTES).unwrap_or(u64::MAX);
    let task = slates_rt::futures::spawn(async move {
      let _ = serve(listener, state, move || {
        super::daemon_edge::daemon_site(room)
      })
      .await;
    })
    .ok()?;
    slates_rt::futures::detach(task).ok()?;
    Some(address)
  })
  .expect("the listener's shard serves the edge");
  enroll_held_key(&daemon);
  let svn_name_on = |partition: usize| -> String {
    (0u32..)
      .map(|serial| format!("svn-ssh-{serial}"))
      .find(|name| usize::from(crate::verbs::owner_of_name(name, usize::from(SHARDS))) == partition)
      .expect("a name routes there")
  };
  let names = [svn_name_on(LISTENER), svn_name_on(AWAY)];
  for (partition, name) in [(LISTENER, &names[0]), (AWAY, &names[1])] {
    let _ = crate::test_store::create_on(
      &daemon,
      partition,
      &owner(),
      (name, VcsTool::Subversion, ObjectFormat::Revisions, "main"),
    );
  }
  let run_tunnel = |name: &str| -> Option<Transcript> {
    let url = format!("svn+ssh://localhost/{name}");
    let client = format!(
      "( 2 ( edit-pipeline svndiff1 accepts-svndiff2 absent-entries depth mergeinfo log-revprops ) \
       {}:{url} 10:testclient ( ) ) ( EXTERNAL ( 0: ) ) ( get-latest-rev ( ) ) ",
      url.len(),
    );
    let mut peer = Peer::connect(address)?;
    (query(&mut peer, &HELD_SEED)? == 60).then_some(())?;
    (sign(&mut peer, &HELD_SEED)? == 52).then_some(())?;
    exec(&mut peer, b"svnserve -t").then_some(())?;
    send_data(&mut peer, client.as_bytes());
    send_eof(&mut peer);
    Some(transcript(&mut peer))
  };
  let transcripts = [run_tunnel(&names[0]), run_tunnel(&names[1])];
  let counts = [LISTENER, AWAY].map(|partition| {
    let counts = counts_on(&daemon, partition);
    (counts.accepted, counts.moved, counts.arrived)
  });
  daemon.stop();
  for (idx, got) in transcripts.iter().enumerate() {
    let got = got
      .as_ref()
      .unwrap_or_else(|| panic!("tunnel {idx} returned no transcript"));
    assert_eq!(
      got.status,
      Some(0),
      "stderr: {}",
      String::from_utf8_lossy(&got.err)
    );
    assert!(
      got.err.is_empty(),
      "stderr: {}",
      String::from_utf8_lossy(&got.err)
    );
    assert!(
      got.out.ends_with(b"( success ( 0 ) ) "),
      "unexpected tunnel {idx} output: {}",
      String::from_utf8_lossy(&got.out)
    );
  }
  assert_eq!(counts, [(2, 1, 0), (0, 0, 1)]);
}
