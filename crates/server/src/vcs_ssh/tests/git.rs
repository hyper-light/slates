use std::future::Future;
use std::task::{Context, Poll, Waker};

use slates_db::HostId;
use slates_db::catalog::{
  ObjectFormat, Principal, RepositoryId, RepositoryPolicy, RepositoryRecord, VcsTool,
};
use slates_git::http::Version;
use slates_git::object_name::ObjectFormat as GitFormat;
use slates_git::pktline::{self, Packet};
use slates_git::store::Repository as GitStore;
use slates_git::upload::{PackPlan, PackRefused, PackSource, Served};
use slates_vcs::ContentStore;

use super::super::site::{
  ClientGone, Command, GIT_DIE_STATUS, Next, Refused, Service, Services, Start, Stepped,
  ToolServices, Unserved,
};
use super::UploadCommand;
use crate::vcs_http::git::upload::RequestChargeRefused;
use crate::vcs_http::git::{StoreLender, ThisShard};
use crate::vcs_store::hg_view::ServedViews;

/// Shape: the content store's budget and window the test's empty repository is kept in.
const STORE_BUDGET: u64 = 1 << 20;
/// Shape: as [`STORE_BUDGET`]: a window of many identities.
const STORE_WINDOW: usize = 1 << 16;
/// Shape: the branch the test repository's `HEAD` names, unborn.
const UNBORN_HEAD: &[u8] = b"refs/heads/main";
/// Shape: the room each request is admitted: more than any request here.
const ROOM: u64 = 1 << 20;
/// Shape: the repository whose store the test lender holds.
const HELD: RepositoryId = RepositoryId { bytes: [0; 16] };
/// Shape: a v2 `ls-refs` request, whole.
const LS_REFS: &[u8] = b"0014command=ls-refs\n0000";
/// Shape: a flush alone, with which a client ends its session.
const FLUSH: &[u8] = b"0000";
/// Shape: [`LS_REFS`]'s first packet alone, whole, its flush not yet sent.
const LS_REFS_FIRST_PACKET: &[u8] = b"0014command=ls-refs\n";

/// An empty SHA-1 repository's store, kept for the test's life.
struct EmptyRepository {
  /// Its index, versions and greens: none yet.
  repository: GitStore,
  /// Its content: none yet.
  store: ContentStore,
}

/// What [`NoPacks`] answers if asked: no session of these tests begins a pack, so the refusal is never read. Past
/// admission is the plainest one slates-git has (A-640 part 3 removed the stall these tests gave before), as the HTTP
/// edge's tests answer.
fn no_pack() -> PackRefused {
  PackRefused::PastAdmission(slates_git::PastAdmission { asked: 1, left: 0 })
}

/// A pack source no session of these tests begins: an empty repository has nothing to pack.
#[derive(Clone, Copy, Debug)]
struct NoPacks;

impl PackSource for NoPacks {
  type Pack = ();

  fn begin(
    &mut self,
    _served: &Served<'_>,
    _plan: &PackPlan<'_>,
    _admission: &mut slates_git::Admission,
  ) -> Result<(), PackRefused> {
    Err(no_pack())
  }

  fn write(
    &mut self,
    _served: &Served<'_>,
    _pack: &mut (),
    _admission: &mut slates_git::Admission,
    _out: &mut Vec<u8>,
    _room: usize,
  ) -> Result<bool, PackRefused> {
    Err(no_pack())
  }
}

/// Simulated live shard budget shared across concurrent SSH test sessions (R2: `&'static AtomicU64`, zero locks).
struct SharedBudget {
  remaining: std::sync::atomic::AtomicU64,
}

impl SharedBudget {
  fn new(bytes: u64) -> &'static Self {
    Box::leak(Box::new(Self {
      remaining: std::sync::atomic::AtomicU64::new(bytes),
    }))
  }

  fn remaining(&self) -> u64 {
    self.remaining.load(std::sync::atomic::Ordering::Relaxed)
  }

  fn charge(&self, bytes: u64) -> Result<(), RequestChargeRefused> {
    if bytes == 0 {
      return Ok(());
    }
    self
      .remaining
      .fetch_update(
        std::sync::atomic::Ordering::Relaxed,
        std::sync::atomic::Ordering::Relaxed,
        |left| left.checked_sub(bytes),
      )
      .map(|_| ())
      .map_err(|_| RequestChargeRefused::BudgetExceeded)
  }

  fn release(&self, bytes: u64) {
    if bytes > 0 {
      self
        .remaining
        .fetch_add(bytes, std::sync::atomic::Ordering::Relaxed);
    }
  }
}

/// Lends the repository [`HELD`]'s store, an empty one, and no other.
#[derive(Clone, Copy)]
struct Lends {
  /// The store, kept for the test's life.
  held: &'static EmptyRepository,
  /// The pack source.
  packs: NoPacks,
  /// Live simulated shard budget shared across cloned lenders for concurrent-seat tests (A-948).
  budget: &'static SharedBudget,
}

impl Lends {
  /// A lender of a fresh empty repository's store.
  fn empty() -> Lends {
    Self::with_room(ROOM)
  }

  /// A lender reporting and charging against a shared `shard_room` budget.
  fn with_room(shard_room: u64) -> Lends {
    let held = Box::leak(Box::new(EmptyRepository {
      repository: GitStore::new(GitFormat::Sha1),
      store: ContentStore::new(STORE_BUDGET, STORE_WINDOW).expect("a content store"),
    }));
    Lends {
      held,
      packs: NoPacks,
      budget: SharedBudget::new(shard_room),
    }
  }
}

impl StoreLender for Lends {
  type Packs = NoPacks;

  type Hold = (RepositoryId, Principal);

  fn hold(&mut self, id: RepositoryId, reader: &Principal) -> Option<(RepositoryId, Principal)> {
    self.holds(id).then(|| (id, reader.clone()))
  }

  fn lend_held<R>(
    &mut self,
    (id, reader): &(RepositoryId, Principal),
    step: impl FnOnce(&slates_git::upload::Served<'_>, &mut NoPacks) -> R,
  ) -> Option<R> {
    self.lend((*id, reader), step)
  }

  fn holds(&self, id: RepositoryId) -> bool {
    id == HELD
  }

  fn room(&mut self, _repository: RepositoryId) -> Option<u64> {
    Some(self.budget.remaining())
  }

  fn charge_request(&mut self, bytes: u64) -> Result<(), RequestChargeRefused> {
    self.budget.charge(bytes)
  }

  fn release_request(&mut self, bytes: u64) {
    self.budget.release(bytes);
  }

  fn lend<R>(
    &mut self,
    (id, _reader): (RepositoryId, &Principal),
    step: impl FnOnce(&Served<'_>, &mut NoPacks) -> R,
  ) -> Option<R> {
    self.lent(id, UNBORN_HEAD, step)
  }

  fn lend_objects<R>(
    &mut self,
    id: RepositoryId,
    step: impl FnOnce(&Served<'_>, &mut NoPacks) -> R,
  ) -> Option<R> {
    self.lent(id, &[], step)
  }
}

impl Lends {
  /// Runs `step` over the empty store with `head` as `HEAD`'s branch, when `id` is the one held.
  fn lent<R>(
    &mut self,
    id: RepositoryId,
    head: &[u8],
    step: impl FnOnce(&Served<'_>, &mut NoPacks) -> R,
  ) -> Option<R> {
    let held = self.held;
    let served = Served {
      repository: &held.repository,
      store: &held.store,
      refs: &[],
      head,
    };
    self.holds(id).then(|| step(&served, &mut self.packs))
  }
}

/// The session's principal: the repository's owner.
fn reader() -> Principal {
  Principal::Uid {
    host: HostId(0),
    uid: 1,
  }
}

/// `future`'s output, polled once: the command's steps never wait.
fn ready<F: Future>(future: F) -> F::Output {
  let mut future = std::pin::pin!(future);
  match future
    .as_mut()
    .poll(&mut Context::from_waker(Waker::noop()))
  {
    Poll::Ready(output) => output,
    Poll::Pending => panic!("a step that waits"),
  }
}

/// Steps `command` until it waits or exits, as the edge does, taking all it writes: what it wrote, what it consumed, and
/// what it waits for.
fn run(command: &mut UploadCommand<Lends>) -> (Vec<u8>, usize, Next) {
  let mut written = Vec::new();
  let mut consumed = 0;
  loop {
    let Stepped {
      consumed: took,
      next,
    } = ready(command.step(ClientGone::never())).expect("a step");
    consumed += took;
    let out = command.output().1.to_vec();
    command.sent(0, out.len());
    written.extend(out);
    if next != Next::More {
      return (written, consumed, next);
    }
  }
}

/// Whether `haystack` holds `needle`.
fn holds(haystack: &[u8], needle: &[u8]) -> bool {
  haystack
    .windows(needle.len())
    .any(|window| window == needle)
}

/// A-651 part 2 (A-640 part 2's upload-pack over SSH; gitprotocol-v2). Do: start a v2 session over an empty repository's
/// store, then send an `ls-refs` request, then a flush alone. Expect: the advertisement first, unasked (`version 2`, with
/// `ls-refs=unborn`); the `ls-refs` answer the flush alone, the request's 24 bytes consumed; and the flush ending the
/// session, exit 0.
#[test]
fn an_ssh_session_advertises_answers_each_request_and_ends_at_a_flush() {
  let mut command = UploadCommand::new(Lends::empty(), (HELD, reader()), Version::V2, u64::MAX);
  let (advertisement, _, waiting) = run(&mut command);
  command.input(LS_REFS).expect("taken");
  let ls_refs = run(&mut command);
  command.input(FLUSH).expect("taken");
  let ended = run(&mut command);
  assert!(
    advertisement.starts_with(b"000eversion 2\n"),
    "{advertisement:?}"
  );
  assert!(holds(&advertisement, b"ls-refs=unborn"));
  assert_eq!(
    (waiting, ls_refs, ended),
    (
      Next::Input,
      (FLUSH.to_vec(), LS_REFS.len(), Next::Input),
      (Vec::new(), FLUSH.len(), Next::Exited(0))
    )
  );
}

/// A-651 part 2 (git's server dies on a request it refuses, `serve.c`). Do: after the advertisement, send bytes that are
/// no pkt-line. Expect: git's `ERR` answer, every byte consumed, and the session ended with git's `die` status.
#[test]
fn a_refused_request_is_answered_in_gits_words_and_ends_the_session() {
  let mut command = UploadCommand::new(Lends::empty(), (HELD, reader()), Version::V2, u64::MAX);
  let _ = run(&mut command);
  command.input(b"zzzz").expect("taken");
  let (answer, consumed, next) = run(&mut command);
  assert!(holds(&answer, b"ERR "), "{answer:?}");
  assert_eq!((consumed, next), (4, Next::Exited(GIT_DIE_STATUS)));
}

/// A-651 part 2 (slates-git answers protocols v0 and v1 statelessly alone, A-640 part 3, and a v0 client over SSH
/// negotiates in rounds on one stream, a session owed). Do: start a session at protocol v0 (no `GIT_PROTOCOL`), then one
/// at v1. Expect: each answered with one whole `ERR` packet naming protocol v2 and no advertisement, nothing consumed,
/// and the session ended with git's `die` status.
#[test]
fn a_v0_or_v1_session_is_refused_until_its_stateful_session_is_served() {
  let refused = |version| {
    let mut command = UploadCommand::new(Lends::empty(), (HELD, reader()), version, u64::MAX);
    let (answer, consumed, next) = run(&mut command);
    let packet = match pktline::read(&answer, 0) {
      Ok(Some((Packet::Data(data), length))) if length == answer.len() => data.to_vec(),
      _ => Vec::new(),
    };
    let names_v2 = packet.starts_with(b"ERR ") && holds(&packet, b"protocol v2");
    (names_v2, consumed, next)
  };
  let expected = (true, 0, Next::Exited(GIT_DIE_STATUS));
  assert_eq!(
    (refused(Version::V0), refused(Version::V1)),
    (expected, expected)
  );
}

/// A-651 part 2 (`serve.c` `process_request` peeks a request's first packet under `PACKET_READ_GENTLE_ON_EOF`). Do:
/// after the advertisement, send half of a request's first packet and end the input. Expect: nothing answered and the
/// session ended, exit 0, as git's server ends when its input ends before a request's first packet is whole.
#[test]
fn the_end_of_input_before_a_whole_request_ends_the_session() {
  let mut command = UploadCommand::new(Lends::empty(), (HELD, reader()), Version::V2, u64::MAX);
  let _ = run(&mut command);
  command.input(b"0014comm").expect("taken");
  let waiting = run(&mut command);
  command.input_end();
  let ended = run(&mut command);
  assert_eq!(
    (waiting, ended),
    (
      (Vec::new(), 0, Next::Input),
      (Vec::new(), 0, Next::Exited(0))
    )
  );
}

/// A-651 part 2 & A-948 (git's reader is gentle on the end of its input only before a request's first packet is whole:
/// `serve.c` `process_request` clears `PACKET_READ_GENTLE_ON_EOF` once it has peeked that packet, and `pkt-line.c`
/// `get_packet_data` dies at a later short read, at `e1ec09b2`). Do: after the advertisement, send a request's first
/// packet whole, `command=ls-refs`, and end the input before its flush. Expect: nothing answered, the complete first
/// packet drained so the SSH channel window advances (A-948), and on EOF the session refused in git's words, "the
/// remote end hung up unexpectedly", with git's `die` status.
#[test]
fn the_end_of_input_inside_a_request_dies_as_gits_reader_does() {
  let mut command = UploadCommand::new(Lends::empty(), (HELD, reader()), Version::V2, u64::MAX);
  let _ = run(&mut command);
  command.input(LS_REFS_FIRST_PACKET).expect("taken");
  let waiting = run(&mut command);
  command.input_end();
  let ended = ready(command.step(ClientGone::never()));
  assert_eq!(
    (waiting, ended),
    (
      (Vec::new(), LS_REFS_FIRST_PACKET.len(), Next::Input),
      Err(Refused {
        stderr: b"fatal: the remote end hung up unexpectedly\n".to_vec(),
        exit_status: GIT_DIE_STATUS,
      })
    )
  );
}

/// The git repository `id`, the owner's, with no rules.
fn record(id: RepositoryId) -> RepositoryRecord {
  RepositoryRecord {
    index_bits: 0,
    id,
    name: "r.git".to_owned(),
    tool: VcsTool::Git,
    format: ObjectFormat::Sha1,
    default_branch: None,
    owner: reader(),
    policy: RepositoryPolicy {
      version: 1,
      rules: Vec::new(),
      hooks: Vec::new(),
      hooks_env: Vec::new(),
      signers: Vec::new(),
      hg_publishing: true,
    },
  }
}

/// A-651 part 2 and A-683 (the site's step 3). Do: start upload-pack and receive-pack for a repository whose store the
/// lender holds and for one whose store it does not hold, and Mercurial's session for the held one, Mercurial's lender
/// the daemon's ([`ServedViews`], A-680 part 2a), which lends nothing off a shard. Expect: upload-pack started for the
/// held store alone; receive-pack for both, as its driver reads the store the shard lent to its steps holds, never a
/// store lender's; Mercurial's session not served.
#[test]
fn upload_pack_starts_only_over_a_store_the_lender_holds() {
  let mut services = ToolServices::new(Lends::empty(), ServedViews, ThisShard, ROOM);
  let held = record(HELD);
  let unheld = record(RepositoryId { bytes: [1; 16] });
  let principal = held.owner.clone();
  let answers = [
    (Service::GitUploadPack, &held),
    (Service::GitUploadPack, &unheld),
    (Service::GitReceivePack, &held),
    (Service::GitReceivePack, &unheld),
    (Service::Mercurial { hidden: false }, &held),
  ]
  .map(|(service, repository)| {
    let start = Start {
      service,
      repository: Some(repository),
      principal: &principal,
      git_protocol: Some(&b"version=2"[..]),
    };
    services.start(&start).err()
  });
  assert_eq!(answers, [None, Some(Unserved), None, None, Some(Unserved)]);
}

/// Shape: SSH channel window (`256 KiB`) smaller than a 6,000-want partial-clone fetch (`~300 KiB`).
const SSH_CHANNEL_WINDOW: usize = 256 << 10;
/// Shape: SSH data packet chunk size (`32 KiB`, matching RFC 4254 max packet).
const SSH_CHUNK: usize = 32 << 10;
/// Shape: number of `want` lines in a >300 KiB Git protocol-v2 promisor fetch.
const LARGE_WANTS: usize = 6_000;
/// Shape: tight shard room (`4 KiB`) used to verify bounded overload refusal on SSH.
const TIGHT_SHARD_ROOM: u64 = 4 << 10;
/// Shape: number of `want` lines (`~600 KiB`) such that one request fits inside `ROOM` (`1 MiB`)
/// while two concurrent SSH sessions together exceed `ROOM` (`~1.2 MiB > 1 MiB`).
const CONCURRENT_WANTS: usize = 12_000;

/// Builds a Git protocol-v2 `command=fetch` request carrying `wants` distinct `want` lines.
fn v2_fetch_with_wants(wants: usize) -> Vec<u8> {
  let mut request = Vec::with_capacity(wants.saturating_mul(52));
  pktline::write(Packet::Data(b"command=fetch\n"), &mut request).expect("command");
  pktline::write(Packet::Delim, &mut request).expect("delim");
  for index in 0..wants {
    let line = format!("want {index:040x}\n");
    pktline::write(Packet::Data(line.as_bytes()), &mut request).expect("want");
  }
  pktline::write(Packet::Data(b"filter blob:none\n"), &mut request).expect("filter");
  pktline::write(Packet::Data(b"done\n"), &mut request).expect("done");
  pktline::write(Packet::Flush, &mut request).expect("flush");
  request
}

/// Feeds `payload` into `command` while strictly enforcing an SSH receive window of
/// `SSH_CHANNEL_WINDOW` bytes: panics if the window reaches zero with zero bytes consumed
/// (proving absence of the >256 KiB SSH channel-window deadlock).
fn feed_within_window(
  command: &mut UploadCommand<Lends>,
  payload: &[u8],
) -> (Vec<u8>, usize, Next) {
  let mut window = SSH_CHANNEL_WINDOW;
  let mut total_consumed = 0usize;
  let mut written = Vec::new();
  let mut offset = 0usize;
  while offset < payload.len() {
    assert!(
      window > 0,
      "SSH channel window deadlocked at offset {offset} of {} bytes (consumed {total_consumed})",
      payload.len()
    );
    let take = window.min(SSH_CHUNK).min(payload.len() - offset);
    command
      .input(&payload[offset..offset + take])
      .expect("channel input");
    offset += take;
    window -= take;
    let (out, consumed, next) = run(command);
    written.extend_from_slice(&out);
    total_consumed += consumed;
    window += consumed;
    if offset == payload.len() {
      return (written, total_consumed, next);
    }
    assert_eq!(next, Next::Input, "mid-request step must wait for input");
  }
  (written, total_consumed, Next::Input)
}

/// A-948: Do send a >300 KiB (`6,000`-want) Git protocol-v2 `command=fetch` request over SSH
/// while enforcing a 256 KiB channel window, followed by pipelined `ls-refs` + flush-alone on
/// a fresh session. Expect: partial pkt-line bytes are drained and reported in `Stepped::consumed`
/// on each chunk so the window never deadlocks, total consumed equals the request length, and a
/// pipelined `ls-refs` + large `fetch` + flush sequence preserves exact flush boundaries.
#[test]
fn a948_ssh_upload_pack_streams_large_fetch_past_channel_window_without_deadlock() {
  let large_fetch = v2_fetch_with_wants(LARGE_WANTS);
  assert!(
    large_fetch.len() > SSH_CHANNEL_WINDOW,
    "non-vacuity: fetch {} B must exceed 256 KiB SSH channel window",
    large_fetch.len()
  );
  let mut command = UploadCommand::new(Lends::empty(), (HELD, reader()), Version::V2, u64::MAX);
  let _ = run(&mut command);
  // Pipeline `ls-refs` + prefix of `large_fetch` in one arrival to verify flush-boundary isolation.
  let mut pipelined = Vec::new();
  pipelined.extend_from_slice(LS_REFS);
  pipelined.extend_from_slice(&large_fetch[..128]);
  command.input(&pipelined).expect("pipelined input");
  let (ls_out, ls_consumed, ls_next) = run(&mut command);
  assert_eq!(ls_out, FLUSH);
  assert_eq!(ls_consumed, LS_REFS.len() + 122);
  assert_eq!(ls_next, Next::Input);

  // Feed the rest of the >300 KiB fetch strictly inside a 256 KiB window.
  let (fetch_out, rest_consumed, fetch_next) =
    feed_within_window(&mut command, &large_fetch[128..]);
  assert_eq!(
    ls_consumed + rest_consumed,
    LS_REFS.len() + large_fetch.len()
  );
  assert!(
    !fetch_out.is_empty(),
    "upload-pack answered the large fetch"
  );
  // Empty repository refuses unknown wants with Git's `ERR` + exit 128 (`After::Die`).
  assert_eq!(fetch_next, Next::Exited(GIT_DIE_STATUS));
}

/// A-948: Do send a Git protocol-v2 request exceeding the shard's room (`TIGHT_SHARD_ROOM`) to
/// `UploadCommand`, both as complete pkt-lines and as an oversized incomplete packet. Expect:
/// typed refusal naming room exhaustion with `GIT_DIE_STATUS` (never unbounded growth or deadlock).
#[test]
fn a948_ssh_upload_pack_refuses_request_exceeding_shard_room() {
  let oversized = v2_fetch_with_wants(200);
  assert!(oversized.len() as u64 > TIGHT_SHARD_ROOM);
  let mut command = UploadCommand::new(
    Lends::with_room(TIGHT_SHARD_ROOM),
    (HELD, reader()),
    Version::V2,
    u64::MAX,
  );
  let _ = run(&mut command);
  command.input(&oversized).expect("input");
  let refused = ready(command.step(ClientGone::never())).expect_err("must refuse past shard room");
  assert_eq!(refused.exit_status, GIT_DIE_STATUS);
  assert!(
    holds(&refused.stderr, b"more room"),
    "stderr: {}",
    String::from_utf8_lossy(&refused.stderr)
  );

  // Incomplete single pkt-line (`0xfff0 == pktline::MAX_LEN`) longer than `TIGHT_SHARD_ROOM` is
  // refused by `IncomingRequest::finish_partial` (proven non-vacuous via `pktline::read == Ok(None)`).
  let mut incomplete_cmd = UploadCommand::new(
    Lends::with_room(TIGHT_SHARD_ROOM),
    (HELD, reader()),
    Version::V2,
    u64::MAX,
  );
  let _ = run(&mut incomplete_cmd);
  let mut oversized_partial = b"fff0".to_vec();
  oversized_partial.resize(usize::try_from(TIGHT_SHARD_ROOM).unwrap() + 1, b'x');
  assert_eq!(pktline::read(&oversized_partial, 0), Ok(None));
  incomplete_cmd.input(&oversized_partial).expect("input");
  let refused_partial =
    ready(incomplete_cmd.step(ClientGone::never())).expect_err("must refuse oversized partial");
  assert_eq!(refused_partial.exit_status, GIT_DIE_STATUS);
  assert!(
    holds(&refused_partial.stderr, b"more room"),
    "stderr: {}",
    String::from_utf8_lossy(&refused_partial.stderr)
  );
}

/// Feeds `payload` in [`SSH_CHUNK`] slices to `command`, returning the first refusal if any.
fn feed_until_refused(command: &mut UploadCommand<Lends>, payload: &[u8]) -> Option<Refused> {
  for chunk in payload.chunks(SSH_CHUNK) {
    command.input(chunk).expect("channel input");
    if let Err(refused) = ready(command.step(ClientGone::never())) {
      return Some(refused);
    }
  }
  None
}

/// A-948: Do start two concurrent SSH `UploadCommand` sessions sharing a single 1 MiB
/// `SharedBudget`, feed a prefix into each so both snapshot generous per-request limits (>600 KiB),
/// then stream ~600 KiB of wants into each. Expect: the first fills cleanly within 1 MiB, the
/// second is refused with `GIT_DIE_STATUS` before combined buffers exceed 1 MiB (releasing its
/// partial charge immediately), dropping the first restores 100% of the shared budget, and a third
/// session completes and releases its charge before drop.
#[test]
fn a948_ssh_upload_pack_charges_concurrent_requests_against_shared_shard_budget() {
  let full_fetch = v2_fetch_with_wants(CONCURRENT_WANTS);
  let without_flush = &full_fetch[..full_fetch.len() - FLUSH.len()];
  let held_len = u64::try_from(without_flush.len()).expect("len fits u64");
  assert!(held_len < ROOM && held_len * 2 > ROOM);

  let lender = Lends::with_room(ROOM);
  let mut first = UploadCommand::new(lender, (HELD, reader()), Version::V2, u64::MAX);
  let mut second = UploadCommand::new(lender, (HELD, reader()), Version::V2, u64::MAX);
  let _ = run(&mut first);
  let _ = run(&mut second);

  // Start both requests before either fills so both snapshot `limit > held_len`.
  let prefix = &without_flush[..LS_REFS_FIRST_PACKET.len()];
  first.input(prefix).expect("first prefix");
  let _ = run(&mut first);
  let after_first_prefix = lender.budget.remaining();
  second.input(prefix).expect("second prefix");
  let _ = run(&mut second);
  let second_prefix_charge = after_first_prefix - lender.budget.remaining();

  let rest = &without_flush[prefix.len()..];
  assert_eq!(feed_until_refused(&mut first, rest), None);
  let after_first = lender.budget.remaining();
  assert!(
    after_first <= ROOM - held_len,
    "capacity-accurate charge must cover at least held_len ({held_len}), left {after_first}"
  );

  let refused = feed_until_refused(&mut second, rest).expect("second must refuse past 1 MiB");
  assert_eq!(refused.exit_status, GIT_DIE_STATUS);
  assert!(holds(&refused.stderr, b"more room"));
  assert_eq!(
    lender.budget.remaining(),
    after_first + second_prefix_charge,
    "refused second session must release 100% of its partial charge immediately"
  );
  drop(second);
  drop(first);
  assert_eq!(
    lender.budget.remaining(),
    ROOM,
    "dropping first session must release 100% of its buffered charge"
  );
  assert_ssh_upload_pack_releases_budget_on_answer(lender, &v2_fetch_with_wants(LARGE_WANTS));
}

/// Runs a fresh SSH `UploadCommand` with `full_fetch`, asserts it exits with [`GIT_DIE_STATUS`],
/// and checks `lender` releases all [`ROOM`] bytes as soon as the answer completes (before drop).
fn assert_ssh_upload_pack_releases_budget_on_answer(lender: Lends, full_fetch: &[u8]) {
  let mut third = UploadCommand::new(lender, (HELD, reader()), Version::V2, u64::MAX);
  let _ = run(&mut third);
  let (_, _, next) = feed_within_window(&mut third, full_fetch);
  assert_eq!(next, Next::Exited(GIT_DIE_STATUS));
  assert_eq!(
    lender.budget.remaining(),
    ROOM,
    "completed answer must release request charge before Drop"
  );
  drop(third);
  assert_eq!(lender.budget.remaining(), ROOM);
}

/// A-948: Do exhaust the shared shard budget to `0` after the SSH v2 advertisement and send a
/// session-ending `0000` flush (both whole and split `00` + `00`), plus a non-flush `ls-refs`
/// request on a sibling session. Expect: both whole and split `0000` flush packets exit `0`
/// cleanly without charging the budget, while `ls-refs` at `room == 0` is refused with
/// `GIT_DIE_STATUS`.
#[test]
fn a948_ssh_upload_pack_allows_clean_flush_exit_at_zero_shard_room() {
  let lender = Lends::with_room(ROOM);
  let mut whole = UploadCommand::new(lender, (HELD, reader()), Version::V2, u64::MAX);
  let mut split = UploadCommand::new(lender, (HELD, reader()), Version::V2, u64::MAX);
  let mut non_flush = UploadCommand::new(lender, (HELD, reader()), Version::V2, u64::MAX);
  let _ = run(&mut whole);
  let _ = run(&mut split);
  let _ = run(&mut non_flush);

  lender.budget.charge(ROOM).expect("drain shard room to 0");
  assert_eq!(lender.budget.remaining(), 0);

  whole.input(FLUSH).expect("flush");
  assert_eq!(run(&mut whole), (Vec::new(), FLUSH.len(), Next::Exited(0)));

  split.input(b"00").expect("first half of flush");
  assert_eq!(run(&mut split), (Vec::new(), 0, Next::Input));
  split.input(b"00").expect("second half of flush");
  assert_eq!(run(&mut split), (Vec::new(), FLUSH.len(), Next::Exited(0)));

  non_flush.input(LS_REFS).expect("ls-refs at zero room");
  let refused =
    ready(non_flush.step(ClientGone::never())).expect_err("non-flush must refuse at room == 0");
  assert_eq!(refused.exit_status, GIT_DIE_STATUS);
  assert!(holds(&refused.stderr, b"more room"));
}

/// Shape: single-shard loopback daemon count for the live SSH partial-clone E2E test.
const LIVE_SSH_SHARDS: u16 = 1;
/// Shape: repository name served by the live SSH partial-clone E2E daemon.
const LIVE_SSH_REPO: &str = "r.git";
/// Shape: repository owner uid for the live SSH partial-clone E2E test.
const LIVE_SSH_OWNER: u32 = 1;
/// Shape: SSH user name presented by git's client.
const LIVE_SSH_USER: &[u8] = b"git";
/// Shape: client channel id in RFC 4254 `SSH_MSG_CHANNEL_OPEN`.
const LIVE_SSH_CHANNEL: u32 = 7;
/// Shape: client receive window (`16 MiB`) for reading the 6,000-blob packfile reply.
const LIVE_SSH_CLIENT_WINDOW: u32 = 16 << 20;
/// Shape: client maximum packet size (`32 KiB`, matching OpenSSH).
const LIVE_SSH_CLIENT_PACKET: u32 = 1 << 15;
/// Shape: header overhead margin reserved below `remote_max_packet` when framing channel data.
const SSH_DATA_MARGIN: usize = 16;
/// Shape: Ed25519 user key seed enrolled for the live SSH E2E test (RFC 8032 §7.1 test 2).
const LIVE_SSH_USER_SEED: [u8; 32] = [
  0x4c, 0xcd, 0x08, 0x9b, 0x28, 0xff, 0x96, 0xda, 0x9d, 0xb6, 0xc3, 0x46, 0xec, 0x11, 0x4e, 0x0f,
  0x5b, 0x8a, 0x31, 0x9f, 0x35, 0xab, 0xa6, 0x24, 0xda, 0x8c, 0xf6, 0xed, 0x4f, 0xb8, 0xa6, 0xfb,
];

/// Stops a [`crate::test_store::StoredDaemon`] on drop so assertion failures never leak a daemon.
struct LiveSshDaemon(Option<crate::test_store::StoredDaemon>);

impl Drop for LiveSshDaemon {
  fn drop(&mut self) {
    if let Some(daemon) = self.0.take() {
      daemon.stop();
    }
  }
}

/// Encodes the `ssh-ed25519` public key blob of `seed` (RFC 8709 §4).
fn live_ssh_key_blob(seed: &[u8; 32]) -> Vec<u8> {
  use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair};
  let key = Ed25519KeyPair::from_seed_unchecked(seed).expect("ed25519 key");
  let mut blob = Vec::new();
  super::super::ssh_client::put_string(&mut blob, b"ssh-ed25519");
  super::super::ssh_client::put_string(&mut blob, key.public_key().as_ref());
  blob
}

/// Starts a single-shard loopback SSH daemon with `r.git` and [`LIVE_SSH_USER_SEED`] enrolled.
fn start_live_ssh_daemon() -> (LiveSshDaemon, u16) {
  use slates_ipc::protocol::{
    CredentialMaterial, ObjectFormat as WireFormat, Principal as WirePrincipal, ReplyBody,
    RequestBody, VcsTool as WireTool,
  };
  use slates_rt::tcp::{Ipv4Addr, SocketAddrV4};
  static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
  let profile = crate::daemon::test_profile();
  let instance = format!(
    "vcs-ssh-a948-{}-{}",
    std::process::id(),
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
  );
  let mut config = crate::DaemonConfig::derive(&profile, &instance, Some(LIVE_SSH_SHARDS));
  config.vcs_ssh = Some(crate::config::VcsSshConfig {
    address: SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
    identity: None,
  });
  let daemon = crate::test_store::StoredDaemon::start(
    "vcs-ssh-a948",
    &profile,
    config,
    crate::daemon::SegmentSource::Create { name: instance },
  )
  .expect("the daemon starts");
  daemon.bootstrap(true).expect("the daemon bootstraps");
  let port = daemon.vcs_ssh().expect("the SSH edge started").port;
  crate::test_store::create_on(
    &daemon,
    0,
    &reader(),
    (LIVE_SSH_REPO, WireTool::Git, WireFormat::Sha1, "main"),
  );
  let material = CredentialMaterial::SshKey {
    blob: live_ssh_key_blob(&LIVE_SSH_USER_SEED),
  };
  let id = crate::credentials::id_of(&material);
  let reply = crate::daemon::observe_at(&daemon, 0, move |state| {
    let proves = WirePrincipal::Uid {
      host: 0,
      uid: LIVE_SSH_OWNER,
    };
    let proof = crate::credentials::enroll_proof(&state.issuer_secret, &proves, &material, None);
    crate::verbs::dispatch(
      state,
      1,
      &reader(),
      RequestBody::EnrollCredential {
        principal: proves,
        material,
        expires_ns: None,
        proof,
      },
    )
  });
  assert_eq!(reply, ReplyBody::CredentialEnrolled { id });
  (LiveSshDaemon(Some(daemon)), port)
}

/// Real RFC 4251–4254 loopback SSH peer strictly obeying the server's channel receive window.
struct LiveSshPeer {
  /// Patient loopback socket stepped while the daemon is alive.
  stream: crate::test_patience::PatientSocket<Box<dyn FnMut() -> Option<u64> + Send>>,
  /// Wire-level SSH client state machine.
  client: super::super::ssh_client::Client,
  /// Index of the next unread message in `client.received`.
  seen: usize,
  /// Server-assigned channel number.
  server_channel: u32,
  /// Remaining bytes the server's receive window permits sending.
  remote_window: u32,
  /// Server's maximum single channel data payload size.
  remote_max_packet: u32,
  /// Non-vacuity counter of `SSH_MSG_CHANNEL_WINDOW_ADJUST` (93) packets received.
  window_adjusts: u32,
  /// Collected stdout bytes.
  out: Vec<u8>,
  /// Collected stderr bytes.
  err: Vec<u8>,
  /// Exit status reported by `exit-status`.
  status: Option<u32>,
  /// Client-side received bytes not yet returned via `WINDOW_ADJUST`.
  unadjusted_client: u32,
}

impl LiveSshPeer {
  /// Connects to loopback SSH on `port` and completes initial key exchange.
  fn connect(daemon: &crate::daemon::Daemon, port: u16) -> Self {
    use super::super::ssh_client::{Client, ClientOptions};
    let tcp = std::net::TcpStream::connect(("127.0.0.1", port)).expect("connect SSH edge");
    let stream = crate::test_patience::PatientSocket::of_daemon(tcp, daemon);
    let client = Client::new(ClientOptions::openssh_like(
      "chacha20-poly1305@openssh.com",
      true,
    ));
    let mut peer = Self {
      stream,
      client,
      seen: 0,
      server_channel: 0,
      remote_window: 0,
      remote_max_packet: 0,
      window_adjusts: 0,
      out: Vec::new(),
      err: Vec::new(),
      status: None,
      unadjusted_client: 0,
    };
    while peer.client.session_id.is_none() || peer.client.server_newkeys == 0 {
      assert!(peer.pump(), "SSH kex ended early");
    }
    peer
  }

  /// Sends one SSH payload and flushes encrypted bytes onto TCP.
  fn send(&mut self, payload: &[u8]) {
    use std::io::Write;
    self.client.send(payload);
    let out = self.client.take_output();
    if !out.is_empty() {
      self.stream.write_all(&out).expect("write SSH bytes");
    }
  }

  /// Flushes any pending output, reads one TCP chunk, and feeds the SSH client.
  fn pump(&mut self) -> bool {
    use std::io::{Read, Write};
    let out = self.client.take_output();
    if !out.is_empty() && self.stream.write_all(&out).is_err() {
      return false;
    }
    let mut chunk = [0u8; 4096];
    match self.stream.read(&mut chunk) {
      Ok(0) | Err(_) => false,
      Ok(count) => {
        self.client.feed(&chunk[..count]);
        true
      }
    }
  }

  /// Waits for the next incoming SSH message whose type byte is in `numbers`.
  fn next_of(&mut self, numbers: &[u8]) -> Vec<u8> {
    loop {
      while let Some(payload) = self.client.received.get(self.seen) {
        self.seen += 1;
        if payload.first().is_some_and(|kind| numbers.contains(kind)) {
          return payload.clone();
        }
      }
      assert!(self.pump(), "SSH peer closed waiting for {numbers:?}");
    }
  }

  /// Authenticates using [`LIVE_SSH_USER_SEED`].
  fn authenticate(&mut self) {
    use super::super::ssh_client::put_string;
    let mut service = vec![5];
    put_string(&mut service, b"ssh-userauth");
    self.send(&service);
    assert_eq!(self.next_of(&[6])[0], 6);
    self.send(&live_ssh_userauth(&LIVE_SSH_USER_SEED, None));
    assert_eq!(self.next_of(&[51, 60])[0], 60);
    let session_id = self.client.session_id.expect("session id");
    self.send(&live_ssh_userauth(&LIVE_SSH_USER_SEED, Some(&session_id)));
    assert_eq!(self.next_of(&[51, 52])[0], 52);
  }

  /// Opens a session channel, optionally sets `GIT_PROTOCOL`, and execs `command`; returns initial remote window.
  fn open_exec(&mut self, git_protocol: Option<&[u8]>, command: &[u8]) -> u32 {
    use super::super::ssh_client::put_string;
    let mut open = vec![90];
    put_string(&mut open, b"session");
    for word in [
      LIVE_SSH_CHANNEL,
      LIVE_SSH_CLIENT_WINDOW,
      LIVE_SSH_CLIENT_PACKET,
    ] {
      open.extend_from_slice(&word.to_be_bytes());
    }
    self.send(&open);
    let conf = self.next_of(&[91, 92]);
    assert_eq!(conf[0], 91, "channel open refused");
    self.server_channel = u32::from_be_bytes(conf[5..9].try_into().expect("channel"));
    self.remote_window = u32::from_be_bytes(conf[9..13].try_into().expect("window"));
    self.remote_max_packet = u32::from_be_bytes(conf[13..17].try_into().expect("packet"));
    let initial_window = self.remote_window;
    if let Some(protocol) = git_protocol {
      let mut env = vec![98];
      env.extend_from_slice(&self.server_channel.to_be_bytes());
      put_string(&mut env, b"env");
      env.push(1);
      put_string(&mut env, b"GIT_PROTOCOL");
      put_string(&mut env, protocol);
      self.send(&env);
      assert_eq!(self.next_of(&[99, 100])[0], 99, "env request refused");
    }
    let mut req = vec![98];
    req.extend_from_slice(&self.server_channel.to_be_bytes());
    put_string(&mut req, b"exec");
    req.push(1);
    put_string(&mut req, command);
    self.send(&req);
    assert_eq!(self.next_of(&[99, 100])[0], 99, "exec request refused");
    initial_window
  }

  /// Processes one queued channel message; returns `true` when the server closes the channel (`97`).
  fn handle_channel_message(&mut self, message: &[u8]) -> bool {
    use super::super::ssh_client::read_string;
    let mut at = 5usize;
    match message.first().copied() {
      Some(93) => {
        let delta = u32::from_be_bytes(message[5..9].try_into().expect("window delta"));
        self.remote_window = self.remote_window.saturating_add(delta);
        self.window_adjusts = self.window_adjusts.saturating_add(1);
        false
      }
      Some(94) => {
        let data = read_string(message, &mut at);
        self.out.extend_from_slice(&data);
        self.credit_client_window(data.len());
        false
      }
      Some(95) => {
        at += 4;
        let data = read_string(message, &mut at);
        self.err.extend_from_slice(&data);
        self.credit_client_window(data.len());
        false
      }
      Some(98) if read_string(message, &mut at) == b"exit-status" => {
        let code = message.get(at + 1..at + 5).expect("exit status");
        self.status = Some(u32::from_be_bytes(code.try_into().expect("four bytes")));
        false
      }
      Some(97) => {
        let mut close = vec![97];
        close.extend_from_slice(&self.server_channel.to_be_bytes());
        self.send(&close);
        true
      }
      _ => false,
    }
  }

  /// Returns client receive window once half of [`LIVE_SSH_CLIENT_WINDOW`] has arrived.
  fn credit_client_window(&mut self, len: usize) {
    self.unadjusted_client = self
      .unadjusted_client
      .saturating_add(u32::try_from(len).expect("len"));
    if self.unadjusted_client >= LIVE_SSH_CLIENT_WINDOW / 2 {
      let mut adjust = vec![93];
      adjust.extend_from_slice(&self.server_channel.to_be_bytes());
      adjust.extend_from_slice(&self.unadjusted_client.to_be_bytes());
      self.send(&adjust);
      self.unadjusted_client = 0;
    }
  }

  /// Drains all already-received SSH messages; returns `true` if `CHANNEL_CLOSE` was seen.
  fn drain_queued(&mut self) -> bool {
    let mut closed = false;
    while let Some(message) = self.client.received.get(self.seen).cloned() {
      self.seen += 1;
      if self.handle_channel_message(&message) {
        closed = true;
      }
    }
    closed
  }

  /// Streams `data` strictly respecting `self.remote_window` and `self.remote_max_packet`.
  fn stream_input(&mut self, data: &[u8]) {
    use super::super::ssh_client::put_string;
    let max_chunk = (self.remote_max_packet as usize)
      .saturating_sub(SSH_DATA_MARGIN)
      .max(1);
    let mut offset = 0usize;
    while offset < data.len() {
      let _ = self.drain_queued();
      while self.remote_window == 0 {
        assert!(
          self.pump(),
          "SSH closed while awaiting WINDOW_ADJUST at offset {offset}/{}",
          data.len()
        );
        let _ = self.drain_queued();
      }
      let take = (self.remote_window as usize)
        .min(max_chunk)
        .min(data.len() - offset);
      let mut msg = vec![94];
      msg.extend_from_slice(&self.server_channel.to_be_bytes());
      put_string(&mut msg, &data[offset..offset + take]);
      self.send(&msg);
      self.remote_window -= u32::try_from(take).expect("chunk fits u32");
      offset += take;
    }
  }

  /// Reads channel replies until `SSH_MSG_CHANNEL_CLOSE` (`97`).
  fn read_to_close(&mut self) {
    if self.drain_queued() {
      return;
    }
    while self.pump() {
      if self.drain_queued() {
        return;
      }
    }
  }
}

/// Builds an RFC 4252 `publickey` auth packet for `seed` (query or signed).
fn live_ssh_userauth(seed: &[u8; 32], session_id: Option<&[u8]>) -> Vec<u8> {
  use super::super::ssh_client::put_string;
  use aws_lc_rs::signature::Ed25519KeyPair;
  let key_blob = live_ssh_key_blob(seed);
  let mut req = vec![50];
  put_string(&mut req, LIVE_SSH_USER);
  put_string(&mut req, b"ssh-connection");
  put_string(&mut req, b"publickey");
  req.push(u8::from(session_id.is_some()));
  put_string(&mut req, b"ssh-ed25519");
  put_string(&mut req, &key_blob);
  if let Some(session_id) = session_id {
    let mut signed = Vec::new();
    put_string(&mut signed, session_id);
    signed.extend_from_slice(&req);
    let key = Ed25519KeyPair::from_seed_unchecked(seed).expect("ed25519 key");
    let sig = key.sign(&signed);
    let mut sig_blob = Vec::new();
    put_string(&mut sig_blob, b"ssh-ed25519");
    put_string(&mut sig_blob, sig.as_ref());
    put_string(&mut req, &sig_blob);
  }
  req
}

/// Builds a `git-receive-pack` push containing `count` distinct blobs and returns `(push_bytes, blob_ids)`.
fn build_large_blob_push(count: usize) -> (Vec<u8>, Vec<slates_git::object_name::ObjectId>) {
  use crate::vcs_http::daemon_edge_tests::{git_name, stored_pack};
  use slates_git::object_name::Kind;
  let blobs: Vec<Vec<u8>> = (0..count)
    .map(|index| format!("blob {index:04}\n").into_bytes())
    .collect();
  let mut blob_ids = Vec::with_capacity(count);
  let mut tree = Vec::with_capacity(count.saturating_mul(38));
  for (index, body) in blobs.iter().enumerate() {
    let id = git_name(Kind::Blob, body);
    blob_ids.push(id);
    tree.extend_from_slice(format!("100644 f{index:04}.txt\0").as_bytes());
    tree.extend_from_slice(id.as_bytes());
  }
  let tree_id = git_name(Kind::Tree, &tree);
  let commit = format!(
    "tree {tree_id}\nauthor Test <t@example.com> 1700000000 +0000\n\
     committer Test <t@example.com> 1700000000 +0000\n\nseed\n"
  )
  .into_bytes();
  let commit_id = git_name(Kind::Commit, &commit);
  let mut objects: Vec<(Kind, &[u8])> = Vec::with_capacity(count + 2);
  objects.push((Kind::Commit, commit.as_slice()));
  objects.push((Kind::Tree, tree.as_slice()));
  for body in &blobs {
    objects.push((Kind::Blob, body.as_slice()));
  }
  let pack = stored_pack(&objects);
  let mut request = Vec::new();
  let cmd = format!(
    "{} {commit_id} refs/heads/main\0 report-status",
    "0".repeat(40)
  );
  pktline::write(Packet::Data(cmd.as_bytes()), &mut request).expect("cmd");
  pktline::write(Packet::Flush, &mut request).expect("flush");
  request.extend_from_slice(&pack);
  (request, blob_ids)
}

/// Builds a Git protocol-v2 promisor `command=fetch` requesting every object in `ids`.
fn v2_promisor_fetch_for(ids: &[slates_git::object_name::ObjectId]) -> Vec<u8> {
  let mut request = Vec::with_capacity(ids.len().saturating_mul(52));
  pktline::write(Packet::Data(b"command=fetch\n"), &mut request).expect("command");
  pktline::write(Packet::Delim, &mut request).expect("delim");
  for id in ids {
    let line = format!("want {id}\n");
    pktline::write(Packet::Data(line.as_bytes()), &mut request).expect("want");
  }
  pktline::write(Packet::Data(b"filter blob:none\n"), &mut request).expect("filter");
  pktline::write(Packet::Data(b"no-progress\n"), &mut request).expect("no-progress");
  pktline::write(Packet::Data(b"done\n"), &mut request).expect("done");
  pktline::write(Packet::Flush, &mut request).expect("flush");
  request
}

/// A-948: Do start a live loopback SSH daemon, push a 6,000-blob commit via `git-receive-pack`,
/// then open a real protocol-v2 `git-upload-pack` SSH session and stream the 6,000-want (~300 KiB)
/// promisor `command=fetch` strictly obeying the server's real `SSH_MSG_CHANNEL_WINDOW_ADJUST`.
/// Expect: fetch length exceeds initial remote window, server emits >= 1 `WINDOW_ADJUST` mid-request,
/// exit status is 0, and the returned packfile contains all 6,000 requested blobs.
#[test]
fn a948_live_ssh_daemon_promisor_fetch_streams_past_channel_window() {
  use crate::vcs_http::daemon_edge_tests::{fetched_pack, ids_in, packets_from};
  let (daemon, port) = start_live_ssh_daemon();
  let daemon_ref = daemon.0.as_ref().expect("running daemon");
  let (push_request, blob_ids) = build_large_blob_push(LARGE_WANTS);

  let mut push = LiveSshPeer::connect(daemon_ref, port);
  push.authenticate();
  let _ = push.open_exec(None, b"git-receive-pack '/r.git'");
  push.stream_input(&push_request);
  push.read_to_close();
  assert_eq!(
    push.status,
    Some(0),
    "SSH push failed: {}",
    String::from_utf8_lossy(&push.err)
  );

  let fetch_request = v2_promisor_fetch_for(&blob_ids);
  let mut fetch = LiveSshPeer::connect(daemon_ref, port);
  fetch.authenticate();
  let initial_window = fetch.open_exec(Some(b"version=2"), b"git-upload-pack '/r.git'");
  assert!(
    fetch_request.len() > usize::try_from(initial_window).expect("window fits usize"),
    "non-vacuity: fetch {} B must exceed daemon SSH channel window {} B",
    fetch_request.len(),
    initial_window
  );
  fetch.stream_input(&fetch_request);
  fetch.stream_input(FLUSH);
  fetch.read_to_close();
  assert!(
    fetch.window_adjusts > 0,
    "non-vacuity: server must emit SSH_MSG_CHANNEL_WINDOW_ADJUST mid-request"
  );
  assert_eq!(
    fetch.status,
    Some(0),
    "SSH promisor fetch failed: {}",
    String::from_utf8_lossy(&fetch.err)
  );
  let (_, advertised_end) = packets_from(&fetch.out, 0);
  let answer = fetch.out.get(advertised_end..).unwrap_or_default();
  assert_eq!(ids_in(&fetched_pack(answer)).len(), LARGE_WANTS);
}

/// Lender mirroring real `ShardStores::hold` (`Repository::fork` refuses when `admittable == 0`)
/// and counting `room()`/`encode()`/`hold()` calls so standalone `0000` flushes prove zero shard
/// room query, fork, or encode work (A-948).
#[derive(Clone, Copy)]
struct ForkBudgetLender {
  inner: Lends,
  room_calls: &'static std::sync::atomic::AtomicU64,
  encode_calls: &'static std::sync::atomic::AtomicU64,
  hold_calls: &'static std::sync::atomic::AtomicU64,
  available: &'static std::sync::atomic::AtomicBool,
}

impl ForkBudgetLender {
  fn new(room: u64) -> Self {
    Self {
      inner: Lends::with_room(room),
      room_calls: Box::leak(Box::new(std::sync::atomic::AtomicU64::new(0))),
      encode_calls: Box::leak(Box::new(std::sync::atomic::AtomicU64::new(0))),
      hold_calls: Box::leak(Box::new(std::sync::atomic::AtomicU64::new(0))),
      available: Box::leak(Box::new(std::sync::atomic::AtomicBool::new(true))),
    }
  }
}

impl StoreLender for ForkBudgetLender {
  type Packs = NoPacks;
  type Hold = (RepositoryId, Principal);

  fn holds(&self, id: RepositoryId) -> bool {
    self.available.load(std::sync::atomic::Ordering::Relaxed) && self.inner.holds(id)
  }

  fn room(&mut self, repository: RepositoryId) -> Option<u64> {
    self
      .room_calls
      .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    self
      .available
      .load(std::sync::atomic::Ordering::Relaxed)
      .then(|| self.inner.budget.remaining())
      .filter(|_| self.inner.holds(repository))
  }

  fn charge_request(&mut self, bytes: u64) -> Result<(), RequestChargeRefused> {
    self.inner.charge_request(bytes)
  }

  fn release_request(&mut self, bytes: u64) {
    self.inner.release_request(bytes);
  }

  fn hold(&mut self, id: RepositoryId, reader: &Principal) -> Option<Self::Hold> {
    self
      .hold_calls
      .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    // Mirrors `ShardStores::hold_in` -> `Repository::fork()`: refuses when `admittable == 0`.
    if self.inner.budget.remaining() == 0 {
      return None;
    }
    self.inner.hold(id, reader)
  }

  fn lend_held<R>(
    &mut self,
    hold: &Self::Hold,
    step: impl FnOnce(&Served<'_>, &mut NoPacks) -> R,
  ) -> Option<R> {
    self.inner.lend_held(hold, step)
  }

  fn lend<R>(
    &mut self,
    asked: (RepositoryId, &Principal),
    step: impl FnOnce(&Served<'_>, &mut NoPacks) -> R,
  ) -> Option<R> {
    self.inner.lend(asked, step)
  }

  fn lend_objects<R>(
    &mut self,
    id: RepositoryId,
    step: impl FnOnce(&Served<'_>, &mut NoPacks) -> R,
  ) -> Option<R> {
    self.inner.lend_objects(id, step)
  }

  async fn encode(&mut self, _id: RepositoryId) {
    self
      .encode_calls
      .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
  }
}

/// Steps a generic `UploadCommand<L>` until it waits or exits, returning `(stdout, consumed, next)`.
fn run_with<L: StoreLender>(command: &mut UploadCommand<L>) -> (Vec<u8>, usize, Next) {
  let mut written = Vec::new();
  let mut consumed = 0;
  loop {
    let Stepped {
      consumed: took,
      next,
    } = ready(command.step(ClientGone::never())).expect("the command ran");
    consumed += took;
    let (_, stdout) = command.output();
    let len = stdout.len();
    written.extend_from_slice(stdout);
    command.sent(0, len);
    if !matches!(next, Next::More) {
      return (written, consumed, next);
    }
  }
}

/// Asserts that `non_flush` queries `room()` and dies at zero budget while `gone` refuses `unheld`
/// on standalone `0000` without calling `room()`.
fn assert_non_flush_and_gone_after_standalone_flush(
  lender: ForkBudgetLender,
  room_after_adv: u64,
  non_flush: &mut UploadCommand<ForkBudgetLender>,
  gone: &mut UploadCommand<ForkBudgetLender>,
) {
  use std::sync::atomic::Ordering::Relaxed;
  non_flush.input(LS_REFS).expect("ls-refs at zero room");
  let refused =
    ready(non_flush.step(ClientGone::never())).expect_err("ls-refs refuses at zero room");
  assert_eq!(refused.exit_status, GIT_DIE_STATUS);
  assert_eq!(lender.room_calls.load(Relaxed) - room_after_adv, 1);

  lender.available.store(false, Relaxed);
  gone.input(FLUSH).expect("flush on gone repo");
  let unheld = ready(gone.step(ClientGone::never())).expect_err("gone repo refuses unheld");
  assert_eq!(unheld.exit_status, GIT_DIE_STATUS);
  assert!(holds(&unheld.stderr, b"not served yet"));
  assert_eq!(lender.room_calls.load(Relaxed) - room_after_adv, 1);
}

/// A-948: Do exhaust a fork-budget-enforcing lender (`hold()` returns `None` when `budget == 0`,
/// mirroring real `ShardStores` / `Repository::fork`) to `0` after the v2 advertisement, then send
/// standalone `0000` flushes (whole and split `00` + `00`) plus `ls-refs`, and finally drop the
/// repository before sending `0000`. Expect: whole and split `0000` both exit `0` with empty
/// stdout/stderr and zero `room()` / `encode()` / `hold()` calls; `ls-refs` queries `room()` and
/// fails cleanly with `GIT_DIE_STATUS`; and a gone repository fails `unheld()` even on `0000`
/// without calling `room()`.
#[test]
fn a948_ssh_standalone_flush_exits_zero_at_zero_budget_without_forking_or_encoding() {
  use std::sync::atomic::Ordering::Relaxed;
  let lender = ForkBudgetLender::new(ROOM);
  let mut whole = UploadCommand::new(lender, (HELD, reader()), Version::V2, u64::MAX);
  let mut split = UploadCommand::new(lender, (HELD, reader()), Version::V2, u64::MAX);
  let mut non_flush = UploadCommand::new(lender, (HELD, reader()), Version::V2, u64::MAX);
  let mut gone = UploadCommand::new(lender, (HELD, reader()), Version::V2, u64::MAX);
  for cmd in [&mut whole, &mut split, &mut non_flush, &mut gone] {
    let _ = run_with(cmd);
  }
  let room_after_adv = lender.room_calls.load(Relaxed);

  lender.inner.budget.charge(ROOM).expect("drain to 0");
  assert_eq!(lender.inner.budget.remaining(), 0);

  whole.input(FLUSH).expect("whole flush");
  assert_eq!(
    run_with(&mut whole),
    (Vec::new(), FLUSH.len(), Next::Exited(0))
  );

  split.input(b"00").expect("flush half 1");
  assert_eq!(run_with(&mut split), (Vec::new(), 0, Next::Input));
  split.input(b"00").expect("flush half 2");
  assert_eq!(
    run_with(&mut split),
    (Vec::new(), FLUSH.len(), Next::Exited(0))
  );

  assert_eq!(
    (
      lender.room_calls.load(Relaxed) - room_after_adv,
      lender.encode_calls.load(Relaxed),
      lender.hold_calls.load(Relaxed),
    ),
    (0, 0, 0),
    "standalone 0000 flush must never call room(), encode(), or hold()/fork()"
  );

  assert_non_flush_and_gone_after_standalone_flush(
    lender,
    room_after_adv,
    &mut non_flush,
    &mut gone,
  );
}

/// Builds a ~10 KiB `ls-refs` request whose answer needs <1 KiB of `Admission` so a small
/// shard room growth (< `charged_request`) suffices to wake a held answer (A-948).
fn large_ls_refs_request() -> Vec<u8> {
  let mut body = Vec::new();
  pktline::write(Packet::Data(b"command=ls-refs\n"), &mut body).expect("cmd");
  pktline::write(Packet::Delim, &mut body).expect("delim");
  let prefix = format!("ref-prefix {}\n", "a".repeat(1000));
  for _ in 0..10 {
    pktline::write(Packet::Data(prefix.as_bytes()), &mut body).expect("prefix");
  }
  pktline::write(Packet::Flush, &mut body).expect("flush");
  body
}

/// A-948: Do stream a ~10 KiB `ls-refs` SSH protocol-v2 request whose initial shard room leaves
/// only 16 B after request buffering so the answer is held for room, then release 4 KiB
/// (< charged_request, so post-charge `room < initial_room`) and step non-blockingly. Expect:
/// `wait_for_room` wakes immediately on the small growth (proving `admitted` tracks post-charge
/// `answer_room`) and returns the full budget when the answer ends.
#[test]
fn a948_ssh_held_answer_wakes_on_small_shard_room_growth() {
  let req = large_ls_refs_request();
  let req_len = u64::try_from(req.len()).expect("req fits u64");
  let initial_room = req_len + 16;
  let small_growth = 4u64 << 10;
  assert!(
    small_growth < req_len && 16 + small_growth < initial_room,
    "non-vacuity: growth {small_growth} must stay strictly below pre-charge room {initial_room}"
  );
  let lender = Lends::with_room(initial_room);
  let mut command = UploadCommand::new(lender, (HELD, reader()), Version::V2, u64::MAX);
  let _ = run(&mut command);

  command.input(&req).expect("feed ls-refs");
  let first_step = ready(command.step(ClientGone::never())).expect("scan and hold answer");
  assert_eq!(
    (first_step.consumed, first_step.next),
    (req.len(), Next::More)
  );
  assert_eq!(lender.budget.remaining(), 16);

  // Release strictly less than `charged_request`: post-charge room (16 + 4 KiB) stays below
  // `initial_room`, yet must still wake `wait_for_room` on the very next poll (no sleep).
  lender.budget.release(small_growth);
  let (out, _, next) = run(&mut command);
  assert_eq!(out, b"0000");
  assert_eq!(next, Next::Input);
  assert_eq!(lender.budget.remaining(), initial_room + small_growth);
}
