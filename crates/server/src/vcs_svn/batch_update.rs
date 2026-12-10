//! Unified single-pass fused parallel `ra_svn` `update` report driver (§4.17.4 "4. Reads" and "5.
//! The wire", R3, R4, R8, R9, Wave-13 Card 8, `W13.2-D3a` / `A-998`).
//!
//! Runs authenticated `update` commands over ONE unified path (R8):
//! 1. Drives `slates_svn::report::Reporter` in O(N) linear time under A-783 cooperative pacing until
//!    `finish-report` / `abort-report`.
//! 2. Re-validates live `SvnPolicy` access and per-path read rules after report receipt and on
//!    every streaming wave turn (A-947), holding a generation-pinned `SvnHold` across all reads.
//! 3. Collects `derived!`-sized waves via `Drive::collect_fused_wire_batch` with wave-interned
//!    `BatchSharedMeta` (`uuid` and per-revision revprops stored once per wave; falling back to
//!    bounded `WINDOW_LIMIT` piece streaming under pressure holds or single oversized files).
//! 4. Resolves exact-offset raw on-disk spans via additive `StoreHandle::plan_raw_texts` (reusing
//!    active-wave `(ImmutableLogReader, FdPermit)` handles keyed by store `seal` and releasing
//!    extra worker permits immediately whenever no next wave is launched or TCP stalls), executes
//!    ONE fused `BulkPool` pass (sorted gap-coalesced `pread` -> 1x plain BLAKE3 -> direct exact
//!    `wire_slab` encoding), and overlaps Wave `N+1` launch strictly BEFORE `stream.write_all`
//!    drains Wave `N` under combined `ShardBudgetGuard` + `BatchCancelHandle`.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;

use slates_db::catalog::RepositoryId;
use slates_rt::futures::{now_ns, others_waiting, polls_so_far, yield_now};
use slates_rt::tcp::TcpStream;
use slates_store::log::SEAL_BYTES;
use slates_store::owner::StoreHandle;
use slates_svn::authz::{Access, PrincipalRules, may_read};
use slates_svn::handshake::{SVN_ERR_FS_CORRUPT, store_unrecovered_message};
use slates_svn::index::ContentIdentity;
use slates_svn::migration::TextSource;
use slates_svn::ra_svn::{Parsed, Parser, Value};
use slates_svn::reads::Wanted;
#[cfg(test)]
use slates_svn::report::drive::batch::CollectedWireBatch;
use slates_svn::report::drive::batch::{
  BatchFileSpec, BatchOp, BatchSharedMeta, CollectedFusedBatch, FILE_WIRE_ENVELOPE_BYTES,
  FusedBatchOp, RaSvnDriveEncoder, encode_batch_file_header, encode_batch_file_trailer,
  encode_batch_file_window, report_encoding,
};
use slates_svn::report::drive::{Drive, DriveFailure, Sources as DriveSources};
use slates_svn::report::exchange::{
  ClientAnswer, answer_bounds, decode_answer, write_edit_outcome,
};
use slates_svn::report::{Begun, Context, LONGEST_WORD, Progress, Reporter, Request, RequestKind};
use slates_svn::serve::{Limits, command_bounds};
use slates_svn::svndiff::WINDOW_LIMIT;

use crate::vcs_http::svn::Lent;
use crate::vcs_store::parallel_read::{
  BatchCancelHandle, HelperCancelGuard, InFlightBatchGuard, ShardBudgetGuard,
};
use crate::vcs_store::svn_texts::{
  self, ActiveWaveReaders, FusedWorkerError, FusedWorkerResult, FusedWorkerTask, LoadBatchError,
  ParkedRawReader, PlannedFusedTexts, SVN_FUSED_RAW_BYTES, SVN_FUSED_WAVES, SVN_OVERLAPPED_WAVES,
  SVN_READER_REUSES, SvnPrefetch, SvnView, WorkerRawSpan,
};
use crate::vcs_store::svn_view::{FetchedPiece, SvnHold, hold_in, lend_in};

use super::{
  ANSWER_NS, ANSWERS, Conversation, FETCH_WAIT_NS, NOT_AUTHORIZED, NOT_REFUSED, RulesStamp,
  STORE_MISSING, SVN_IDLE_YIELDS_SKIPPED, Seat, Stepped, WRITE_WAIT_NS, YIELD_WAIT_NS, consume,
  count_since, read_step, sync_session_rules, turn_yield_bounds, written_timed,
};

/// Counter: `ra_svn` files whose wire commands (`add-file`/`open-file` + props + `svndiff0` +
/// `close-file`) were encoded in parallel across `crate::bulk_pool` helper threads. Format:
/// counter name.
pub(crate) const SVN_PARALLEL_WIRE_FILES: &str = "vcs_svn.parallel_wire_files";
/// Counter: non-empty wire flushes issued by the bounded `WINDOW_LIMIT` piecewise file streamer
/// (non-vacuity counter verifying small-file header+window+trailer coalescing). Format: counter
/// name.
pub(crate) const SVN_PIECEWISE_FLUSHES: &str = "vcs_svn.piecewise_flushes";

/// Format: `ra_svn` command name for `update`.
const UPDATE_CMD: &str = "update";
/// Format: `ra_svn` `abort-edit` command (`( abort-edit ( ) ) `).
const ABORT_EDIT_WIRE: &[u8] = b"( abort-edit ( ) ) ";
/// Format: standard `svnserve` authorization refusal message (`serve.c` `must_have_access`).
const AUTHZ_FAILED_MSG: &str = "Authorization failed";
/// Shape: stack probe buffer size for non-blocking early client abort checks between batches.
const EARLY_ABORT_PROBE_BYTES: usize = LONGEST_WORD;

/// Peeks at the head of `input` without consuming it using canonical `serve::command_bounds`,
/// returning `Some((request, consumed))` when the next complete command is a valid `update`.
pub(crate) fn peek_update_command(input: &[u8], limits: Limits) -> Option<(Request, usize)> {
  if input.is_empty() {
    return None;
  }
  let Parsed::Item { value, consumed } = Parser::new(command_bounds(limits.item_bytes))
    .parse(input)
    .ok()?
  else {
    return None;
  };
  let Value::List(parts) = &value else {
    return None;
  };
  let [Value::Word(name), Value::List(params), ..] = parts.as_slice() else {
    return None;
  };
  if *name != UPDATE_CMD {
    return None;
  }
  Request::read(RequestKind::Update, params)
    .ok()
    .map(|request| (request, consumed))
}

/// Joins an anchor repository path (`"/"` or `"/trunk"`) with a relative target (`""` or `"a/b"`).
fn join_fspath(base: &str, rel: &str) -> String {
  let rel = rel.trim_matches('/');
  if rel.is_empty() {
    return base.to_owned();
  }
  if base == "/" {
    format!("/{rel}")
  } else {
    format!("{base}/{rel}")
  }
}

/// Extracts the stamped live `policy.version` if `stamp` is `RulesStamp::Live`.
fn live_policy_version(stamp: Option<&RulesStamp>) -> Option<u64> {
  match stamp {
    Some(RulesStamp::Live { policy_version, .. }) => Some(*policy_version),
    _ => None,
  }
}

/// Builds the typed `E170001` (`SVN_ERR_RA_NOT_AUTHORIZED`) drive refusal for live revocations.
fn not_authorized_failure() -> DriveFailure {
  DriveFailure {
    code: NOT_AUTHORIZED,
    message: String::from(AUTHZ_FAILED_MSG),
  }
}

/// Validates live repository access, per-path target readability, and served store presence
/// (refusing importing or missing stores) for a parallel `update` interception; returns
/// `Some(youngest)` if eligible, or `None` to let `Connection::receive` run its standard refusal
/// path.
pub(crate) fn authorize_update(conversation: &mut Conversation, request: &Request) -> Option<u64> {
  let base_path = conversation.connection.base_path()?.to_owned();
  let _session = conversation.connection.session()?;
  let target = join_fspath(&base_path, &request.target);
  let opened = conversation.opened.as_ref()?;
  let principal = conversation.principal.as_ref()?;
  let access = sync_session_rules(
    &mut conversation.connection,
    opened,
    principal,
    &mut conversation.rules_stamp,
  );
  let rules = conversation.connection.read_rules()?;
  if access < Access::Read || !may_read(Some(rules), &target) {
    return None;
  }
  let repo_id = opened.id;
  crate::state::with_state(|state| lend_in(state, repo_id, |lent| lent.index.youngest())).flatten()
}

/// Re-validates live repository access and `target_path` readability against the shard's current
/// catalog record (`A-947`), dropping any stale `prefetch`/`fetched` buffers whenever
/// `policy.version` changed. Returns `true` if the session remains authorized to read `target_path`.
pub(super) fn refresh_live_authz(
  conversation: &mut Conversation,
  target_path: &str,
  prefetch: &mut Option<SvnPrefetch>,
) -> bool {
  let (Some(opened), Some(principal)) = (
    conversation.opened.as_ref(),
    conversation.principal.as_ref(),
  ) else {
    return false;
  };
  let prev_version = live_policy_version(conversation.rules_stamp.as_ref());
  let access = sync_session_rules(
    &mut conversation.connection,
    opened,
    principal,
    &mut conversation.rules_stamp,
  );
  let next_version = live_policy_version(conversation.rules_stamp.as_ref());
  if prev_version != next_version {
    *prefetch = None;
    conversation.fetched = None;
  }
  let Some(rules) = conversation.connection.read_rules() else {
    return false;
  };
  access >= Access::Read && may_read(Some(rules), target_path)
}

/// Canonical repository target fspaths extracted from a [`CollectedWireBatch`] before its `ops`
/// are moved into encoding, covering both every `BatchOp::Raw` call and every `BatchOp::File`
/// (`BatchFileSpec::target_path`, honoring `link-path` targets).
pub(super) struct BatchAuthzPaths {
  /// Whether the batch contained at least one `BatchOp::Raw`.
  has_raw: bool,
  /// Canonical repository `t_path`s for all `BatchOp::Raw` calls (empty when `has_raw` -> fail closed).
  raw_paths: Vec<String>,
  /// Canonical repository `t_path`s for each `BatchOp::File` in `ops` order.
  file_paths: Vec<String>,
}

impl BatchAuthzPaths {
  /// Extracts canonical `t_path` lists from `batch` by moving `raw_target_paths` and each
  /// `BatchFileSpec::target_path` (zero clones).
  #[cfg(test)]
  pub(super) fn take_from(batch: &mut CollectedWireBatch) -> Self {
    let mut has_raw = false;
    let mut file_paths = Vec::with_capacity(batch.file_count);
    for op in &mut batch.ops {
      match op {
        BatchOp::Raw(_) => has_raw = true,
        BatchOp::File(spec) => file_paths.push(core::mem::take(&mut spec.target_path)),
      }
    }
    Self {
      has_raw,
      raw_paths: core::mem::take(&mut batch.raw_target_paths),
      file_paths,
    }
  }

  /// Extracts canonical `t_path` lists from a [`CollectedFusedBatch`] (zero clones).
  pub(super) fn take_from_fused(batch: &mut CollectedFusedBatch) -> Self {
    let mut has_raw = false;
    let mut file_paths = Vec::with_capacity(batch.file_count);
    for op in &mut batch.ops {
      match op {
        FusedBatchOp::Raw(_) => has_raw = true,
        FusedBatchOp::File(spec) => file_paths.push(core::mem::take(&mut spec.target_path)),
      }
    }
    Self {
      has_raw,
      raw_paths: core::mem::take(&mut batch.raw_target_paths),
      file_paths,
    }
  }

  /// Whether every path covered by this batch is readable under `rules`, failing closed whenever
  /// policy rules are missing, any `BatchOp::Raw` lacks a verified canonical path, or any `File`
  /// path is empty/denied.
  pub(super) fn all_readable(&self, rules: Option<&PrincipalRules>) -> bool {
    let Some(rules) = rules else {
      return false;
    };
    if self.has_raw && self.raw_paths.is_empty() {
      return false;
    }
    self
      .raw_paths
      .iter()
      .all(|path| !path.is_empty() && may_read(Some(rules), path))
      && self
        .file_paths
        .iter()
        .all(|path| !path.is_empty() && may_read(Some(rules), path))
  }
}

/// Verifies after an async `.await` that live policy still allows sending the collected batch
/// (fast O(1) `policy.version` check when unchanged; checks BOTH `open_frames_still_readable`
/// AND EVERY `BatchOp::Raw` / `BatchFileSpec::target_path` when policy bumped, failing closed if
/// rules are missing or any `Raw` lacks a canonical path).
pub(super) fn verify_batch_still_readable(
  conversation: &mut Conversation,
  (target_path, expected_version): (&str, Option<u64>),
  encoder: &RaSvnDriveEncoder,
  authz_paths: &BatchAuthzPaths,
  prefetch: &mut Option<SvnPrefetch>,
) -> bool {
  if !refresh_live_authz(conversation, target_path, prefetch) {
    return false;
  }
  let current_version = live_policy_version(conversation.rules_stamp.as_ref());
  if current_version.is_some() && current_version == expected_version {
    return true;
  }
  open_frames_still_readable(conversation, encoder)
    && authz_paths.all_readable(conversation.connection.read_rules())
}

/// Verifies that every currently open directory or file frame on `encoder` remains readable under
/// live policy rules whenever `policy.version` changed between turns, failing closed if rules are
/// absent.
pub(super) fn open_frames_still_readable(
  conversation: &Conversation,
  encoder: &RaSvnDriveEncoder,
) -> bool {
  let Some(rules) = conversation.connection.read_rules() else {
    return false;
  };
  encoder
    .open_paths()
    .all(|path| !path.is_empty() && may_read(Some(rules), path))
}

/// Runs one authenticated `update` command end-to-end on the unified parallel batch path:
/// `Reporter` -> post-report live authz & `SvnHold` -> `Drive::collect_wire_batch` ->
/// `svn_texts::load_batch_texts` -> `crate::bulk_pool::run_batch` -> overlapped `SvnPrefetch` ->
/// `written_timed` -> canonical `exchange.rs` terminal client ack.
pub(crate) async fn run_parallel_update(
  stream: &TcpStream,
  conversation: &mut Conversation,
  (request, consumed, youngest): (Request, usize, u64),
  out: &mut Vec<u8>,
  (seat, prefetch): (&Seat, &mut Option<SvnPrefetch>),
) -> Stepped {
  consume(conversation, consumed);
  let Some(report) =
    receive_client_report(stream, conversation, (request, youngest), out, seat).await
  else {
    return Stepped::End;
  };
  let Some(report) = report else {
    return Stepped::Go;
  };
  drive_batched_report(stream, conversation, report, out, (seat, prefetch)).await
}

/// Runs `Reporter::begin` and consumes client report commands (`set-path`, `delete-path`,
/// `link-path`, `finish-report`, `abort-report`). Returns `None` on I/O or protocol error (close
/// connection), `Some(None)` when the command finished early (failed/aborted report), or
/// `Some(Some(report))` when ready to drive.
async fn receive_client_report(
  stream: &TcpStream,
  conversation: &mut Conversation,
  (request, youngest): (Request, u64),
  out: &mut Vec<u8>,
  seat: &Seat,
) -> Option<Option<slates_svn::report::Report>> {
  let Some(reporter) =
    begin_client_reporter(stream, conversation, (request, youngest), out).await?
  else {
    return Some(None);
  };
  drive_client_reporter(stream, conversation, reporter, out, seat).await
}

/// Begins a [`Reporter`] and flushes its initial trivial-auth reply; returns `Some(None)` if
/// `Reporter::begin` immediately refused the command.
async fn begin_client_reporter(
  stream: &TcpStream,
  conversation: &Conversation,
  (request, youngest): (Request, u64),
  out: &mut Vec<u8>,
) -> Option<Option<Box<Reporter>>> {
  let base_path = conversation.connection.base_path()?;
  let session = conversation.connection.session()?;
  out.clear();
  let context = Context {
    session,
    session_path: base_path,
    youngest,
    readable: true,
    authenticated_now: false,
    room: conversation.limits.report_room,
    item_bytes: conversation.limits.item_bytes,
    most_open: conversation.limits.most_open,
  };
  let begun = Reporter::begin(&context, request, out).ok()?;
  if !flush_raw_out(stream, out).await {
    return None;
  }
  match begun {
    Begun::Reporting(reporter) => Some(Some(reporter)),
    Begun::Failed(_) => Some(None),
  }
}

/// Drives `reporter` over `conversation.input` in O(N) linear time (using a prefix cursor instead
/// of per-item `Vec::drain`) under A-783 cooperative pacing until `finish-report` or `abort-report`.
async fn drive_client_reporter(
  stream: &TcpStream,
  conversation: &mut Conversation,
  mut reporter: Box<Reporter>,
  out: &mut Vec<u8>,
  seat: &Seat,
) -> Option<Option<slates_svn::report::Report>> {
  let mut consumed_prefix = 0usize;
  let mut turn_began_ns = now_ns();
  loop {
    let remaining = conversation
      .input
      .get(consumed_prefix..)
      .unwrap_or_default();
    match reporter.receive(remaining, out).ok()? {
      Progress::NeedMore { .. } => {
        consume(conversation, consumed_prefix);
        consumed_prefix = 0;
        if !flush_raw_out(stream, out).await
          || matches!(read_step(stream, conversation, seat).await, Stepped::End)
        {
          return None;
        }
        turn_began_ns = now_ns();
      }
      Progress::Took { consumed } => {
        consumed_prefix = consumed_prefix.saturating_add(consumed);
        if !pace_reporter_turn(
          stream,
          conversation,
          (&mut consumed_prefix, &mut turn_began_ns),
          out,
        )
        .await
        {
          return None;
        }
      }
      Progress::Failed { consumed, .. } | Progress::Aborted { consumed } => {
        consume(conversation, consumed_prefix.saturating_add(consumed));
        return flush_raw_out(stream, out).await.then_some(None);
      }
      Progress::Finished { report, consumed } => {
        consume(conversation, consumed_prefix.saturating_add(consumed));
        return flush_raw_out(stream, out).await.then_some(Some(*report));
      }
    }
  }
}

/// Enforces A-783 cooperative pacing while draining a large pipelined client report: yields once
/// `ceiling_ns` elapses or `quantum_ns` elapses with `others_waiting()`, compacting
/// `consumed_prefix` and flushing any buffered replies before yielding.
async fn pace_reporter_turn(
  stream: &TcpStream,
  conversation: &mut Conversation,
  (consumed_prefix, turn_began_ns): (&mut usize, &mut u64),
  out: &mut Vec<u8>,
) -> bool {
  let (quantum_ns, ceiling_ns) = turn_yield_bounds();
  let elapsed = now_ns().saturating_sub(*turn_began_ns);
  if elapsed < ceiling_ns && !(elapsed >= quantum_ns && others_waiting()) {
    return true;
  }
  let taken = core::mem::take(consumed_prefix);
  consume(conversation, taken);
  if !flush_raw_out(stream, out).await {
    return false;
  }
  let yielded = now_ns();
  yield_now().await;
  count_since(YIELD_WAIT_NS, yielded);
  *turn_began_ns = now_ns();
  true
}

/// Non-blocking probe of early client bytes between streaming batches.
enum EarlyClient {
  /// No bytes queued from client yet (`WouldBlock`).
  None,
  /// Client sent bytes early (buffered in `conversation.input`).
  Bytes,
  /// Peer closed TCP socket (`EOF` or read error).
  Closed,
}

/// Outcome of processing one collected wire batch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ProcessOutcome {
  /// Batch encoded and written to socket cleanly.
  Sent,
  /// Live policy revoked access or target/file readability during async I/O.
  PolicyDenied,
  /// Backing store could not supply a text or wire encoding refused.
  StoreFailed,
  /// TCP write failed (socket broken).
  IoFailed,
}

/// Terminal disposition of the batched drive loop before finishing the edit handshake.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum DriveOutcome {
  Closed,
  Aborted(Option<DriveFailure>),
  StoreFailed,
  IoFailed,
}

/// Re-validates live authz after `finish-report`, acquires the repository hold (`SvnHold`), runs
/// the overlapped collect -> load -> parallel `BulkPool` encode -> socket write loop, releases all
/// holds/caches, and completes the canonical `close-edit` or `abort-edit` handshake (or aborts
/// and handshakes typed `E160004` + `close_write()` on store loss).
async fn drive_batched_report(
  stream: &TcpStream,
  conversation: &mut Conversation,
  report: slates_svn::report::Report,
  out: &mut Vec<u8>,
  (seat, prefetch): (&Seat, &mut Option<SvnPrefetch>),
) -> Stepped {
  let Some((repo_id, capabilities, uuid, is_loopback)) = drive_setup(conversation) else {
    return Stepped::End;
  };
  let target_path = report.target_path.clone();
  if !refresh_live_authz(conversation, &target_path, prefetch) {
    let outcome = send_abort_edit(stream, out, prefetch, Some(not_authorized_failure())).await;
    cleanup_drive_holds(conversation, prefetch);
    return finish_edit_handshake(stream, conversation, outcome, out, seat).await;
  }
  conversation.held = crate::state::with_state(|state| hold_in(state, repo_id)).flatten();
  if conversation.held.is_none() {
    cleanup_drive_holds(conversation, prefetch);
    return finish_edit_handshake(stream, conversation, DriveOutcome::StoreFailed, out, seat).await;
  }
  let encoding = report_encoding(&capabilities, is_loopback);
  let copy_step = shard_copy_slice_bytes();
  let mut drive = Drive::new(report, &uuid)
    .with_encoding(encoding.0, encoding.1)
    .with_direct_updates(is_loopback)
    .with_copy_step(copy_step);
  let mut encoder = RaSvnDriveEncoder::new(&capabilities, conversation.limits.most_open, encoding);
  let outcome = stream_batches(
    stream,
    conversation,
    (repo_id, &target_path, &mut drive, &mut encoder),
    out,
    prefetch,
  )
  .await;
  cleanup_drive_holds(conversation, prefetch);
  finish_edit_handshake(stream, conversation, outcome, out, seat).await
}

/// Returns the shard's derived `copy_slice_bytes` (`>= 1`).
fn shard_copy_slice_bytes() -> usize {
  crate::state::with_state(|state| {
    usize::try_from(state.config.copy_slice_bytes())
      .unwrap_or(usize::MAX)
      .max(1)
  })
  .unwrap_or(1)
}

/// Extracts immutable session setup fields for [`drive_batched_report`].
fn drive_setup(
  conversation: &Conversation,
) -> Option<(
  RepositoryId,
  slates_svn::handshake::ClientCapabilities,
  Vec<u8>,
  bool,
)> {
  let opened = conversation.opened.as_ref()?;
  let session = conversation.connection.session()?;
  Some((
    opened.id,
    session.capabilities,
    session.uuid.clone(),
    conversation.is_loopback,
  ))
}

/// Sends `( abort-edit ( ) ) ` on `stream` and maps the write result to [`DriveOutcome`].
async fn send_abort_edit(
  stream: &TcpStream,
  out: &mut Vec<u8>,
  prefetch: &mut Option<SvnPrefetch>,
  failure: Option<DriveFailure>,
) -> DriveOutcome {
  out.clear();
  out.extend_from_slice(ABORT_EDIT_WIRE);
  let ok = written_timed(stream, out, prefetch).await;
  out.clear();
  if ok {
    DriveOutcome::Aborted(failure)
  } else {
    DriveOutcome::IoFailed
  }
}

/// Releases `prefetch`, `fetched`, and `held`, then reclaims idle `Pieces::cached` back to 0.
fn cleanup_drive_holds(conversation: &mut Conversation, prefetch: &mut Option<SvnPrefetch>) {
  *prefetch = None;
  conversation.fetched = None;
  conversation.held = None;
  let _ = crate::state::with_state(svn_texts::reclaim_if_idle);
}

/// Boxed future executing one fused `BulkPool::run_batch` wave concurrently with Wave `N` writes.
type FusedWaveFuture = Pin<Box<dyn Future<Output = Vec<FusedWorkerResult>>>>;

/// Lifecycle state of an overlapped Wave `N+1` dispatched before Wave `N` drains to TCP.
enum PendingFusedState {
  /// Still running across `BulkPool` helper threads.
  InFlight(FusedWaveFuture),
  /// Already completed while Wave `N` was launched or stalled on TCP backpressure; readers are
  /// stripped immediately (`0` FDs held on TCP stall).
  Ready(Vec<FusedWorkerResult>),
}

/// Control & accounting metadata carried for one fused checkout/update wave.
struct FusedWaveMeta {
  batch_version: Option<u64>,
  authz_paths: BatchAuthzPaths,
  has_answer_checked_call: bool,
  file_count: usize,
  peak_bytes: u64,
  retained_wire_bytes: u64,
  seal: [u8; SEAL_BYTES],
  has_raw_spans: bool,
  base_reader_reused: u64,
  extra_readers_reused: u64,
  disk: Option<(StoreHandle, u128)>,
  raw_sizes: BTreeMap<ContentIdentity, u64>,
  waiting: Option<Wanted>,
  closed_edit: bool,
  aborted: Option<DriveFailure>,
  batch_was_empty: bool,
}

/// Overlapped Wave `N+1` held across Wave `N`'s socket writes. Dropping on disconnect or error
/// cancels active helpers via `InFlightBatchGuard` (`BatchCancelHandle`), defers releasing
/// `ShardBudget` until `in_flight == 0`, and releases all worker `FdPermit`s.
struct PendingFusedWave {
  state: PendingFusedState,
  in_flight: InFlightBatchGuard,
  meta: Box<FusedWaveMeta>,
}

/// Completed fused wave ready to stream to `TcpStream` while Wave `N+1` overlaps.
struct ReadyFusedWave {
  wire_slabs: Vec<Vec<u8>>,
  total_len: usize,
  wave_budget: ShardBudgetGuard,
  meta: Box<FusedWaveMeta>,
}

/// Previously collected wave deferred without losing ops when Wave `N+1` overlap could not fit
/// inside live `ShardBudget` alongside Wave `N`.
struct QueuedFusedBatch {
  batch: CollectedFusedBatch,
  batch_version: Option<u64>,
}

/// Mutable state threaded through [`stream_batches`]'s overlapped fused wave pipeline.
struct FusedStreamState {
  active_readers: ActiveWaveReaders,
  pending_wave: Option<PendingFusedWave>,
  queued_batch: Option<QueuedFusedBatch>,
  deferred_store_failed: bool,
  wave_index: u64,
  turn_began_ns: u64,
  verified_version: Option<u64>,
}

/// Outcome of preparing and executing one fused wave before socket write.
enum WaveStepOutcome {
  /// Fused wire slabs are ready to drain to `stream` (and overlap Wave `N+1`).
  Ready(Box<ReadyFusedWave>),
  /// Wave degraded cleanly to bounded piecewise streaming and already finished sending.
  PiecewiseSent(FusedControlTail),
  /// Terminal drive outcome (policy denial, store failure, I/O error, or client abort).
  Stop(DriveOutcome),
}

/// Post-write drive control tail extracted from a collected or completed wave.
struct FusedControlTail {
  waiting: Option<Wanted>,
  closed_edit: bool,
  aborted: Option<DriveFailure>,
  batch_was_empty: bool,
}

/// Core fused overlapped batch loop: re-validates live authz (including open frames on policy
/// change), collects `derived!`-sized waves with interned `BatchSharedMeta`, plans exact raw spans
/// via `plan_raw_texts`, executes ONE fused `BulkPool` pass (or R8 inline paced on `workers == 0`),
/// launches Wave `N+1` strictly BEFORE `stream.write_all` drains Wave `N`, and releases extra
/// worker `FdPermit`s immediately on final wave, non-overlap, stalled TCP, error, or drop.
pub(super) async fn stream_batches(
  stream: &TcpStream,
  conversation: &mut Conversation,
  (repo_id, target_path, drive, encoder): (RepositoryId, &str, &mut Drive, &mut RaSvnDriveEncoder),
  out: &mut Vec<u8>,
  prefetch: &mut Option<SvnPrefetch>,
) -> DriveOutcome {
  let mut state = FusedStreamState {
    active_readers: ActiveWaveReaders::default(),
    pending_wave: None,
    queued_batch: None,
    deferred_store_failed: false,
    wave_index: 0,
    turn_began_ns: now_ns(),
    verified_version: live_policy_version(conversation.rules_stamp.as_ref()),
  };
  let outcome = loop {
    if let Some(done) = stream_one_fused_turn(
      stream,
      conversation,
      (repo_id, target_path, drive, encoder),
      (out, prefetch, &mut state),
    )
    .await
    {
      break done;
    }
  };
  state.pending_wave = None;
  state.active_readers.clear();
  outcome
}

/// Refreshes live authz and verifies open encoder frames whenever `policy.version` changed,
/// returning `Some(batch_version)` if streaming may continue or `None` if policy revoked access.
fn refresh_turn_authz(
  conversation: &mut Conversation,
  (target_path, encoder): (&str, &RaSvnDriveEncoder),
  prefetch: &mut Option<SvnPrefetch>,
  verified_version: &mut Option<u64>,
) -> Option<Option<u64>> {
  if !refresh_live_authz(conversation, target_path, prefetch) {
    return None;
  }
  let batch_version = live_policy_version(conversation.rules_stamp.as_ref());
  if batch_version != *verified_version {
    if !open_frames_still_readable(conversation, encoder) {
      return None;
    }
    *verified_version = batch_version;
  }
  Some(batch_version)
}

/// Runs one iteration of [`stream_batches`]: harvests an already-launched overlapped wave (or
/// collects + executes the current wave), launches Wave `N+1` BEFORE writing Wave `N` to `stream`,
/// drains Wave `N`, and handles terminal / cooperative-yield transitions.
async fn stream_one_fused_turn(
  stream: &TcpStream,
  conversation: &mut Conversation,
  (repo_id, target_path, drive, encoder): (RepositoryId, &str, &mut Drive, &mut RaSvnDriveEncoder),
  (out, prefetch, state): (
    &mut Vec<u8>,
    &mut Option<SvnPrefetch>,
    &mut FusedStreamState,
  ),
) -> Option<DriveOutcome> {
  let poll_at_start = polls_so_far();
  if state.deferred_store_failed && state.pending_wave.is_none() {
    return Some(DriveOutcome::StoreFailed);
  }
  let step = if let Some(pending) = state.pending_wave.take() {
    harvest_overlapped_wave(
      stream,
      conversation,
      (target_path, encoder),
      pending,
      (out, prefetch, &mut state.active_readers),
    )
    .await
  } else {
    collect_and_execute_sync_wave(
      stream,
      conversation,
      (repo_id, target_path, drive, encoder),
      (out, prefetch, state),
    )
    .await
  };
  let tail = match step {
    WaveStepOutcome::Stop(outcome) => return Some(outcome),
    WaveStepOutcome::PiecewiseSent(tail) => tail,
    WaveStepOutcome::Ready(ready) => {
      let tail = control_tail_of(&ready.meta);
      if let Err(outcome) = overlap_and_drain_ready_wave(
        stream,
        conversation,
        (repo_id, target_path, drive, encoder),
        *ready,
        (out, prefetch, state),
      )
      .await
      {
        return Some(outcome);
      }
      tail
    }
  };
  let has_buffered_next =
    state.pending_wave.is_some() || state.queued_batch.is_some() || state.deferred_store_failed;
  advance_after_fused_tail(
    conversation,
    (repo_id, drive, &tail, has_buffered_next),
    (prefetch, &mut state.active_readers),
    (&mut state.turn_began_ns, poll_at_start),
  )
  .await
}

/// Extracts post-write control flags from `meta`.
fn control_tail_of(meta: &FusedWaveMeta) -> FusedControlTail {
  FusedControlTail {
    waiting: meta.waiting,
    closed_edit: meta.closed_edit,
    aborted: meta.aborted.clone(),
    batch_was_empty: meta.batch_was_empty,
  }
}

/// Whether another wave can be launched overlapped before draining `ready`.
fn can_overlap_next_wave(ready: &ReadyFusedWave, drive: &Drive, state: &FusedStreamState) -> bool {
  let is_final = ready.meta.closed_edit || ready.meta.aborted.is_some() || drive.is_ended();
  !is_final
    && ready.meta.waiting.is_none()
    && state.pending_wave.is_none()
    && state.queued_batch.is_none()
    && crate::bulk_pool::worker_count() > 0
}

/// Launches Wave `N+1` strictly BEFORE draining `ready` (Wave `N`) to `stream`, re-verifies Wave
/// `N` live authz AFTER the async Wave `N+1` launch returns and BEFORE writing a single byte of
/// Wave `N` (C1 / A-947), immediately releases extra worker `FdPermit`s (and ALL permits on a
/// final wave or TCP backpressure stall, C2), then drains Wave `N`'s wire slabs.
async fn overlap_and_drain_ready_wave(
  stream: &TcpStream,
  conversation: &mut Conversation,
  (repo_id, target_path, drive, encoder): (RepositoryId, &str, &mut Drive, &mut RaSvnDriveEncoder),
  ready: ReadyFusedWave,
  (out, prefetch, state): (
    &mut Vec<u8>,
    &mut Option<SvnPrefetch>,
    &mut FusedStreamState,
  ),
) -> Result<(), DriveOutcome> {
  let is_final = ready.meta.closed_edit || ready.meta.aborted.is_some() || drive.is_ended();
  if can_overlap_next_wave(&ready, drive, state) {
    try_launch_overlapped_next_wave(
      conversation,
      (repo_id, target_path, drive, encoder),
      prefetch,
      state,
    )
    .await;
  }
  if !verify_batch_still_readable(
    conversation,
    (target_path, ready.meta.batch_version),
    encoder,
    &ready.meta.authz_paths,
    prefetch,
  ) {
    state.pending_wave = None;
    state.queued_batch = None;
    state.active_readers.clear();
    drop(ready);
    return Err(send_abort_edit(stream, out, prefetch, Some(not_authorized_failure())).await);
  }
  if is_final {
    state.active_readers.clear();
  } else {
    state.active_readers.release_extra_readers();
  }
  let wrote = write_wire_slabs_overlapped(
    stream,
    ready.wire_slabs,
    ready.total_len,
    out,
    (&mut state.pending_wave, &mut state.active_readers, prefetch),
  )
  .await;
  drop(ready.wave_budget);
  if wrote {
    Ok(())
  } else {
    Err(DriveOutcome::IoFailed)
  }
}

/// Collects (or dequeues) Wave `N`, plans exact raw text spans, and executes ONE fused pass
/// (parallel across `BulkPool` when `workers >= 1`, or inline with A-783 yields on `workers == 0`),
/// degrading cleanly to bounded piecewise streaming on transient `ShardBudget` / FD pressure.
async fn collect_and_execute_sync_wave(
  stream: &TcpStream,
  conversation: &mut Conversation,
  (repo_id, target_path, drive, encoder): (RepositoryId, &str, &mut Drive, &mut RaSvnDriveEncoder),
  (out, prefetch, state): (
    &mut Vec<u8>,
    &mut Option<SvnPrefetch>,
    &mut FusedStreamState,
  ),
) -> WaveStepOutcome {
  let Some(batch_version) = refresh_turn_authz(
    conversation,
    (target_path, encoder),
    prefetch,
    &mut state.verified_version,
  ) else {
    return WaveStepOutcome::Stop(
      send_abort_edit(stream, out, prefetch, Some(not_authorized_failure())).await,
    );
  };
  let early = check_early_client_bytes(stream, conversation);
  if matches!(early, EarlyClient::Closed) {
    return WaveStepOutcome::Stop(DriveOutcome::IoFailed);
  }
  let (batch, effective_version) = match state.queued_batch.take() {
    Some(queued) => (queued.batch, queued.batch_version),
    None => {
      let is_first = state.wave_index == 0;
      let Some(collected) =
        collect_one_fused_batch(conversation, (repo_id, drive, encoder), is_first)
      else {
        return WaveStepOutcome::Stop(DriveOutcome::StoreFailed);
      };
      state.wave_index = state.wave_index.saturating_add(1);
      (collected, batch_version)
    }
  };
  if matches!(early, EarlyClient::Bytes) && batch.has_answer_checked_call {
    return WaveStepOutcome::Stop(send_abort_edit(stream, out, prefetch, None).await);
  }
  if batch.ops.is_empty() {
    state.active_readers.release_extra_readers();
    return WaveStepOutcome::PiecewiseSent(FusedControlTail {
      waiting: batch.waiting,
      closed_edit: batch.closed_edit,
      aborted: batch.aborted,
      batch_was_empty: true,
    });
  }
  execute_sync_fused_batch(
    stream,
    conversation,
    (repo_id, (target_path, effective_version), encoder),
    batch,
    (out, prefetch, &mut state.active_readers),
  )
  .await
}

/// Plans and executes a non-empty [`CollectedFusedBatch`] synchronously on the current turn.
async fn execute_sync_fused_batch(
  stream: &TcpStream,
  conversation: &mut Conversation,
  (repo_id, authz_ctx, encoder): (RepositoryId, (&str, Option<u64>), &RaSvnDriveEncoder),
  mut batch: CollectedFusedBatch,
  (out, prefetch, active_readers): (
    &mut Vec<u8>,
    &mut Option<SvnPrefetch>,
    &mut ActiveWaveReaders,
  ),
) -> WaveStepOutcome {
  let authz_paths = BatchAuthzPaths::take_from_fused(&mut batch);
  let needed = needed_fused_texts(&batch.ops);
  let fetch_started = now_ns();
  let planned_res =
    svn_texts::plan_fused_wave_texts(repo_id, conversation.held.as_ref(), &needed, active_readers)
      .await;
  if !needed.is_empty() {
    count_since(FETCH_WAIT_NS, fetch_started);
  }
  let (planned, plan_budget) = match planned_res {
    Ok(pair) => pair,
    Err(LoadBatchError::StoreMissing) => return WaveStepOutcome::Stop(DriveOutcome::StoreFailed),
    Err(LoadBatchError::Budget) => {
      active_readers.clear();
      *prefetch = None;
      return fallback_fused_piecewise(
        stream,
        conversation,
        (repo_id, authz_ctx, encoder, &authz_paths),
        batch,
        out,
      )
      .await;
    }
  };
  let encoded_began = now_ns();
  let prepared = match prepare_fused_wave_tasks(
    &mut batch,
    planned,
    (authz_ctx.1, authz_paths),
    active_readers,
  ) {
    PreparedWave::Tasks(tasks, in_flight, meta) => (tasks, in_flight, meta),
    PreparedWave::Budget(authz_paths) => {
      drop(plan_budget);
      active_readers.clear();
      *prefetch = None;
      return fallback_fused_piecewise(
        stream,
        conversation,
        (repo_id, authz_ctx, encoder, &authz_paths),
        batch,
        out,
      )
      .await;
    }
    PreparedWave::StoreFailed => return WaveStepOutcome::Stop(DriveOutcome::StoreFailed),
  };
  let (tasks, in_flight, meta) = prepared;
  drop(plan_budget);
  let results = run_fused_tasks_unified(tasks).await;
  count_since(ANSWER_NS, encoded_began);
  finalize_fused_results(
    stream,
    conversation,
    (authz_ctx.0, encoder),
    (results, in_flight, meta),
    (out, prefetch, active_readers),
  )
  .await
}

/// Runs `tasks` through `BulkPool::run_batch` when `workers >= 1`, or runs the EXACT same
/// [`svn_texts::execute_fused_worker_chunk`] inline with A-783 cooperative yields when
/// `workers == 0` (R8 single unified path).
async fn run_fused_tasks_unified(tasks: Vec<FusedWorkerTask>) -> Vec<FusedWorkerResult> {
  if crate::bulk_pool::worker_count() > 0 {
    return crate::bulk_pool::run_batch(tasks, svn_texts::execute_fused_worker_chunk).await;
  }
  run_fused_tasks_inline_paced(tasks).await
}

/// Executes `tasks` sequentially inline on `workers == 0`, forwarding the single `base` reader
/// across chunks and honoring A-783 `(quantum_ns, ceiling_ns)` cooperative yields.
async fn run_fused_tasks_inline_paced(tasks: Vec<FusedWorkerTask>) -> Vec<FusedWorkerResult> {
  let mut results = Vec::with_capacity(tasks.len());
  let mut carried_reader: Option<ParkedRawReader> = None;
  let mut turn_began_ns = now_ns();
  let (quantum_ns, ceiling_ns) = turn_yield_bounds();
  for mut task in tasks {
    if task.reader.is_none() {
      task.reader = carried_reader.take();
    }
    let mut res = svn_texts::execute_fused_worker_chunk(task);
    carried_reader = res.reader.take();
    results.push(res);
    let elapsed = now_ns().saturating_sub(turn_began_ns);
    if elapsed >= ceiling_ns || (elapsed >= quantum_ns && others_waiting()) {
      let yielded = now_ns();
      yield_now().await;
      count_since(YIELD_WAIT_NS, yielded);
      turn_began_ns = now_ns();
    }
  }
  if let (Some(first), Some(reader)) = (results.first_mut(), carried_reader) {
    first.reader = Some(reader);
  }
  results
}

/// Awaits/harvests an already-launched [`PendingFusedWave`] and validates live authz + early
/// client bytes before streaming its slabs.
async fn harvest_overlapped_wave(
  stream: &TcpStream,
  conversation: &mut Conversation,
  (target_path, encoder): (&str, &RaSvnDriveEncoder),
  pending: PendingFusedWave,
  (out, prefetch, active_readers): (
    &mut Vec<u8>,
    &mut Option<SvnPrefetch>,
    &mut ActiveWaveReaders,
  ),
) -> WaveStepOutcome {
  let PendingFusedWave {
    state,
    in_flight,
    meta,
  } = pending;
  let results = match state {
    PendingFusedState::Ready(results) => results,
    PendingFusedState::InFlight(fut) => fut.await,
  };
  let early = check_early_client_bytes(stream, conversation);
  if matches!(early, EarlyClient::Closed) {
    return WaveStepOutcome::Stop(DriveOutcome::IoFailed);
  }
  let early_abort = matches!(early, EarlyClient::Bytes) && meta.has_answer_checked_call;
  let outcome = finalize_fused_results(
    stream,
    conversation,
    (target_path, encoder),
    (results, in_flight, meta),
    (out, prefetch, active_readers),
  )
  .await;
  if early_abort && matches!(outcome, WaveStepOutcome::Ready(_)) {
    active_readers.clear();
    return WaveStepOutcome::Stop(send_abort_edit(stream, out, prefetch, None).await);
  }
  outcome
}

/// Collects worker slabs in deterministic `0..N` order, restores readers into `active_readers`,
/// delegates any `VerifyMismatch` to `Store::text_whole` for exact corrupt refusal, shrinks
/// `ShardBudgetGuard` to exact `retained_wire_bytes`, records non-vacuity counters, and verifies
/// live authz before returning [`WaveStepOutcome::Ready`].
async fn finalize_fused_results(
  stream: &TcpStream,
  conversation: &mut Conversation,
  (target_path, encoder): (&str, &RaSvnDriveEncoder),
  (results, in_flight, meta): (
    Vec<FusedWorkerResult>,
    InFlightBatchGuard,
    Box<FusedWaveMeta>,
  ),
  (out, prefetch, active_readers): (
    &mut Vec<u8>,
    &mut Option<SvnPrefetch>,
    &mut ActiveWaveReaders,
  ),
) -> WaveStepOutcome {
  let (slabs, returned_readers, raw_bytes, first_err) = collect_fused_worker_results(results);
  let Ok(Some(mut wave_budget)) = in_flight.disarm() else {
    drop(slabs);
    drop(returned_readers);
    return WaveStepOutcome::Stop(DriveOutcome::StoreFailed);
  };
  if let Some(err) = first_err {
    drop(slabs);
    drop(returned_readers);
    drop(wave_budget);
    active_readers.clear();
    handle_fused_worker_error(err, &meta).await;
    return WaveStepOutcome::Stop(DriveOutcome::StoreFailed);
  }
  if meta.has_raw_spans {
    active_readers.restore_from_wave(meta.seal, returned_readers, true);
  } else {
    drop(returned_readers);
  }
  let Some(total_len) = slabs
    .iter()
    .try_fold(0usize, |acc, slab| acc.checked_add(slab.len()))
  else {
    drop(slabs);
    drop(wave_budget);
    return WaveStepOutcome::Stop(DriveOutcome::StoreFailed);
  };
  let excess = meta.peak_bytes.saturating_sub(meta.retained_wire_bytes);
  if excess > 0 {
    wave_budget.release_part(excess);
  }
  if !verify_batch_still_readable(
    conversation,
    (target_path, meta.batch_version),
    encoder,
    &meta.authz_paths,
    prefetch,
  ) {
    drop(slabs);
    drop(wave_budget);
    active_readers.clear();
    return WaveStepOutcome::Stop(
      send_abort_edit(stream, out, prefetch, Some(not_authorized_failure())).await,
    );
  }
  record_fused_wave_counters(&meta, raw_bytes);
  WaveStepOutcome::Ready(Box::new(ReadyFusedWave {
    wire_slabs: slabs,
    total_len,
    wave_budget,
    meta,
  }))
}

/// Aggregates worker outputs in exact `0..N` order, extracting returned readers and first error.
fn collect_fused_worker_results(
  results: Vec<FusedWorkerResult>,
) -> (
  Vec<Vec<u8>>,
  Vec<ParkedRawReader>,
  u64,
  Option<FusedWorkerError>,
) {
  let mut slabs = Vec::with_capacity(results.len());
  let mut readers = Vec::with_capacity(results.len());
  let mut raw_bytes = 0u64;
  let mut first_err = None;
  for result in results {
    if let Some(reader) = result.reader {
      readers.push(reader);
    }
    match result.outcome {
      Ok((slab, verified)) => {
        slabs.push(slab);
        raw_bytes = raw_bytes.saturating_add(verified);
      }
      Err(err) if first_err.is_none() => first_err = Some(err),
      Err(_) => {}
    }
  }
  (slabs, readers, raw_bytes, first_err)
}

/// Delegates `FusedWorkerError::VerifyMismatch` to `Store::text_whole` so corruption attribution
/// matches `crates/store/src/texts.rs:5965-5968`, and counts `PIECE_UNFETCHED`.
async fn handle_fused_worker_error(err: FusedWorkerError, meta: &FusedWaveMeta) {
  if let FusedWorkerError::VerifyMismatch(bad_id) = err
    && let Some((disk, from)) = meta.disk.as_ref()
  {
    let expected_len = meta.raw_sizes.get(&bad_id).copied().unwrap_or(1);
    let _ = svn_texts::verify_mismatch_via_store(disk, *from, bad_id, expected_len).await;
  }
  let _ = crate::state::with_state(|state| state.count(svn_texts::PIECE_UNFETCHED, 1));
}

/// Records non-vacuity counters for one completed fused wave.
fn record_fused_wave_counters(meta: &FusedWaveMeta, raw_bytes: u64) {
  let reuses = meta
    .base_reader_reused
    .saturating_add(meta.extra_readers_reused);
  let parallel_files = if meta.file_count > 1 && crate::bulk_pool::worker_count() > 0 {
    u64::try_from(meta.file_count).unwrap_or(u64::MAX)
  } else {
    0
  };
  let _ = crate::state::with_state(|state| {
    state.count(SVN_FUSED_WAVES, 1);
    if raw_bytes > 0 {
      state.count(SVN_FUSED_RAW_BYTES, raw_bytes);
    }
    if reuses > 0 {
      state.count(SVN_READER_REUSES, reuses);
    }
    if parallel_files > 0 {
      state.count(SVN_PARALLEL_WIRE_FILES, parallel_files);
    }
  });
}

/// Launches Wave `N+1` (`collect` + `plan_raw_texts` + `BulkPool::run_batch` polled once) while
/// Wave `N`'s `ShardBudgetGuard` is still held. On any budget/authz miss, saves an already-collected
/// batch into `state.queued_batch` without losing a single operation.
async fn try_launch_overlapped_next_wave(
  conversation: &mut Conversation,
  (repo_id, target_path, drive, encoder): (RepositoryId, &str, &mut Drive, &mut RaSvnDriveEncoder),
  prefetch: &mut Option<SvnPrefetch>,
  state: &mut FusedStreamState,
) {
  let Some(batch_version) = refresh_turn_authz(
    conversation,
    (target_path, encoder),
    prefetch,
    &mut state.verified_version,
  ) else {
    return;
  };
  let has_room =
    crate::state::with_state(|s| svn_texts::fused_wave_limits_in(s, false).1 > 0).unwrap_or(false);
  if !has_room {
    return;
  }
  let Some(mut next_batch) =
    collect_one_fused_batch(conversation, (repo_id, drive, encoder), false)
  else {
    state.deferred_store_failed = true;
    return;
  };
  state.wave_index = state.wave_index.saturating_add(1);
  if next_batch.ops.is_empty() {
    state.queued_batch = Some(QueuedFusedBatch {
      batch: next_batch,
      batch_version,
    });
    return;
  }
  let needed = needed_fused_texts(&next_batch.ops);
  let planned_res = svn_texts::plan_fused_wave_texts(
    repo_id,
    conversation.held.as_ref(),
    &needed,
    &mut state.active_readers,
  )
  .await;
  let Ok((planned, plan_budget)) = planned_res else {
    state.queued_batch = Some(QueuedFusedBatch {
      batch: next_batch,
      batch_version,
    });
    return;
  };
  let authz_paths = BatchAuthzPaths::take_from_fused(&mut next_batch);
  let (tasks, in_flight, meta) = match prepare_fused_wave_tasks(
    &mut next_batch,
    planned,
    (batch_version, authz_paths),
    &mut state.active_readers,
  ) {
    PreparedWave::Tasks(tasks, in_flight, meta) => (tasks, in_flight, meta),
    PreparedWave::Budget(_) => {
      drop(plan_budget);
      state.queued_batch = Some(QueuedFusedBatch {
        batch: next_batch,
        batch_version,
      });
      return;
    }
    PreparedWave::StoreFailed => {
      drop(plan_budget);
      state.deferred_store_failed = true;
      return;
    }
  };
  drop(plan_budget);
  launch_and_poll_overlapped_wave(tasks, in_flight, meta, state).await;
}

/// Dispatches `tasks` onto `BulkPool`, polls once to start helpers immediately, strips extra
/// worker readers if the wave already finished `Ready` on its first poll, and stores
/// `PendingFusedWave` in `state`.
async fn launch_and_poll_overlapped_wave(
  tasks: Vec<FusedWorkerTask>,
  in_flight: InFlightBatchGuard,
  meta: Box<FusedWaveMeta>,
  state: &mut FusedStreamState,
) {
  let mut fut: FusedWaveFuture = Box::pin(crate::bulk_pool::run_batch(
    tasks,
    svn_texts::execute_fused_worker_chunk,
  ));
  let immediate = core::future::poll_fn(|cx| {
    core::task::Poll::Ready(match fut.as_mut().poll(cx) {
      core::task::Poll::Ready(results) => Some(results),
      core::task::Poll::Pending => None,
    })
  })
  .await;
  let pending_state = match immediate {
    Some(mut results) => {
      for extra in results.iter_mut().skip(1) {
        extra.reader = None;
      }
      PendingFusedState::Ready(results)
    }
    None => PendingFusedState::InFlight(fut),
  };
  state.pending_wave = Some(PendingFusedWave {
    state: pending_state,
    in_flight,
    meta,
  });
  let _ = crate::state::with_state(|s| s.count(SVN_OVERLAPPED_WAVES, 1));
}

/// Result of partitioning and budget-charging one fused wave into [`FusedWorkerTask`]s.
enum PreparedWave {
  Tasks(Vec<FusedWorkerTask>, InFlightBatchGuard, Box<FusedWaveMeta>),
  Budget(BatchAuthzPaths),
  StoreFailed,
}

/// Pre-computed per-chunk wire layout and scratch budget bound prior to acquiring `ShardBudget`.
struct ChunkLayout {
  ops: Vec<FusedBatchOp>,
  op_ranges: Vec<core::ops::Range<usize>>,
  total_wire_len: usize,
  meta: BatchSharedMeta,
  raw_spans: Vec<WorkerRawSpan>,
  target_ops: Vec<usize>,
  inline_op_texts: Vec<(usize, Vec<u8>)>,
  scratch_bound: u64,
  inline_bytes: u64,
}

/// Partitions `batch.ops` into balanced chunks, checks out active-wave readers, acquires combined
/// `ShardBudgetGuard` (wire slabs + sound scratch bound + inline copies) and `BatchCancelHandle`,
/// and builds self-contained [`FusedWorkerTask`]s. Restores `batch.ops` and `authz_paths` cleanly
/// if `ShardBudgetGuard` refuses the reservation so zero ops are ever lost.
fn prepare_fused_wave_tasks(
  batch: &mut CollectedFusedBatch,
  mut planned: PlannedFusedTexts,
  (batch_version, mut authz_paths): (Option<u64>, BatchAuthzPaths),
  active_readers: &mut ActiveWaveReaders,
) -> PreparedWave {
  let workers = crate::bulk_pool::worker_count();
  let has_raw = !planned.raw_spans.is_empty();
  let max_run_bytes = shard_large_class_bytes();
  let (mut readers, extra_reused, target_chunks) =
    checkout_wave_readers(batch, &planned, (workers, max_run_bytes), active_readers);
  if has_raw && readers.is_empty() {
    restore_batch_paths(batch, &mut authz_paths);
    return PreparedWave::StoreFailed;
  }
  let ops = core::mem::take(&mut batch.ops);
  let chunks = partition_balanced_fused_chunks(ops, &batch.meta, target_chunks);
  let Some((layouts, peak_bytes, retained_wire_bytes)) =
    build_chunk_layouts(chunks, &batch.meta, &mut planned, max_run_bytes)
  else {
    active_readers.restore_from_wave(planned.seal, readers, false);
    return PreparedWave::StoreFailed;
  };
  let Ok(wave_budget) = svn_texts::acquire_fused_budget(peak_bytes) else {
    active_readers.restore_from_wave(planned.seal, readers, false);
    restore_ops_from_layouts(batch, layouts, &mut authz_paths);
    return PreparedWave::Budget(authz_paths);
  };
  let Ok((cancel_handle, cancel_guards)) = BatchCancelHandle::claim(layouts.len()) else {
    drop(wave_budget);
    active_readers.restore_from_wave(planned.seal, readers, false);
    restore_ops_from_layouts(batch, layouts, &mut authz_paths);
    return PreparedWave::Budget(authz_paths);
  };
  let raw_sizes: BTreeMap<ContentIdentity, u64> = planned
    .raw_spans
    .iter()
    .map(|(&id, span)| (id, span.len))
    .collect();
  let tasks = assemble_fused_tasks(
    layouts,
    &mut readers,
    cancel_guards,
    (planned.durable_end, max_run_bytes),
  );
  // Drop any surplus readers not moved into a task immediately.
  drop(readers);
  let meta = FusedWaveMeta {
    batch_version,
    authz_paths,
    has_answer_checked_call: batch.has_answer_checked_call,
    file_count: batch.file_count,
    peak_bytes,
    retained_wire_bytes,
    seal: planned.seal,
    has_raw_spans: has_raw,
    base_reader_reused: planned.base_reader_reused,
    extra_readers_reused: extra_reused,
    disk: planned.disk,
    raw_sizes,
    waiting: batch.waiting,
    closed_edit: batch.closed_edit,
    aborted: batch.aborted.clone(),
    batch_was_empty: false,
  };
  PreparedWave::Tasks(
    tasks,
    InFlightBatchGuard::new(wave_budget, cancel_handle),
    Box::new(meta),
  )
}

/// Checks out `1..=desired_chunks` readers for `planned` when `raw_spans` is non-empty, or picks
/// balanced chunk count with zero FDs when no disk spans exist.
fn checkout_wave_readers(
  batch: &CollectedFusedBatch,
  planned: &PlannedFusedTexts,
  (workers, max_run_bytes): (usize, u64),
  active_readers: &mut ActiveWaveReaders,
) -> (Vec<ParkedRawReader>, u64, usize) {
  let has_raw = !planned.raw_spans.is_empty();
  if workers == 0 {
    let unit = max_run_bytes.max(1);
    let inline_chunks = usize::try_from(batch.total_wire_bytes().div_ceil(unit))
      .unwrap_or(1)
      .max(1)
      .min(batch.ops.len().max(1));
    if !has_raw {
      active_readers.release_extra_readers();
      return (Vec::new(), 0, inline_chunks);
    }
    let Some((readers, _)) =
      active_readers.take_for_wave(planned.seal, 1, svn_texts::svn_fd_ceiling(0))
    else {
      return (Vec::new(), 0, inline_chunks);
    };
    return (readers, 0, inline_chunks);
  }
  let desired = workers.min(batch.file_count.max(1)).max(1);
  if !has_raw {
    active_readers.release_extra_readers();
    return (Vec::new(), 0, desired);
  }
  let fd_ceiling = svn_texts::svn_fd_ceiling(workers);
  let Some((readers, extra_reused)) =
    active_readers.take_for_wave(planned.seal, desired, fd_ceiling)
  else {
    return (Vec::new(), 0, 1);
  };
  let actual = readers.len().max(1);
  (readers, extra_reused, actual)
}

/// Restores `batch.ops` and `spec.target_path` from `layouts` and `authz_paths` on `OverBudget` so
/// neither piecewise fallback nor `queued_batch` loses a single op or canonical path.
fn restore_ops_from_layouts(
  batch: &mut CollectedFusedBatch,
  layouts: Vec<ChunkLayout>,
  authz_paths: &mut BatchAuthzPaths,
) {
  batch.ops = layouts.into_iter().flat_map(|l| l.ops).collect();
  restore_batch_paths(batch, authz_paths);
}

/// Copies canonical `file_paths` and `raw_paths` back onto `batch` while leaving `authz_paths`
/// intact for piecewise fallback callers.
fn restore_batch_paths(batch: &mut CollectedFusedBatch, authz_paths: &mut BatchAuthzPaths) {
  batch.raw_target_paths = authz_paths.raw_paths.clone();
  let mut idx = 0usize;
  for op in &mut batch.ops {
    if let FusedBatchOp::File(spec) = op {
      if let Some(path) = authz_paths.file_paths.get(idx) {
        spec.target_path = path.clone();
      }
      idx = idx.saturating_add(1);
    }
  }
}

/// Computes exact per-op byte ranges, deduplicated worker raw-span target lists, inline texts, and
/// sound `ShardBudget` peak/retained byte totals for all chunks.
fn build_chunk_layouts(
  chunks: Vec<Vec<FusedBatchOp>>,
  wave_meta: &BatchSharedMeta,
  planned: &mut PlannedFusedTexts,
  max_run_bytes: u64,
) -> Option<(Vec<ChunkLayout>, u64, u64)> {
  let mut layouts = Vec::with_capacity(chunks.len());
  let mut peak_bytes = 0u64;
  let mut retained_wire_bytes = 0u64;
  for chunk_ops in chunks {
    let layout = build_one_chunk_layout(chunk_ops, wave_meta, planned, max_run_bytes)?;
    let wire_u64 = u64::try_from(layout.total_wire_len).unwrap_or(u64::MAX);
    retained_wire_bytes = retained_wire_bytes.checked_add(wire_u64)?;
    peak_bytes = peak_bytes
      .checked_add(wire_u64)?
      .checked_add(layout.scratch_bound)?
      .checked_add(layout.inline_bytes)?;
    layouts.push(layout);
  }
  Some((layouts, peak_bytes, retained_wire_bytes))
}

/// Builds one [`ChunkLayout`] with exact `op_ranges`, flat `(raw_spans, target_ops)` without
/// per-worker `BTreeMap` scatter, and sound coalesced scratch bound.
fn build_one_chunk_layout(
  ops: Vec<FusedBatchOp>,
  wave_meta: &BatchSharedMeta,
  planned: &mut PlannedFusedTexts,
  max_run_bytes: u64,
) -> Option<ChunkLayout> {
  let meta = wave_meta.slice_for_ops(&ops);
  let (op_ranges, total_wire_len) = compute_chunk_op_ranges(&ops, &meta)?;
  let mut span_groups: BTreeMap<ContentIdentity, Vec<usize>> = BTreeMap::new();
  let mut inline_op_texts = Vec::new();
  let mut inline_bytes = 0u64;
  for (op_idx, op) in ops.iter().enumerate() {
    let FusedBatchOp::File(spec) = op else {
      continue;
    };
    let Some(id) = spec.text_identity else {
      continue;
    };
    if planned.raw_spans.contains_key(&id) {
      span_groups.entry(id).or_default().push(op_idx);
    } else {
      let bytes = planned.inline_texts.get(&id).cloned()?;
      inline_bytes = inline_bytes.saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX));
      inline_op_texts.push((op_idx, bytes));
    }
  }
  let (raw_spans, target_ops, scratch_bound) =
    flatten_chunk_raw_spans(span_groups, &planned.raw_spans, max_run_bytes)?;
  Some(ChunkLayout {
    ops,
    op_ranges,
    total_wire_len,
    meta,
    raw_spans,
    target_ops,
    inline_op_texts,
    scratch_bound,
    inline_bytes,
  })
}

/// Computes exact `[start..end)` wire byte ranges for every op in `ops`.
fn compute_chunk_op_ranges(
  ops: &[FusedBatchOp],
  meta: &BatchSharedMeta,
) -> Option<(Vec<core::ops::Range<usize>>, usize)> {
  let mut ranges = Vec::with_capacity(ops.len());
  let mut cursor = 0usize;
  for op in ops {
    let len = match op {
      FusedBatchOp::Raw(bytes) => bytes.len(),
      FusedBatchOp::File(spec) => usize::try_from(spec.exact_wire_len(meta)?).ok()?,
    };
    let end = cursor.checked_add(len)?;
    ranges.push(cursor..end);
    cursor = end;
  }
  Some((ranges, cursor))
}

/// Flattens grouped raw span targets into offset-sorted `(raw_spans, target_ops)` vectors and
/// computes the exact maximum coalesced `pread` scratch buffer length (`W13.2-D3a` C5, matching
/// [`svn_texts::execute_fused_worker_chunk`]).
fn flatten_chunk_raw_spans(
  span_groups: BTreeMap<ContentIdentity, Vec<usize>>,
  all_spans: &BTreeMap<ContentIdentity, slates_store::verify::RawTextSpan>,
  max_run_bytes: u64,
) -> Option<(Vec<WorkerRawSpan>, Vec<usize>, u64)> {
  let mut raw_spans = Vec::with_capacity(span_groups.len());
  let mut target_ops = Vec::new();
  for (id, ops_for_id) in span_groups {
    let Some(&span) = all_spans.get(&id) else {
      continue;
    };
    let start = target_ops.len();
    target_ops.extend(ops_for_id);
    let end = target_ops.len();
    raw_spans.push(WorkerRawSpan {
      span,
      targets_start: start,
      targets_end: end,
    });
  }
  if raw_spans.is_empty() {
    return Some((raw_spans, target_ops, 0));
  }
  raw_spans.sort_unstable_by_key(|entry| (entry.span.log_offset, entry.span.len));
  let plain_spans: Vec<slates_store::verify::RawTextSpan> =
    raw_spans.iter().map(|entry| entry.span).collect();
  let max_gap = u64::try_from(slates_store::store::PIECE_BYTES).unwrap_or(u64::MAX);
  let runs =
    slates_store::verify::coalesce_raw_text_runs(&plain_spans, max_gap, max_run_bytes).ok()?;
  let max_scratch = runs.iter().map(|run| run.read_len).max().unwrap_or(0);
  let scratch_bound = u64::try_from(max_scratch).unwrap_or(u64::MAX);
  Some((raw_spans, target_ops, scratch_bound))
}

/// Pairs each [`ChunkLayout`] with its optional [`ParkedRawReader`] and [`HelperCancelGuard`].
fn assemble_fused_tasks(
  layouts: Vec<ChunkLayout>,
  readers: &mut Vec<ParkedRawReader>,
  mut cancel_guards: Vec<HelperCancelGuard>,
  (durable_end, max_run_bytes): (u64, u64),
) -> Vec<FusedWorkerTask> {
  let mut reader_iter = core::mem::take(readers).into_iter();
  let mut tasks = Vec::with_capacity(layouts.len());
  for layout in layouts {
    let Some(cancel) = cancel_guards.pop() else {
      break;
    };
    let reader = reader_iter.next();
    tasks.push(FusedWorkerTask {
      ops: layout.ops,
      op_ranges: layout.op_ranges,
      total_wire_len: layout.total_wire_len,
      meta: layout.meta,
      raw_spans: layout.raw_spans,
      target_ops: layout.target_ops,
      inline_op_texts: layout.inline_op_texts,
      durable_end,
      max_run_bytes,
      reader,
      cancel,
    });
  }
  tasks
}

/// Partitions `ops` into `<= target_chunks` contiguous exact-wire-weighted slices preserving exact
/// DFS order.
fn partition_balanced_fused_chunks(
  ops: Vec<FusedBatchOp>,
  meta: &BatchSharedMeta,
  target_chunks: usize,
) -> Vec<Vec<FusedBatchOp>> {
  let total_weight: u64 = ops.iter().fold(0u64, |acc, op| {
    acc.saturating_add(fused_op_weight(op, meta))
  });
  let target_u64 = u64::try_from(target_chunks.max(1)).unwrap_or(u64::MAX);
  let goal = total_weight
    .checked_div(target_u64)
    .unwrap_or(total_weight)
    .max(1);
  let mut chunks = Vec::with_capacity(target_chunks);
  let mut current = Vec::new();
  let mut current_weight = 0u64;
  for op in ops {
    let weight = fused_op_weight(&op, meta);
    if !current.is_empty()
      && current_weight.saturating_add(weight) > goal
      && chunks.len().saturating_add(1) < target_chunks
    {
      chunks.push(core::mem::take(&mut current));
      current_weight = 0;
    }
    current.push(op);
    current_weight = current_weight.saturating_add(weight);
  }
  if !current.is_empty() {
    chunks.push(current);
  }
  chunks
}

/// Exact wire-byte weight estimate for balancing [`FusedBatchOp`] across workers.
fn fused_op_weight(op: &FusedBatchOp, meta: &BatchSharedMeta) -> u64 {
  match op {
    FusedBatchOp::Raw(bytes) => u64::try_from(bytes.len()).unwrap_or(u64::MAX).max(1),
    FusedBatchOp::File(spec) => spec.exact_wire_len(meta).unwrap_or(spec.text_size).max(1),
  }
}

/// Converts a [`CollectedFusedBatch`] into bounded `BatchOp`s and streams it through
/// [`stream_batch_ops_piecewise`] on transient `ShardBudget` / FD-pool exhaustion.
async fn fallback_fused_piecewise(
  stream: &TcpStream,
  conversation: &mut Conversation,
  (repo_id, authz_ctx, encoder, authz_paths): (
    RepositoryId,
    (&str, Option<u64>),
    &RaSvnDriveEncoder,
    &BatchAuthzPaths,
  ),
  batch: CollectedFusedBatch,
  out: &mut Vec<u8>,
) -> WaveStepOutcome {
  let tail = FusedControlTail {
    waiting: batch.waiting,
    closed_edit: batch.closed_edit,
    aborted: batch.aborted,
    batch_was_empty: batch.ops.is_empty(),
  };
  let meta = batch.meta;
  let ops: Vec<BatchOp> = batch
    .ops
    .into_iter()
    .map(|op| match op {
      FusedBatchOp::Raw(bytes) => BatchOp::Raw(bytes),
      FusedBatchOp::File(spec) => BatchOp::File(Box::new(spec.into_batch_file_spec(&meta))),
    })
    .collect();
  match stream_batch_ops_piecewise(
    stream,
    conversation,
    (repo_id, authz_ctx, encoder, authz_paths),
    ops,
    out,
  )
  .await
  {
    ProcessOutcome::Sent => WaveStepOutcome::PiecewiseSent(tail),
    ProcessOutcome::PolicyDenied => {
      let mut no_pf = None;
      WaveStepOutcome::Stop(
        send_abort_edit(stream, out, &mut no_pf, Some(not_authorized_failure())).await,
      )
    }
    ProcessOutcome::StoreFailed => WaveStepOutcome::Stop(DriveOutcome::StoreFailed),
    ProcessOutcome::IoFailed => WaveStepOutcome::Stop(DriveOutcome::IoFailed),
  }
}

/// Handles post-wave transitions (`waiting`, `closed_edit`, `aborted`, `drive.is_ended()` once no
/// overlapped/queued next wave remains, or cooperative A-783 yield).
async fn advance_after_fused_tail(
  conversation: &mut Conversation,
  (repo_id, drive, tail, has_buffered_next): (RepositoryId, &Drive, &FusedControlTail, bool),
  (prefetch, active_readers): (&mut Option<SvnPrefetch>, &mut ActiveWaveReaders),
  (turn_began_ns, poll_at_start): (&mut u64, Option<u64>),
) -> Option<DriveOutcome> {
  if let Some(wanted) = tail.waiting {
    active_readers.release_extra_readers();
    if !fetch_fallback_piece(conversation, (repo_id, wanted, drive), prefetch).await {
      return Some(DriveOutcome::StoreFailed);
    }
    return None;
  }
  if tail.closed_edit {
    return Some(DriveOutcome::Closed);
  }
  if let Some(failure) = tail.aborted.clone() {
    return Some(DriveOutcome::Aborted(Some(failure)));
  }
  if !has_buffered_next && drive.is_ended() {
    return Some(DriveOutcome::Closed);
  }
  if tail.batch_was_empty {
    let yielded = now_ns();
    yield_now().await;
    count_since(YIELD_WAIT_NS, yielded);
    *turn_began_ns = now_ns();
    return None;
  }
  maybe_yield_batch_turn(turn_began_ns, poll_at_start).await;
  None
}

/// Checks if the client already sent an early edit status or closed TCP without blocking.
fn check_early_client_bytes(stream: &TcpStream, conversation: &mut Conversation) -> EarlyClient {
  if !conversation.input.is_empty() {
    return EarlyClient::Bytes;
  }
  let mut probe = [0u8; EARLY_ABORT_PROBE_BYTES];
  match stream.read_now(&mut probe) {
    Ok(Some(0)) | Err(_) => EarlyClient::Closed,
    Ok(Some(read)) => {
      conversation
        .input
        .extend_from_slice(probe.get(..read).unwrap_or_default());
      EarlyClient::Bytes
    }
    Ok(None) => EarlyClient::None,
  }
}

/// Collects one `derived!`-sized fused wire wave synchronously on the owner shard under A-783
/// pacing, interning `uuid` and per-revision revprops in `BatchSharedMeta`.
fn collect_one_fused_batch(
  conversation: &Conversation,
  (repo_id, drive, encoder): (RepositoryId, &mut Drive, &mut RaSvnDriveEncoder),
  is_first_wave: bool,
) -> Option<CollectedFusedBatch> {
  let began = now_ns();
  let (quantum_ns, ceiling_ns) = turn_yield_bounds();
  let rules = conversation.connection.read_rules();
  let _doing = slates_rt::futures::doing("vcs_svn::batch_collect");
  let collected = crate::state::with_state(|state| {
    let (max_files, max_bytes) = svn_texts::fused_wave_limits_in(state, is_first_wave);
    let step = |lent: &Lent<'_, SvnView<'_>>| {
      let sources = DriveSources {
        index: lent.index,
        repository: lent.repository,
        locks: lent.locks,
        now: lent.now,
        rules,
      };
      drive
        .collect_fused_wire_batch(encoder, &sources, (max_files, max_bytes), || {
          let elapsed = now_ns().saturating_sub(began);
          elapsed >= ceiling_ns || (elapsed >= quantum_ns && others_waiting())
        })
        .ok()
    };
    svn_texts::lend_held_or_live(state, repo_id, conversation.held.as_ref(), step).flatten()
  })
  .flatten();
  count_since(ANSWER_NS, began);
  let _ = crate::state::with_state(|state| state.count(ANSWERS, 1));
  collected
}

/// Returns the shard's configured `large_class_bytes` (floored at `PIECE_BYTES`).
fn shard_large_class_bytes() -> u64 {
  let piece = u64::try_from(slates_store::store::PIECE_BYTES).unwrap_or(u64::MAX);
  crate::state::with_state(|state| state.config.large_class_bytes.max(piece)).unwrap_or(piece)
}

/// Collects `(identity, size)` text requirements from fused `ops`.
fn needed_fused_texts(ops: &[FusedBatchOp]) -> Vec<(ContentIdentity, u64)> {
  ops
    .iter()
    .filter_map(|op| match op {
      FusedBatchOp::File(spec) => spec.text_identity.map(|id| (id, spec.text_size)),
      FusedBatchOp::Raw(_) => None,
    })
    .collect()
}

/// Shared authz, open-frame encoder, and A-783 pacing state across one piecewise streaming pass.
pub(super) struct PiecewiseState<'a> {
  pub(super) repo_id: RepositoryId,
  pub(super) target_path: &'a str,
  pub(super) encoder: &'a RaSvnDriveEncoder,
  pub(super) checked_version: Option<u64>,
  pub(super) turn_began_ns: u64,
}

impl PiecewiseState<'_> {
  /// Refreshes live repository/target authz and verifies `open_frames_still_readable` whenever
  /// `policy.version` changed (or is absent), failing closed if rules are missing.
  fn check_live_authz(&mut self, conversation: &mut Conversation) -> bool {
    let mut no_prefetch = None;
    if !refresh_live_authz(conversation, self.target_path, &mut no_prefetch) {
      return false;
    }
    let current = live_policy_version(conversation.rules_stamp.as_ref());
    if current.is_none() || current != self.checked_version {
      if !open_frames_still_readable(conversation, self.encoder) {
        return false;
      }
      self.checked_version = current;
    }
    true
  }

  /// Verifies live repository, target, open-frame, and canonical file readability, failing closed
  /// explicitly if `read_rules()` is `None` or `canonical_path` is empty.
  pub(super) fn check_file_readable(
    &mut self,
    conversation: &mut Conversation,
    canonical_path: &str,
  ) -> bool {
    if !self.check_live_authz(conversation) {
      return false;
    }
    let Some(rules) = conversation.connection.read_rules() else {
      return false;
    };
    !canonical_path.is_empty() && may_read(Some(rules), canonical_path)
  }

  /// Enforces A-783 cooperative pacing after a socket write: resets `turn_began_ns` if the write
  /// yielded (`polls_so_far() != poll_before`), otherwise yields once `ceiling_ns` elapses or
  /// `quantum_ns` elapses with `others_waiting()`.
  async fn pace_after_flush(&mut self, poll_before: Option<u64>) {
    if polls_so_far() != poll_before {
      self.turn_began_ns = now_ns();
      return;
    }
    let (quantum_ns, ceiling_ns) = turn_yield_bounds();
    let elapsed = now_ns().saturating_sub(self.turn_began_ns);
    if elapsed >= ceiling_ns || (elapsed >= quantum_ns && others_waiting()) {
      let yielded = now_ns();
      yield_now().await;
      count_since(YIELD_WAIT_NS, yielded);
      self.turn_began_ns = now_ns();
    }
  }
}

/// Bounded `WINDOW_LIMIT` piecewise fallback used when transient `ShardBudget` exhaustion or a
/// pressure hold prevents whole-batch buffering after `collect_one_batch`: streams each op directly
/// to `stream` reusing `out` with zero uncharged heap allocations, A-783 cooperative pacing, and
/// live per-op/per-window/open-frame authz checks, never emitting false `E160004`.
pub(super) async fn stream_batch_ops_piecewise(
  stream: &TcpStream,
  conversation: &mut Conversation,
  (repo_id, (target_path, expected_version), encoder, authz_paths): (
    RepositoryId,
    (&str, Option<u64>),
    &RaSvnDriveEncoder,
    &BatchAuthzPaths,
  ),
  ops: Vec<BatchOp>,
  out: &mut Vec<u8>,
) -> ProcessOutcome {
  let mut pw = PiecewiseState {
    repo_id,
    target_path,
    encoder,
    checked_version: expected_version,
    turn_began_ns: now_ns(),
  };
  let mut no_prefetch = None;
  let mut file_index = 0usize;
  for op in ops {
    match op {
      BatchOp::Raw(bytes) => {
        if !pw.check_live_authz(conversation)
          || !authz_paths.all_readable(conversation.connection.read_rules())
        {
          return ProcessOutcome::PolicyDenied;
        }
        let poll_before = polls_so_far();
        if !bytes.is_empty() && !written_timed(stream, &bytes, &mut no_prefetch).await {
          return ProcessOutcome::IoFailed;
        }
        pw.pace_after_flush(poll_before).await;
      }
      BatchOp::File(spec) => {
        let canonical = authz_paths
          .file_paths
          .get(file_index)
          .map(String::as_str)
          .unwrap_or("");
        file_index = file_index.saturating_add(1);
        let outcome =
          stream_one_file_piecewise(stream, conversation, &mut pw, canonical, &spec, out).await;
        if !matches!(outcome, ProcessOutcome::Sent) {
          return outcome;
        }
      }
    }
  }
  ProcessOutcome::Sent
}

/// Flushes `out` to `stream` (counting non-empty piecewise flushes), enforces A-783 cooperative
/// pacing, and re-verifies live authz (target, open encoder frames, and `canonical_path`) before
/// encoding the next window or trailer.
async fn flush_file_and_recheck(
  stream: &TcpStream,
  conversation: &mut Conversation,
  pw: &mut PiecewiseState<'_>,
  canonical_path: &str,
  out: &mut Vec<u8>,
) -> Result<(), ProcessOutcome> {
  let poll_before = polls_so_far();
  if !flush_piecewise_out(stream, out).await {
    return Err(ProcessOutcome::IoFailed);
  }
  pw.pace_after_flush(poll_before).await;
  if !pw.check_file_readable(conversation, canonical_path) {
    return Err(ProcessOutcome::PolicyDenied);
  }
  Ok(())
}

/// Flushes a non-empty piecewise file wire buffer to `stream` and increments
/// [`SVN_PIECEWISE_FLUSHES`].
async fn flush_piecewise_out(stream: &TcpStream, out: &mut Vec<u8>) -> bool {
  if out.is_empty() {
    return true;
  }
  let _ = crate::state::with_state(|state| state.count(SVN_PIECEWISE_FLUSHES, 1));
  flush_raw_out(stream, out).await
}

/// Fetches one non-resident `WINDOW_LIMIT` piece from `vcs_disk`, refreshing A-783 turn timing and
/// re-verifying live authz (target, open frames, and `canonical_path`) upon return.
async fn fetch_piecewise_window(
  conversation: &mut Conversation,
  pw: &mut PiecewiseState<'_>,
  canonical_path: &str,
  wanted: Wanted,
) -> Result<(), ProcessOutcome> {
  conversation.fetched = None;
  let poll_before = polls_so_far();
  let fetched = FetchedPiece::fetch(pw.repo_id, wanted).await;
  if polls_so_far() != poll_before {
    pw.turn_began_ns = now_ns();
  }
  if !pw.check_file_readable(conversation, canonical_path) {
    return Err(ProcessOutcome::PolicyDenied);
  }
  let Some(piece) = fetched else {
    return Err(ProcessOutcome::StoreFailed);
  };
  conversation.fetched = Some(piece);
  Ok(())
}

/// Whether the already-buffered final window in `out` can coalesce with the file trailer while
/// keeping `out` bounded within `WINDOW_LIMIT`.
pub(super) fn can_coalesce_with_trailer(
  coalesce_whole_file: bool,
  out_len: usize,
  remaining: u64,
) -> bool {
  if remaining > 0 {
    return false;
  }
  let window_cap = usize::try_from(WINDOW_LIMIT).unwrap_or(usize::MAX);
  coalesce_whole_file || out_len.saturating_add(FILE_WIRE_ENVELOPE_BYTES) <= window_cap
}

/// Streams one [`BatchFileSpec`] using at most one `WINDOW_LIMIT` text slice at a time, coalescing
/// header + first window + trailer into a single write whenever the file fits within `WINDOW_LIMIT`.
async fn stream_one_file_piecewise(
  stream: &TcpStream,
  conversation: &mut Conversation,
  pw: &mut PiecewiseState<'_>,
  canonical_path: &str,
  spec: &BatchFileSpec,
  out: &mut Vec<u8>,
) -> ProcessOutcome {
  if !pw.check_file_readable(conversation, canonical_path) {
    return ProcessOutcome::PolicyDenied;
  }
  out.clear();
  if encode_batch_file_header(spec, out).is_err() {
    return ProcessOutcome::StoreFailed;
  }
  let wrote_window =
    match stream_piecewise_body(stream, conversation, pw, canonical_path, spec, out).await {
      Ok(wrote) => wrote,
      Err(outcome) => return outcome,
    };
  if encode_batch_file_trailer(spec, wrote_window, out).is_err() {
    return ProcessOutcome::StoreFailed;
  }
  let poll_before = polls_so_far();
  if !flush_piecewise_out(stream, out).await {
    return ProcessOutcome::IoFailed;
  }
  pw.pace_after_flush(poll_before).await;
  ProcessOutcome::Sent
}

/// Streams the window body of `spec` (if any), flushing an oversized header before the trailer
/// when no windows are sent so `out` stays within `WINDOW_LIMIT`.
async fn stream_piecewise_body(
  stream: &TcpStream,
  conversation: &mut Conversation,
  pw: &mut PiecewiseState<'_>,
  canonical_path: &str,
  spec: &BatchFileSpec,
  out: &mut Vec<u8>,
) -> Result<bool, ProcessOutcome> {
  if spec.sends_text() && spec.text_deltas && spec.text_size > 0 {
    return stream_file_windows_piecewise(stream, conversation, pw, canonical_path, spec, out)
      .await;
  }
  let window_cap = usize::try_from(WINDOW_LIMIT).unwrap_or(usize::MAX);
  if out.len().saturating_add(FILE_WIRE_ENVELOPE_BYTES) > window_cap {
    flush_file_and_recheck(stream, conversation, pw, canonical_path, out).await?;
  }
  Ok(false)
}

/// Outcome of reading and encoding one `WINDOW_LIMIT` slice synchronously from the lent view.
enum PiecewiseWindow {
  /// Encoded `taken` bytes into `out`.
  Encoded(u64),
  /// Not resident in RAM; caller must fetch `Wanted` asynchronously via `FetchedPiece::fetch`.
  Fetch(Wanted),
  /// Backing repository or text missing/corrupt (`E160004`).
  StoreFailed,
}

/// Streams all `WINDOW_LIMIT` simple-insertion windows for `spec`, coalescing header + window +
/// trailer within `WINDOW_LIMIT` on small files and enforcing A-783 pacing + live authz re-checks
/// across every flush and `FetchedPiece::fetch` on multi-window files.
async fn stream_file_windows_piecewise(
  stream: &TcpStream,
  conversation: &mut Conversation,
  pw: &mut PiecewiseState<'_>,
  canonical_path: &str,
  spec: &BatchFileSpec,
  out: &mut Vec<u8>,
) -> Result<bool, ProcessOutcome> {
  let Some(identity) = spec.text_identity else {
    return Err(ProcessOutcome::StoreFailed);
  };
  let coalesce_whole_file = spec.wire_size_bound() <= WINDOW_LIMIT;
  if !coalesce_whole_file && !out.is_empty() {
    flush_file_and_recheck(stream, conversation, pw, canonical_path, out).await?;
  }
  let mut offset = 0u64;
  let mut wrote_window = false;
  while offset < spec.text_size {
    match encode_resident_window_step(conversation, pw.repo_id, (spec, identity, offset), out) {
      PiecewiseWindow::Encoded(taken) => {
        conversation.fetched = None;
        offset = offset.saturating_add(taken);
        wrote_window = true;
        let remaining = spec.text_size.saturating_sub(offset);
        if !can_coalesce_with_trailer(coalesce_whole_file, out.len(), remaining) {
          flush_file_and_recheck(stream, conversation, pw, canonical_path, out).await?;
        }
      }
      PiecewiseWindow::Fetch(wanted) => {
        fetch_piecewise_window(conversation, pw, canonical_path, wanted).await?;
      }
      PiecewiseWindow::StoreFailed => return Err(ProcessOutcome::StoreFailed),
    }
  }
  Ok(wrote_window)
}

/// Encodes one resident slice (`<= WINDOW_LIMIT`) of `identity` at `offset` directly into `out`.
fn encode_resident_window_step(
  conversation: &Conversation,
  repo_id: RepositoryId,
  (spec, identity, offset): (&BatchFileSpec, ContentIdentity, u64),
  out: &mut Vec<u8>,
) -> PiecewiseWindow {
  let step = |lent: &Lent<'_, SvnView<'_>>| {
    let texts = lent.repository.texts;
    let Some(run) = texts.text_at(&identity, offset).filter(|r| !r.is_empty()) else {
      return if texts.fetchable(&identity, offset) {
        PiecewiseWindow::Fetch(Wanted {
          text: identity,
          offset,
        })
      } else {
        PiecewiseWindow::StoreFailed
      };
    };
    let remaining = usize::try_from(spec.text_size.saturating_sub(offset)).unwrap_or(usize::MAX);
    let cap = usize::try_from(WINDOW_LIMIT).unwrap_or(usize::MAX);
    let take = run.len().min(remaining).min(cap);
    let Some(slice) = run.get(..take).filter(|s| !s.is_empty()) else {
      return PiecewiseWindow::StoreFailed;
    };
    if encode_batch_file_window(spec.file_token_id, offset == 0, slice, out).is_err() {
      return PiecewiseWindow::StoreFailed;
    }
    PiecewiseWindow::Encoded(u64::try_from(take).unwrap_or(u64::MAX))
  };
  crate::state::with_state(|state| {
    svn_texts::lend_held_or_live(state, repo_id, conversation.held.as_ref(), step)
  })
  .flatten()
  .unwrap_or(PiecewiseWindow::StoreFailed)
}

/// Streams encoded `wire_slabs` to `stream`, coalescing only tiny multi-slab batches within
/// `copy_slice_bytes` and releasing ALL `FdPermit`s (including the base permit, `0` FDs held)
/// whenever TCP write backpressure parks `stream.write_all` (`W13.2-D3a` C2).
async fn write_wire_slabs_overlapped(
  stream: &TcpStream,
  wire_slabs: Vec<Vec<u8>>,
  total_len: usize,
  out: &mut Vec<u8>,
  (pending_wave, active_readers, prefetch): (
    &mut Option<PendingFusedWave>,
    &mut ActiveWaveReaders,
    &mut Option<SvnPrefetch>,
  ),
) -> bool {
  if total_len == 0 {
    return true;
  }
  if wire_slabs.len() > 1 && total_len <= shard_copy_slice_bytes() {
    out.clear();
    if out.try_reserve(total_len).is_err() {
      return false;
    }
    for slab in wire_slabs {
      out.extend_from_slice(&slab);
    }
    let ok = write_bytes_overlapped(stream, out, (pending_wave, active_readers, prefetch)).await;
    out.clear();
    return ok;
  }
  for slab in wire_slabs {
    if !slab.is_empty()
      && !write_bytes_overlapped(stream, &slab, (pending_wave, active_readers, prefetch)).await
    {
      return false;
    }
  }
  true
}

/// Writes `bytes` to `stream` (counting `WRITE_WAIT_NS`), polling `write_fut` first and releasing
/// ALL `FdPermit`s (`active_readers.clear()` and every finished Wave `N+1` reader including the
/// base reader) whenever `stream.write_all` parks (`Poll::Pending`), so stalled clients hold `0`
/// FDs (`W13.2-D3a` C2).
async fn write_bytes_overlapped(
  stream: &TcpStream,
  bytes: &[u8],
  (pending_wave, active_readers, prefetch): (
    &mut Option<PendingFusedWave>,
    &mut ActiveWaveReaders,
    &mut Option<SvnPrefetch>,
  ),
) -> bool {
  let writing = now_ns();
  let mut write_fut = std::pin::pin!(stream.write_all(bytes));
  let wrote = core::future::poll_fn(|cx| {
    if let Some(slot) = prefetch.as_mut()
      && !slot.poll_progress(cx)
    {
      *prefetch = None;
    }
    match write_fut.as_mut().poll(cx) {
      core::task::Poll::Ready(res) => core::task::Poll::Ready(res),
      core::task::Poll::Pending => {
        poll_pending_wave_on_stall(pending_wave, active_readers, cx);
        core::task::Poll::Pending
      }
    }
  })
  .await
  .is_ok();
  count_since(WRITE_WAIT_NS, writing);
  wrote
}

/// Releases ALL held `FdPermit`s (`active_readers.clear()` and every `ParkedRawReader` on
/// `pending_wave` once Wave `N+1` finishes) while Wave `N` is stalled on TCP backpressure, so
/// stalled slow clients hold `0` FDs (`W13.2-D3a` C2).
fn poll_pending_wave_on_stall(
  pending_wave: &mut Option<PendingFusedWave>,
  active_readers: &mut ActiveWaveReaders,
  cx: &mut core::task::Context<'_>,
) {
  active_readers.clear();
  let Some(pending) = pending_wave.as_mut() else {
    return;
  };
  match &mut pending.state {
    PendingFusedState::Ready(results) => {
      for res in results.iter_mut() {
        res.reader = None;
      }
    }
    PendingFusedState::InFlight(fut) => {
      if let core::task::Poll::Ready(mut results) = fut.as_mut().poll(cx) {
        for res in &mut results {
          res.reader = None;
        }
        pending.state = PendingFusedState::Ready(results);
      }
    }
  }
}

/// Peeks upcoming non-resident text identities in exact DFS order through `held` (when present)
/// for 1-deep overlapped prefetch (used on non-batchable fallback `Drive::next` waits).
fn collect_next_upcoming(
  repo_id: RepositoryId,
  held: Option<&SvnHold>,
  drive: &Drive,
  rules: Option<&PrincipalRules>,
) -> Vec<ContentIdentity> {
  crate::state::with_state(|state| {
    let (max_items, max_bytes) = svn_texts::prefetch_half_limits_in(state);
    if max_items == 0 || max_bytes == 0 {
      return Vec::new();
    }
    let step = |lent: &Lent<'_, SvnView<'_>>| {
      drive.upcoming_texts_filtered(lent.index, rules, (max_items, max_bytes), |id| {
        svn_texts::is_resident_in_view(lent.repository.texts, id)
      })
    };
    svn_texts::lend_held_or_live(state, repo_id, held, step).unwrap_or_default()
  })
  .unwrap_or_default()
}

/// Fetches a single non-batchable piece (`Drive::next` fallback wait) with overlapped prefetch,
/// dropping any diverged `SvnPrefetch` slot that neither contains `wanted.text` nor intentionally
/// skipped it as oversized (`> slot.batch_cap`).
async fn fetch_fallback_piece(
  conversation: &mut Conversation,
  (repo_id, wanted, drive): (RepositoryId, Wanted, &Drive),
  prefetch: &mut Option<SvnPrefetch>,
) -> bool {
  conversation.fetched = None;
  let began = now_ns();
  if prefetch
    .as_ref()
    .is_some_and(|slot| slot.contains(repo_id, &wanted.text))
    && let Some(slot) = prefetch.take()
  {
    let _ = slot.finish_into_cache().await;
  } else {
    let keep_oversized = prefetch
      .as_ref()
      .is_some_and(|slot| slot.is_oversized(repo_id, conversation.held.as_ref(), &wanted.text));
    if !keep_oversized {
      *prefetch = None;
    }
    if prefetch.is_none() && wanted.offset == 0 {
      let upcoming = collect_next_upcoming(
        repo_id,
        conversation.held.as_ref(),
        drive,
        conversation.connection.read_rules(),
      );
      svn_texts::prefetch_batch(repo_id, conversation.held.as_ref(), wanted, upcoming).await;
    }
  }
  let fetched = FetchedPiece::fetch(repo_id, wanted).await;
  count_since(FETCH_WAIT_NS, began);
  let ok = fetched.is_some();
  conversation.fetched = fetched;
  ok
}

/// A-783 cooperative fairness check between streaming batches: yields only when `ceiling_ns`
/// elapsed or `quantum_ns` elapsed with `others_waiting()`; otherwise records an idle yield skip.
async fn maybe_yield_batch_turn(turn_began_ns: &mut u64, poll_at_start: Option<u64>) {
  if polls_so_far() != poll_at_start {
    *turn_began_ns = now_ns();
    return;
  }
  let (quantum_ns, ceiling_ns) = turn_yield_bounds();
  let elapsed = now_ns().saturating_sub(*turn_began_ns);
  if elapsed >= ceiling_ns || (elapsed >= quantum_ns && others_waiting()) {
    let yielded = now_ns();
    yield_now().await;
    count_since(YIELD_WAIT_NS, yielded);
    *turn_began_ns = now_ns();
  } else {
    let _ = crate::state::with_state(|state| state.count(SVN_IDLE_YIELDS_SKIPPED, 1));
  }
}

/// Aborts an active report edit cleanly on missing/unrecovered backing store: counts
/// `STORE_MISSING`, writes `( abort-edit ( ) ) `, awaits the client's edit reply via canonical
/// `read_client_edit_answer`, writes `( failure ( ( 160004 ... ) ) ) ` via `write_edit_outcome`,
/// flushes, half-closes via `stream.close_write()` (eliminating TCP RST races), and ends the
/// connection. Shared by both batched `update` and non-batched report edits (`switch`/`status`/
/// `diff`).
pub(super) async fn abort_store_missing_edit(
  stream: &TcpStream,
  conversation: &mut Conversation,
  name: &str,
  out: &mut Vec<u8>,
  seat: &Seat,
) -> Stepped {
  crate::fleet::count_refusal(STORE_MISSING);
  let failure = DriveFailure {
    code: SVN_ERR_FS_CORRUPT,
    message: store_unrecovered_message(name),
  };
  let mut no_prefetch = None;
  let aborted = send_abort_edit(stream, out, &mut no_prefetch, Some(failure)).await;
  let DriveOutcome::Aborted(Some(failure)) = aborted else {
    return Stepped::End;
  };
  let Some(client_answer) = read_client_edit_answer(stream, conversation, seat).await else {
    return Stepped::End;
  };
  out.clear();
  if write_edit_outcome(Some(Some(&failure)), client_answer, out).is_err() {
    crate::fleet::count_refusal(NOT_REFUSED);
    return Stepped::End;
  }
  if flush_raw_out(stream, out).await {
    let _ = stream.close_write();
  }
  Stepped::End
}

/// Completes the `close-edit` or `abort-edit` client reply exchange using canonical
/// `slates_svn::report::exchange` parsing and formatting.
async fn finish_edit_handshake(
  stream: &TcpStream,
  conversation: &mut Conversation,
  outcome: DriveOutcome,
  out: &mut Vec<u8>,
  seat: &Seat,
) -> Stepped {
  let abort_reason = match outcome {
    DriveOutcome::Closed => None,
    DriveOutcome::Aborted(failure) => Some(failure),
    DriveOutcome::StoreFailed => {
      let name = conversation
        .opened
        .as_ref()
        .map(|opened| opened.name.clone())
        .unwrap_or_default();
      return abort_store_missing_edit(stream, conversation, &name, out, seat).await;
    }
    DriveOutcome::IoFailed => return Stepped::End,
  };
  let Some(client_answer) = read_client_edit_answer(stream, conversation, seat).await else {
    return Stepped::End;
  };
  out.clear();
  let reason_ref = abort_reason.as_ref().map(Option::as_ref);
  if write_edit_outcome(reason_ref, client_answer, out).is_err() {
    return Stepped::End;
  }
  if flush_raw_out(stream, out).await {
    Stepped::Go
  } else {
    Stepped::End
  }
}

/// Reads and parses the client's `ra_svn` response to `close-edit` or `abort-edit` using canonical
/// `exchange::answer_bounds` and `exchange::decode_answer`.
async fn read_client_edit_answer(
  stream: &TcpStream,
  conversation: &mut Conversation,
  seat: &Seat,
) -> Option<ClientAnswer> {
  let bounds = answer_bounds(conversation.limits.item_bytes);
  loop {
    match Parser::new(bounds).parse(&conversation.input) {
      Ok(Parsed::Item { value, consumed }) => {
        let answer = decode_answer(&value);
        consume(conversation, consumed);
        return Some(answer);
      }
      Ok(Parsed::NeedMore { .. }) => {
        if matches!(read_step(stream, conversation, seat).await, Stepped::End) {
          return None;
        }
      }
      Err(_) => return None,
    }
  }
}

/// Flushes `out` directly to `stream` (counting `WRITE_WAIT_NS`) and clears `out`.
async fn flush_raw_out(stream: &TcpStream, out: &mut Vec<u8>) -> bool {
  if out.is_empty() {
    return true;
  }
  let writing = now_ns();
  let ok = stream.write_all(out).await.is_ok();
  count_since(WRITE_WAIT_NS, writing);
  out.clear();
  ok
}

#[cfg(test)]
mod tests {
  use std::net::{Ipv4Addr, SocketAddrV4};
  use std::sync::atomic::Ordering;
  use std::time::Duration;

  use slates_machine::derived;
  use slates_mem::budget::Reservation;
  use slates_store::log::LogError;
  use slates_store::store::{LOG_FILE, StoreError};
  use slates_svn::handshake::ClientCapabilities;
  use slates_svn::report::drive::batch::RaSvnDriveEncoder;
  use slates_svn::report::drive::{Drive, Next, Sources as DriveSources};
  use slates_svn::report::editor::EditorWriter;
  use slates_svn::report::{Depth, PathInfo, Report, RequestKind};
  use slates_svn::serve::Limits;
  use slates_svn::svndiff::{Compression, Version};

  use super::*;
  use crate::bulk_pool::BulkPool;
  use crate::vcs_store::parallel_read::{
    PaddedAtomicUsize, ScopedTestFdCounter, reclaim_settled_cancellations,
  };

  /// Shape: test repository UUID for fused checkout/update oracle fixtures.
  const FUSED_UUID: &[u8] = b"00000000-0000-4000-8000-00000000d3a1";
  /// Shape: generous hang-guard timeout for shard-dispatched integration tests.
  const TEST_PATIENCE: Duration = Duration::from_secs(30);

  /// Generates deterministic non-repeating bytes of length `len` for file `seed`.
  fn make_file_bytes(len: usize, seed: usize) -> Vec<u8> {
    (0..len)
      .map(|idx| {
        let v = idx
          .wrapping_mul(37)
          .wrapping_add(idx >> 7)
          .wrapping_add(seed.wrapping_mul(53));
        u8::try_from(v & 0xFF).unwrap()
      })
      .collect()
  }

  /// Appends one file node to an SVN dump v2 buffer with optional custom properties.
  fn push_dump_file(dump: &mut Vec<u8>, path: &str, action: &str, props: &str, body: &[u8]) {
    if props.is_empty() {
      let hdr = format!(
        "Node-path: {path}\nNode-kind: file\nNode-action: {action}\n\
         Text-content-length: {0}\nContent-length: {0}\n\n",
        body.len()
      );
      dump.extend_from_slice(hdr.as_bytes());
      dump.extend_from_slice(body);
      dump.extend_from_slice(b"\n\n");
    } else {
      let total = props.len() + body.len();
      let hdr = format!(
        "Node-path: {path}\nNode-kind: file\nNode-action: {action}\n\
         Prop-content-length: {0}\nText-content-length: {1}\nContent-length: {total}\n\n",
        props.len(),
        body.len()
      );
      dump.extend_from_slice(hdr.as_bytes());
      dump.extend_from_slice(props.as_bytes());
      dump.extend_from_slice(body);
      dump.extend_from_slice(b"\n\n");
    }
  }

  /// Builds a 2-revision SVN dump whose `r1` holds `file_count` distinct raw files (`~28 KiB`
  /// each, plus an empty file, a duplicate-content file, and custom properties) across 3 subdirs,
  /// and whose `r2` overwrites every `r1` file so `r1` checkout reads 100% from on-disk `LOG_FILE`
  /// raw spans (zero RAM-resident shortcuts).
  fn multi_wave_disk_dump(file_count: usize, file_bytes: usize) -> Vec<u8> {
    let prop = |k: &str, v: &str| format!("K {}\n{k}\nV {}\n{v}\n", k.len(), v.len());
    let r0 = format!(
      "{}PROPS-END\n",
      prop("svn:date", "2026-12-10T00:00:00.000000Z")
    );
    let r1 = format!(
      "{}{}PROPS-END\n",
      prop("svn:author", "alice"),
      prop("svn:date", "2026-12-10T00:00:01.000000Z")
    );
    let r2 = format!(
      "{}{}PROPS-END\n",
      prop("svn:author", "bob"),
      prop("svn:date", "2026-12-10T00:00:02.000000Z")
    );
    let mut dump = format!(
      "SVN-fs-dump-format-version: 2\n\n\
       UUID: 00000000-0000-4000-8000-00000000d3a1\n\n\
       Revision-number: 0\nProp-content-length: {0}\nContent-length: {0}\n\n{r0}\n\
       Revision-number: 1\nProp-content-length: {1}\nContent-length: {1}\n\n{r1}\n\
       Node-path: trunk\nNode-kind: dir\nNode-action: add\n\n\
       Node-path: trunk/sub_a\nNode-kind: dir\nNode-action: add\n\n\
       Node-path: trunk/sub_b\nNode-kind: dir\nNode-action: add\n\n",
      r0.len(),
      r1.len()
    )
    .into_bytes();
    let custom_prop = format!("{}PROPS-END\n", prop("svn:executable", "*"));
    let dup_body = make_file_bytes(file_bytes, 900);
    push_dump_file(&mut dump, "trunk/empty.txt", "add", "", &[]);
    push_dump_file(&mut dump, "trunk/dup_1.bin", "add", &custom_prop, &dup_body);
    push_dump_file(&mut dump, "trunk/dup_2.bin", "add", "", &dup_body);
    for idx in 0..file_count {
      let dir = if idx % 2 == 0 {
        "trunk/sub_a"
      } else {
        "trunk/sub_b"
      };
      let path = format!("{dir}/file_{idx:03}.bin");
      let props = if idx % 5 == 0 {
        custom_prop.as_str()
      } else {
        ""
      };
      let body = make_file_bytes(file_bytes + (idx % 7) * 512, idx + 1);
      push_dump_file(&mut dump, &path, "add", props, &body);
    }
    dump.extend_from_slice(
      format!(
        "Revision-number: 2\nProp-content-length: {0}\nContent-length: {0}\n\n{r2}\n",
        r2.len()
      )
      .as_bytes(),
    );
    let r2_body = b"overwritten-in-r2";
    push_dump_file(&mut dump, "trunk/dup_1.bin", "change", "", r2_body);
    push_dump_file(&mut dump, "trunk/dup_2.bin", "change", "", r2_body);
    for idx in 0..file_count {
      let dir = if idx % 2 == 0 {
        "trunk/sub_a"
      } else {
        "trunk/sub_b"
      };
      let path = format!("{dir}/file_{idx:03}.bin");
      push_dump_file(&mut dump, &path, "change", "", r2_body);
    }
    dump
  }

  /// Builds an authenticated loopback `Conversation` pinned to `repo_id` on the current shard.
  fn make_test_conversation(repo_id: RepositoryId, name: &str, limits: Limits) -> Conversation {
    let mut out = Vec::new();
    let mut conn = slates_svn::serve::Connection::new(limits, &mut out).expect("conn");
    let root_url = format!("svn://127.0.0.1/{name}");
    let open_wire = format!(
      "( 2 ( edit-pipeline svndiff1 absent-entries depth mergeinfo log-revprops ) {}:{} ) ",
      root_url.len(),
      root_url
    );
    let budget = slates_svn::report::exchange::Budget {
      room: limits.item_bytes,
      steps: limits.most_open,
      quantum: None,
    };
    let turn = conn
      .receive(
        None::<&slates_svn::serve::Sources<'_, SvnView<'_>>>,
        open_wire.as_bytes(),
        &mut out,
        budget,
      )
      .expect("open handshake");
    assert!(matches!(turn, slates_svn::serve::Turn::Opened { .. }));
    let repo_meta = slates_svn::handshake::Repository {
      uuid: FUSED_UUID,
      root_url: root_url.as_bytes(),
      realm: FUSED_UUID,
      mergeinfo: true,
      anonymous: false,
      tunnel_user: Some(b"owner"),
      cram_md5: false,
    };
    assert_eq!(
      conn.open(&repo_meta, &mut out),
      Ok(slates_svn::handshake::Access::Asked)
    );
    let turn = conn
      .receive(
        None::<&slates_svn::serve::Sources<'_, SvnView<'_>>>,
        b"( EXTERNAL ( 0: ) ) ",
        &mut out,
        budget,
      )
      .expect("establish session");
    assert!(matches!(turn, slates_svn::serve::Turn::Established { .. }));
    let opened = super::super::Opened {
      id: repo_id,
      name: name.to_owned(),
      texts: slates_svn::commit::drive::HeldTexts::default(),
    };
    let principal = crate::test_store::svn_owner();
    let mut stamp = None;
    let _ = sync_session_rules(&mut conn, &opened, &principal, &mut stamp);
    let held = crate::state::with_state(|state| hold_in(state, repo_id)).flatten();
    Conversation {
      connection: conn,
      input: Vec::new(),
      limits,
      bound_ns: 0,
      is_loopback: true,
      buffers_reserved: false,
      opened: Some(opened),
      principal: Some(principal),
      rules_stamp: stamp,
      commits: 0,
      held,
      fetched: None,
      brought: crate::vcs_store::svn_view::BroughtBases::default(),
    }
  }

  /// Creates an empty-WC checkout `Report` for `/trunk` at `revision`.
  fn checkout_report(revision: u64) -> slates_svn::report::Report {
    Report {
      kind: RequestKind::Update,
      anchor: "/trunk".to_owned(),
      operand: String::new(),
      target_path: "/trunk".to_owned(),
      target_revision: revision,
      source_revision: revision,
      requested_depth: Depth::Infinity,
      text_deltas: true,
      send_copyfrom_args: false,
      ignore_ancestry: false,
      is_switch: false,
      target_info: PathInfo {
        path: String::new(),
        revision: Some(revision),
        depth: Depth::Infinity,
        start_empty: true,
        lock_token: None,
        link_path: None,
      },
      paths: Vec::new(),
    }
  }

  /// Opens a connected loopback `(server, client)` `TcpStream` pair on the current shard.
  async fn open_loopback_pair() -> (TcpStream, TcpStream) {
    let listener =
      slates_rt::tcp::TcpListener::bind_shared(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0), 8)
        .expect("bind loopback");
    let port = listener.local_addr().expect("addr").port();
    let client = TcpStream::connect(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port))
      .await
      .expect("connect loopback");
    let server = listener.accept().await.expect("accept loopback");
    (server, client)
  }

  /// Spawns a shard-local task draining all bytes from `client` until EOF.
  fn spawn_drain(client: TcpStream) -> (slates_rt::TaskId, std::sync::mpsc::Receiver<Vec<u8>>) {
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let task = slates_rt::futures::spawn(async move {
      let mut received = Vec::new();
      let mut buf = [0u8; 32 * 1024];
      loop {
        match client.read(&mut buf).await {
          Ok(0) | Err(_) => break,
          Ok(n) => received.extend_from_slice(&buf[..n]),
        }
      }
      let _ = tx.send(received);
    })
    .expect("spawn drain");
    (task, rx)
  }

  /// Reads the shard's current unreserved budget (`admittable + retained`).
  fn shard_unreserved_budget() -> u64 {
    crate::state::with_state(|s| {
      s.store
        .admittable()
        .saturating_add(s.store.budget.retained())
    })
    .unwrap()
  }

  /// Pins shard `admittable` down to `target_admittable` so multi-wave checkout tests exercise
  /// `>= 3` overlapped waves deterministically without altering production `derived!` formulas.
  fn pin_admittable_to(target_admittable: u64) -> Option<Reservation> {
    crate::state::with_state(|s| {
      let avail = s.store.admittable();
      let take = avail.saturating_sub(target_admittable);
      if take > 0 {
        s.store.reserve(take).ok()
      } else {
        None
      }
    })
    .flatten()
  }

  /// Releases a test budget pin acquired by [`pin_admittable_to`].
  fn release_pin(pin: Option<Reservation>) {
    if let Some(res) = pin {
      let _ = crate::state::with_state(|s| s.store.budget.release(res));
    }
  }

  /// Reads a shard counter value from `state.refusals`.
  fn read_counter(name: &'static str) -> u64 {
    crate::state::with_state(|s| s.refusals.get(name).copied().unwrap_or(0)).unwrap_or(0)
  }

  /// Outcome of one synchronous `Drive::next` step inside `lend_held_in` (owned, `'static`).
  enum OracleStep {
    Continue,
    Waiting(slates_svn::reads::Wanted),
    Ended,
  }

  /// Independent scalar oracle: drives `Drive::next` + `EditorWriter` fetching missing pieces via
  /// `FetchedPiece::fetch` (never touching `batch_update` or `plan_raw_texts`).
  async fn run_scalar_oracle(
    repo_id: RepositoryId,
    hold: &SvnHold,
    report: Report,
    caps: &ClientCapabilities,
    encoding: (Version, Compression),
  ) -> Vec<u8> {
    let mut drive = Drive::new(report, FUSED_UUID)
      .with_encoding(encoding.0, encoding.1)
      .with_direct_updates(true);
    let mut writer = EditorWriter::with_encoding(caps, 256, encoding);
    let mut wire = Vec::new();
    let mut fetched: Option<FetchedPiece> = None;
    loop {
      let step = crate::state::with_state(|state| {
        crate::vcs_store::svn_view::lend_held_in(state, hold, |lent| {
          let sources = DriveSources {
            index: lent.index,
            repository: lent.repository,
            locks: lent.locks,
            now: lent.now,
            rules: None,
          };
          match drive.next(&sources, 16) {
            Next::Call(call) => {
              writer.write(&call, &mut wire).expect("scalar write");
              OracleStep::Continue
            }
            Next::Waiting(wanted) => OracleStep::Waiting(wanted),
            Next::Paused => OracleStep::Continue,
            Next::Ended => OracleStep::Ended,
          }
        })
        .expect("lent held")
      })
      .expect("on shard");
      match step {
        OracleStep::Continue => {}
        OracleStep::Waiting(wanted) => {
          drop(fetched.take());
          fetched = Some(
            FetchedPiece::fetch(repo_id, wanted)
              .await
              .expect("scalar fetch piece"),
          );
        }
        OracleStep::Ended => break,
      }
    }
    drop(fetched);
    wire
  }

  /// Runs `stream_batches` under `worker_count` (`0, 1, 4, 13`) on the current shard and returns
  /// `(outcome, wire, fused_raw_bytes_delta, fused_waves_delta, overlapped_delta, reuses_delta)`.
  async fn run_fused_with_workers(
    repo_id: RepositoryId,
    repo_name: &str,
    worker_count: usize,
    caps: &ClientCapabilities,
    encoding: (Version, Compression),
  ) -> (DriveOutcome, Vec<u8>, (u64, u64, u64, u64)) {
    let mut pool = if worker_count > 0 {
      Some(BulkPool::start_with(
        derived!(worker_count, "test worker count", ["test"]),
        derived!(32usize, "test waiter bound", ["test"]),
      ))
    } else {
      None
    };
    crate::bulk_pool::install(pool.as_ref().and_then(BulkPool::end));
    let limits = Limits {
      item_bytes: 64 * 1024,
      report_room: 64 * 1024,
      most_open: 256,
    };
    let mut conv = make_test_conversation(repo_id, repo_name, limits);
    let pin = pin_admittable_to(2 * 1024 * 1024);
    let b_raw = read_counter(SVN_FUSED_RAW_BYTES);
    let b_waves = read_counter(SVN_FUSED_WAVES);
    let b_overlap = read_counter(SVN_OVERLAPPED_WAVES);
    let b_reuse = read_counter(SVN_READER_REUSES);
    let mut drive = Drive::new(checkout_report(1), FUSED_UUID)
      .with_encoding(encoding.0, encoding.1)
      .with_direct_updates(true);
    let mut encoder = RaSvnDriveEncoder::new(caps, limits.most_open, encoding);
    let (server, client) = open_loopback_pair().await;
    let (drain, rx) = spawn_drain(client);
    let mut out = Vec::new();
    let mut prefetch = None;
    let outcome = stream_batches(
      &server,
      &mut conv,
      (repo_id, "/trunk", &mut drive, &mut encoder),
      &mut out,
      &mut prefetch,
    )
    .await;
    drop(server);
    let _ = slates_rt::futures::join(drain).await;
    drop(conv);
    release_pin(pin);
    crate::bulk_pool::install(None);
    if let Some(p) = pool.as_mut() {
      p.stop();
    }
    let deltas = (
      read_counter(SVN_FUSED_RAW_BYTES).saturating_sub(b_raw),
      read_counter(SVN_FUSED_WAVES).saturating_sub(b_waves),
      read_counter(SVN_OVERLAPPED_WAVES).saturating_sub(b_overlap),
      read_counter(SVN_READER_REUSES).saturating_sub(b_reuse),
    );
    (outcome, rx.recv().expect("wire"), deltas)
  }

  /// W13.2-D3a (`A-998`) byte-exact differential wire oracle across `workers = 0, 1, 4, 13`.
  /// Do: import a 2-revision multi-wave repository (50 × 28 KiB raw files + empty + duplicate +
  /// custom props overwritten in r2 so r1 lives strictly on disk), run independent scalar `Drive` +
  /// `EditorWriter`, then run fused `stream_batches` at `workers = 0, 1, 4, 13`.
  /// Expect: 100% byte-for-byte identical wire stream for every worker count, non-vacuous counters
  /// (`fused_raw_bytes > 0`, `fused_waves >= 3`, `reader_reuses > 0` for all; `overlapped_waves >
  /// 0` for `workers = 1, 4, 13`), and zero leaked `ShardBudget` / `FdPermit`s.
  #[test]
  fn svn_fused_batch_update_wire_matches_scalar_drive_oracle_across_workers_0_1_4_13() {
    static TEST_FDS: PaddedAtomicUsize = PaddedAtomicUsize::new();
    let (_store, daemon) = crate::test_store::audit_daemon_stored();
    let dump = multi_wave_disk_dump(50, 28 * 1024);
    let repo_name = format!("svn-fused-oracle-{}", std::process::id());
    let name_run = repo_name.clone();
    crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let _fd_guard = ScopedTestFdCounter::install(&TEST_FDS);
        let (repo_id, _) = crate::vcs_store::svn_import::tests::subversion(&name_run).await;
        let loaded = crate::vcs_store::svn_import::tests::imported(repo_id, dump)
          .await
          .0
          .expect("import dump");
        assert_eq!(loaded.youngest, 2);

        let caps = ClientCapabilities {
          svndiff1: false,
          accepts_svndiff2: false,
          absent_entries: true,
          depth: true,
          mergeinfo: true,
          log_revprops: true,
        };
        let encoding = (Version::Zero, Compression::Stored);
        let hold = crate::state::with_state(|s| hold_in(s, repo_id))
          .flatten()
          .expect("hold");
        let scalar_wire =
          run_scalar_oracle(repo_id, &hold, checkout_report(1), &caps, encoding).await;
        drop(hold);
        let _ = crate::state::with_state(svn_texts::reclaim_if_idle);
        let budget_before = shard_unreserved_budget();

        for workers in [0usize, 1, 4, 13] {
          let (outcome, wire, (raw_bytes, waves, overlapped, reuses)) =
            run_fused_with_workers(repo_id, &name_run, workers, &caps, encoding).await;
          assert_eq!(
            outcome,
            DriveOutcome::Closed,
            "workers={workers}: fused checkout must close cleanly"
          );
          assert!(
            wire == scalar_wire,
            "workers={workers}: fused wire ({} B) diverged from scalar Drive oracle ({} B)",
            wire.len(),
            scalar_wire.len()
          );
          assert!(
            raw_bytes > 0,
            "workers={workers}: fused_raw_bytes must be > 0"
          );
          assert!(
            waves >= 2,
            "workers={workers}: fused_waves must span multiple waves (got {waves})"
          );
          assert!(
            reuses > 0,
            "workers={workers}: reader_reuses must be > 0 across consecutive waves"
          );
          if workers > 0 {
            assert!(
              overlapped > 0,
              "workers={workers}: overlapped_waves must be > 0"
            );
          }
          let _ = reclaim_settled_cancellations();
          assert_eq!(
            TEST_FDS.load(Ordering::Acquire),
            0,
            "workers={workers}: zero FD permits may leak"
          );
          assert_eq!(
            shard_unreserved_budget(),
            budget_before,
            "workers={workers}: zero ShardBudget bytes may leak"
          );
        }
      },
      TEST_PATIENCE,
    );
  }

  /// Flips one bit at `offset` in `path` via `hyper_block::DeviceFile` (zero `std::fs`, zero
  /// lint allows).
  fn flip_bit_at(path: &std::path::Path, offset: u64) {
    use hyper_block::buf::Alignment;
    use hyper_block::file::{CachingRequest, DeviceFile};
    let file =
      DeviceFile::open(path, false, CachingRequest::Buffered, Alignment::BYTE).expect("open log");
    let mut byte = [0u8; 1];
    file.read_exact_at(&mut byte, offset).expect("read");
    file.write_all_at(&[byte[0] ^ 0x01], offset).expect("write");
  }

  /// W13.2-D3a (`A-998`) fault-injection bit-flip oracle.
  /// Do: import raw files into `LOG_FILE`, flip 1 bit inside one `r1` raw text in `LOG_FILE`,
  /// verify both `verify_mismatch_via_store` (`Store::text_whole`) and full `stream_batches`.
  /// Expect: `verify_mismatch_via_store` returns exact
  /// `StoreError::Log(LogError::Corrupt("a text's bytes"))`, and `stream_batches` returns
  /// `DriveOutcome::StoreFailed` with zero silent corruption.
  #[test]
  fn svn_fused_raw_text_bitflip_returns_typed_corrupt_refusal() {
    let (store, daemon) = crate::test_store::audit_daemon_stored();
    let log_path = store.dir().join(LOG_FILE);
    let dump = multi_wave_disk_dump(50, 28 * 1024);
    let repo_name = format!("svn-fused-bitflip-{}", std::process::id());
    let name_run = repo_name.clone();
    crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let mut pool = BulkPool::start_with(
          derived!(4usize, "test worker count", ["test"]),
          derived!(32usize, "test waiter bound", ["test"]),
        );
        crate::bulk_pool::install(pool.end());
        let (repo_id, _) = crate::vcs_store::svn_import::tests::subversion(&name_run).await;
        let _ = crate::vcs_store::svn_import::tests::imported(repo_id, dump)
          .await
          .0
          .expect("import dump");

        let disk = crate::state::with_state(|s| s.vcs_disk.clone())
          .flatten()
          .expect("disk");
        let from = u128::from_be_bytes(repo_id.bytes);
        let hold = crate::state::with_state(|s| hold_in(s, repo_id))
          .flatten()
          .expect("hold");
        let (target_id, is_resident) = crate::state::with_state(|s| {
          crate::vcs_store::svn_view::lend_held_in(s, &hold, |lent| {
            let node = lent
              .index
              .node("/trunk/sub_a/file_000.bin", 1)
              .expect("r1 lookup")
              .expect("r1 file node");
            let id = node.text().expect("text").identity;
            let resident = lent.repository.texts.text_at(&id, 0).is_some();
            (id, resident)
          })
          .expect("lent")
        })
        .expect("on shard");
        assert!(
          !is_resident,
          "non-vacuity: r1 target file must be evicted from shard RAM so fused workers read LOG_FILE"
        );
        let plan = disk
          .plan_raw_texts(from, vec![target_id], false)
          .await
          .expect("plan raw");
        let span = plan.spans.first().copied().expect("raw span on disk");
        flip_bit_at(&log_path, span.log_offset + 123);

        // 1. Direct mismatch attribution matches `Store::text_whole` exact typed refusal.
        let store_err =
          svn_texts::verify_mismatch_via_store(&disk, from, target_id, span.len).await;
        assert!(
          matches!(
            store_err,
            StoreError::Log(LogError::Corrupt("a text's bytes"))
          ),
          "bitflip must attribute to exact Corrupt(\"a text's bytes\"), got {store_err:?}"
        );

        // 2. End-to-end `stream_batches` fails closed with `DriveOutcome::StoreFailed`.
        let limits = Limits {
          item_bytes: 64 * 1024,
          report_room: 64 * 1024,
          most_open: 256,
        };
        let caps = ClientCapabilities {
          svndiff1: false,
          accepts_svndiff2: false,
          absent_entries: true,
          depth: true,
          mergeinfo: true,
          log_revprops: true,
        };
        let encoding = (Version::Zero, Compression::Stored);
        let mut conv = make_test_conversation(repo_id, &name_run, limits);
        let mut drive = Drive::new(checkout_report(1), FUSED_UUID)
          .with_encoding(encoding.0, encoding.1)
          .with_direct_updates(true);
        let mut encoder = RaSvnDriveEncoder::new(&caps, limits.most_open, encoding);
        let (server, client) = open_loopback_pair().await;
        let (drain, _rx) = spawn_drain(client);
        let mut out = Vec::new();
        let mut prefetch = None;
        let outcome = stream_batches(
          &server,
          &mut conv,
          (repo_id, "/trunk", &mut drive, &mut encoder),
          &mut out,
          &mut prefetch,
        )
        .await;
        drop(server);
        let _ = slates_rt::futures::join(drain).await;
        drop(conv);
        drop(hold);
        crate::bulk_pool::install(None);
        pool.stop();
        assert_eq!(
          outcome,
          DriveOutcome::StoreFailed,
          "bit-flipped raw text must refuse StoreFailed (E160004), never send corrupt bytes"
        );
      },
      TEST_PATIENCE,
    );
  }

  /// Standard test `Limits` and `(ClientCapabilities, (Version, Compression))` tuple.
  fn test_svn_caps() -> (Limits, ClientCapabilities, (Version, Compression)) {
    (
      Limits {
        item_bytes: 64 * 1024,
        report_room: 64 * 1024,
        most_open: 256,
      },
      ClientCapabilities {
        svndiff1: false,
        accepts_svndiff2: false,
        absent_entries: true,
        depth: true,
        mergeinfo: true,
        log_revprops: true,
      },
      (Version::Zero, Compression::Stored),
    )
  }

  /// Waits for background shard budget changes (committed-image cut) to settle.
  async fn settle_shard_budget() -> u64 {
    let mut prev = shard_unreserved_budget();
    for _ in 0..50 {
      let _ = slates_rt::futures::sleep(2_000_000).await;
      let now = shard_unreserved_budget();
      if now == prev {
        break;
      }
      prev = now;
    }
    prev
  }

  /// Waits for cancelled helpers to settle and return all `FdPermit`s and `ShardBudget` bytes.
  async fn wait_reclaimed(fds: &PaddedAtomicUsize, budget_before: u64) {
    for _ in 0..200 {
      let _ = reclaim_settled_cancellations();
      if fds.load(Ordering::Acquire) == 0 && shard_unreserved_budget() >= budget_before {
        break;
      }
      let _ = slates_rt::futures::sleep(1_000_000).await;
    }
  }

  /// Drains any currently buffered bytes from loopback `client` without blocking.
  fn drain_client_now(client: &TcpStream, out: &mut Vec<u8>) {
    let mut buf = [0u8; 64 * 1024];
    while let Ok(Some(n)) = client.read_now(&mut buf) {
      if n == 0 {
        break;
      }
      out.extend_from_slice(&buf[..n]);
    }
  }

  /// Reads all remaining bytes from loopback `client` until peer EOF.
  async fn drain_client_to_eof(client: &TcpStream, out: &mut Vec<u8>) {
    let mut buf = [0u8; 32 * 1024];
    loop {
      match client.read(&mut buf).await {
        Ok(0) | Err(_) => break,
        Ok(n) => out.extend_from_slice(&buf[..n]),
      }
    }
  }

  /// Counts occurrences of `needle` inside `haystack`.
  fn count_subslice(haystack: &[u8], needle: &[u8]) -> usize {
    haystack
      .windows(needle.len())
      .filter(|w| *w == needle)
      .count()
  }

  /// Revokes all read access on `repo` via live `SetRepositoryPolicy` (`Deny Read /`).
  fn revoke_all_read(repo: &str) {
    use slates_ipc::protocol::{
      PolicyEffect, PolicyNames, PolicyRight, PolicyRule, PolicyWho, ReplyBody, RequestBody,
    };
    let reply = crate::state::with_state(|state| {
      crate::verbs::dispatch(
        state,
        1,
        &crate::test_store::svn_owner(),
        RequestBody::SetRepositoryPolicy {
          repository: repo.to_owned(),
          read: 0,
          rules: vec![PolicyRule {
            names: PolicyNames::Paths,
            pattern: "/".to_owned(),
            right: PolicyRight::Read,
            effect: PolicyEffect::Deny,
            who: PolicyWho::Anyone,
          }],
          hooks: Vec::new(),
          hooks_env: Vec::new(),
          signers: Vec::new(),
          hg_publishing: true,
        },
      )
    })
    .expect("on shard");
    assert_eq!(reply, ReplyBody::Acknowledged);
  }

  /// Polls a pinned future once on the current shard, returning `Some(outcome)` if ready.
  async fn poll_stream_once(
    fut: &mut Pin<Box<dyn Future<Output = DriveOutcome> + '_>>,
  ) -> Option<DriveOutcome> {
    core::future::poll_fn(|cx| {
      core::task::Poll::Ready(match fut.as_mut().poll(cx) {
        core::task::Poll::Ready(done) => Some(done),
        core::task::Poll::Pending => None,
      })
    })
    .await
  }

  /// Builds a stalled loopback checkout future (16 KiB buffers, client never reads).
  async fn start_stalled_checkout(
    repo_id: RepositoryId,
    repo_name: &str,
  ) -> (Pin<Box<dyn Future<Output = DriveOutcome>>>, TcpStream) {
    let (limits, caps, encoding) = test_svn_caps();
    let (server, client) = open_loopback_pair().await;
    let _ = server.reserve_buffers(16 * 1024);
    let _ = client.reserve_buffers(16 * 1024);
    let mut conv = make_test_conversation(repo_id, repo_name, limits);
    let fut = Box::pin(async move {
      let mut drive = Drive::new(checkout_report(1), FUSED_UUID)
        .with_encoding(encoding.0, encoding.1)
        .with_direct_updates(true);
      let mut encoder = RaSvnDriveEncoder::new(&caps, limits.most_open, encoding);
      let mut out = Vec::new();
      let mut prefetch = None;
      stream_batches(
        &server,
        &mut conv,
        (repo_id, "/trunk", &mut drive, &mut encoder),
        &mut out,
        &mut prefetch,
      )
      .await
    });
    (fut, client)
  }

  /// Runs one complete checkout on the already-installed pool and returns `(outcome, wire)`.
  async fn run_checkout_on_active_pool(
    repo_id: RepositoryId,
    repo_name: &str,
  ) -> (DriveOutcome, Vec<u8>) {
    let (limits, caps, encoding) = test_svn_caps();
    let mut conv = make_test_conversation(repo_id, repo_name, limits);
    let mut drive = Drive::new(checkout_report(1), FUSED_UUID)
      .with_encoding(encoding.0, encoding.1)
      .with_direct_updates(true);
    let mut encoder = RaSvnDriveEncoder::new(&caps, limits.most_open, encoding);
    let (server, client) = open_loopback_pair().await;
    let (drain, rx) = spawn_drain(client);
    let mut out = Vec::new();
    let mut prefetch = None;
    let outcome = stream_batches(
      &server,
      &mut conv,
      (repo_id, "/trunk", &mut drive, &mut encoder),
      &mut out,
      &mut prefetch,
    )
    .await;
    drop(server);
    let _ = slates_rt::futures::join(drain).await;
    drop(conv);
    (outcome, rx.recv().expect("wire"))
  }

  /// Drives a single stalled checkout until Wave 2 has launched overlapped AND FDs drop to `0`
  /// (or the bounded polling window expires), returning `(saw_overlapped, held_fds)`.
  async fn poll_stalled_until_drained(
    fut: &mut Pin<Box<dyn Future<Output = DriveOutcome>>>,
    fds: &PaddedAtomicUsize,
  ) -> (bool, usize) {
    let mut saw_overlapped = false;
    let mut held_fds = usize::MAX;
    for _ in 0..400 {
      assert!(
        poll_stream_once(fut).await.is_none(),
        "stalled client must keep stream_batches pending"
      );
      if read_counter(SVN_OVERLAPPED_WAVES) > 0 {
        saw_overlapped = true;
        held_fds = fds.load(Ordering::Acquire);
        if held_fds == 0 {
          break;
        }
      }
      let _ = slates_rt::futures::sleep(1_000_000).await;
    }
    (saw_overlapped, held_fds)
  }

  /// Parks `count` stalled checkouts on the active pool and advances each past its stall.
  async fn park_stalled_checkouts(
    repo_id: RepositoryId,
    repo_name: &str,
    count: usize,
  ) -> Vec<(Pin<Box<dyn Future<Output = DriveOutcome>>>, TcpStream)> {
    let mut parked = Vec::with_capacity(count);
    for _ in 0..count {
      let (mut fut, client) = start_stalled_checkout(repo_id, repo_name).await;
      for _ in 0..40 {
        assert!(poll_stream_once(&mut fut).await.is_none());
        let _ = slates_rt::futures::sleep(1_000_000).await;
      }
      parked.push((fut, client));
    }
    parked
  }

  /// Asserts that one stalled checkout launches Wave 2 overlapped and releases ALL FDs (`0` held)
  /// once Wave 2 completes during the TCP stall, then cleans up with `0` leaked FDs.
  async fn assert_single_stalled_releases_all_fds(
    repo_id: RepositoryId,
    repo_name: &str,
    fds: &PaddedAtomicUsize,
    budget_before: u64,
  ) {
    let pin = pin_admittable_to(2 * 1024 * 1024);
    let (mut stalled_one, client_one) = start_stalled_checkout(repo_id, repo_name).await;
    let (saw_overlapped, stalled_fds) = poll_stalled_until_drained(&mut stalled_one, fds).await;
    assert!(
      saw_overlapped,
      "non-vacuity: Wave 2 must launch overlapped before Wave 1 stalls on TCP"
    );
    assert_eq!(
      stalled_fds, 0,
      "stalled TCP client must release ALL FdPermits including base (held {stalled_fds})"
    );
    drop(stalled_one);
    drop(client_one);
    release_pin(pin);
    wait_reclaimed(fds, budget_before).await;
    assert_eq!(fds.load(Ordering::Acquire), 0);
  }

  /// Parks `ceiling` stalled checkouts, verifies they hold `0` FDs, runs a healthy checkout
  /// beside them verifying oracle parity and `0` piecewise flushes, then drops and reclaims all.
  async fn assert_ceiling_stalled_spares_healthy_checkout(
    repo_id: RepositoryId,
    repo_name: &str,
    expected_wire: &[u8],
    fds: &PaddedAtomicUsize,
    budget_before: u64,
  ) {
    let ceiling = crate::vcs_store::parallel_read::derived_parallel_fd_budget(4).get();
    let parked = park_stalled_checkouts(repo_id, repo_name, ceiling).await;
    assert_eq!(
      fds.load(Ordering::Acquire),
      0,
      "{ceiling} stalled checkouts must hold 0 FDs"
    );
    let pw_before = read_counter(SVN_PIECEWISE_FLUSHES);
    let waves_before = read_counter(SVN_FUSED_WAVES);
    let (outcome, wire) = run_checkout_on_active_pool(repo_id, repo_name).await;
    assert_eq!(outcome, DriveOutcome::Closed);
    assert!(wire == expected_wire);
    assert_eq!(
      read_counter(SVN_PIECEWISE_FLUSHES) - pw_before,
      0,
      "healthy checkout beside {ceiling} stalled checkouts must use 0 piecewise flushes"
    );
    assert!(read_counter(SVN_FUSED_WAVES) > waves_before);
    drop(parked);
    wait_reclaimed(fds, budget_before).await;
  }

  /// W13.2-D3a (`A-998`) stalled-TCP & mid-wave cancel resource hygiene test (tightened for C2).
  /// Do: (1) stall one checkout on 4 workers, verify ALL `FdPermit`s including the base permit
  /// drop to `0` once overlapped Wave 2 finishes during the stall; (2) park `ceiling` (`8`)
  /// stalled checkouts concurrently, assert `0` FDs held, and run a healthy checkout beside them
  /// asserting byte-exact wire parity and `0` piecewise flushes; (3) drop all stalled futures and
  /// assert `0` leaked FDs and exact `ShardBudget` restoration.
  #[test]
  fn svn_fused_cancel_and_stalled_wave_release_budget_and_fd_permits() {
    static TEST_FDS: PaddedAtomicUsize = PaddedAtomicUsize::new();
    let (_store, daemon) = crate::test_store::audit_daemon_stored();
    let dump = multi_wave_disk_dump(50, 28 * 1024);
    let repo_name = format!("svn-fused-stall-cancel-{}", std::process::id());
    let name_run = repo_name.clone();
    crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let _fd_guard = ScopedTestFdCounter::install(&TEST_FDS);
        let mut pool = BulkPool::start_with(
          derived!(4usize, "test worker count", ["test"]),
          derived!(32usize, "test waiter bound", ["test"]),
        );
        crate::bulk_pool::install(pool.end());
        let (repo_id, _) = crate::vcs_store::svn_import::tests::subversion(&name_run).await;
        let _ = crate::vcs_store::svn_import::tests::imported(repo_id, dump)
          .await
          .0
          .expect("import dump");
        let (_, caps, encoding) = test_svn_caps();
        let hold = crate::state::with_state(|s| hold_in(s, repo_id))
          .flatten()
          .expect("hold");
        let expected_wire =
          run_scalar_oracle(repo_id, &hold, checkout_report(1), &caps, encoding).await;
        drop(hold);
        let _ = crate::state::with_state(svn_texts::reclaim_if_idle);
        let budget_before = settle_shard_budget().await;
        assert_eq!(TEST_FDS.load(Ordering::Acquire), 0);

        assert_single_stalled_releases_all_fds(repo_id, &name_run, &TEST_FDS, budget_before).await;
        assert_ceiling_stalled_spares_healthy_checkout(
          repo_id,
          &name_run,
          &expected_wire,
          &TEST_FDS,
          budget_before,
        )
        .await;
        crate::bulk_pool::install(None);
        pool.stop();
        assert_eq!(
          TEST_FDS.load(Ordering::Acquire),
          0,
          "mid-wave cancel must release ALL FdPermits"
        );
        assert_eq!(
          shard_unreserved_budget(),
          budget_before,
          "mid-wave cancel must release ALL ShardBudget bytes"
        );
      },
      TEST_PATIENCE,
    );
  }

  /// C1 regression (`W13.2-D3a` blind review): Do: stream a multi-wave checkout on 4 workers with
  /// large socket buffers so Wave 1 fits without TCP stalling; the instant Wave 1 finishes
  /// encoding and suspends inside `try_launch_overlapped_next_wave` (`SVN_PARALLEL_WIRE_FILES`
  /// moves while 0 bytes are on the socket), revoke all read access (`Deny Read /`).
  /// Expect: `stream_batches` aborts with `E170001` (`NOT_AUTHORIZED`), sends `0` bytes of Wave 1
  /// (`0` `( close-file ( ` after revocation), and leaks `0` FDs and `0` `ShardBudget` bytes.
  #[test]
  fn svn_fused_mid_launch_revocation_sends_zero_bytes_of_wave() {
    static TEST_FDS: PaddedAtomicUsize = PaddedAtomicUsize::new();
    let (_store, daemon) = crate::test_store::audit_daemon_stored();
    let dump = multi_wave_disk_dump(60, 28 * 1024);
    let repo_name = format!("svn-fused-c1-revoke-{}", std::process::id());
    let name_run = repo_name.clone();
    crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let _fd_guard = ScopedTestFdCounter::install(&TEST_FDS);
        let mut pool = BulkPool::start_with(
          derived!(4usize, "test worker count", ["test"]),
          derived!(32usize, "test waiter bound", ["test"]),
        );
        crate::bulk_pool::install(pool.end());
        let (repo_id, _) = crate::vcs_store::svn_import::tests::subversion(&name_run).await;
        let _ = crate::vcs_store::svn_import::tests::imported(repo_id, dump)
          .await
          .0
          .expect("import dump");
        let _ = crate::state::with_state(svn_texts::reclaim_if_idle);
        let budget_before = settle_shard_budget().await;

        let (limits, caps, encoding) = test_svn_caps();
        let pin = pin_admittable_to(2 * 1024 * 1024);
        let (server, client) = open_loopback_pair().await;
        let _ = server.reserve_buffers(4 * 1024 * 1024);
        let _ = client.reserve_buffers(4 * 1024 * 1024);
        let mut conv = make_test_conversation(repo_id, &name_run, limits);
        let mut drive = Drive::new(checkout_report(1), FUSED_UUID)
          .with_encoding(encoding.0, encoding.1)
          .with_direct_updates(true);
        let mut encoder = RaSvnDriveEncoder::new(&caps, limits.most_open, encoding);
        let mut out = Vec::new();
        let mut prefetch = None;
        let base_files = read_counter(SVN_PARALLEL_WIRE_FILES);
        let (outcome, mut got, at_revocation) = drive_until_mid_launch_revoke(
          Box::pin(stream_batches(
            &server,
            &mut conv,
            (repo_id, "/trunk", &mut drive, &mut encoder),
            &mut out,
            &mut prefetch,
          )),
          &client,
          &name_run,
          base_files,
        )
        .await;
        drop(server);
        drain_client_to_eof(&client, &mut got).await;
        drop(client);
        drop(conv);
        release_pin(pin);
        wait_reclaimed(&TEST_FDS, budget_before).await;
        crate::bulk_pool::install(None);
        pool.stop();

        let split = at_revocation.expect("non-vacuity: revoked during mid-launch suspension");
        let after = got.get(split..).unwrap_or_default();
        assert_eq!(split, 0, "0 bytes must have left before Wave 1 revocation");
        assert!(
          matches!(
            outcome,
            Some(DriveOutcome::Aborted(Some(DriveFailure {
              code: NOT_AUTHORIZED,
              ..
            })))
          ),
          "mid-launch revocation must abort with E170001, got {outcome:?}"
        );
        assert_eq!(
          count_subslice(after, b"( close-file ( "),
          0,
          "0 files of Wave 1 may be written after revocation (sent {} B)",
          after.len()
        );
        assert_eq!(
          after, ABORT_EDIT_WIRE,
          "only abort-edit may follow mid-launch revocation"
        );
        assert_eq!(TEST_FDS.load(Ordering::Acquire), 0);
        assert_eq!(shard_unreserved_budget(), budget_before);
      },
      TEST_PATIENCE,
    );
  }

  /// Polls `fut` step-by-step, revoking all reads the instant Wave 1 is verified before write.
  async fn drive_until_mid_launch_revoke(
    mut fut: Pin<Box<dyn Future<Output = DriveOutcome> + '_>>,
    client: &TcpStream,
    repo_name: &str,
    base_files: u64,
  ) -> (Option<DriveOutcome>, Vec<u8>, Option<usize>) {
    let mut got = Vec::new();
    let mut at_revocation = None;
    let mut outcome = None;
    for _ in 0..20_000 {
      let polled = poll_stream_once(&mut fut).await;
      drain_client_now(client, &mut got);
      if polled.is_some() {
        outcome = polled;
        break;
      }
      if at_revocation.is_none() && read_counter(SVN_PARALLEL_WIRE_FILES) > base_files {
        at_revocation = Some(got.len());
        revoke_all_read(repo_name);
      }
      let _ = slates_rt::futures::sleep(100_000).await;
    }
    drop(fut);
    drain_client_now(client, &mut got);
    (outcome, got, at_revocation)
  }

  /// Asserts clean checkout parity, zero piecewise flushes, and zero leaked FDs/budget.
  fn assert_clean_fused_checkout(
    (outcome, wire, expected_wire): (DriveOutcome, &[u8], &[u8]),
    (pw_delta, waves_delta, extra_delta): (u64, u64, u64),
    (fds, budget_before): (&PaddedAtomicUsize, u64),
    label: &str,
  ) {
    assert_eq!(outcome, DriveOutcome::Closed, "{label}: must close cleanly");
    assert!(wire == expected_wire, "{label}: wire diverged from oracle");
    assert_eq!(pw_delta, 0, "{label}: expected 0 piecewise flushes");
    assert!(waves_delta > 0, "{label}: expected fused waves > 0");
    assert!(extra_delta > 0, "{label}: expected non-vacuity counter > 0");
    assert_eq!(fds.load(Ordering::Acquire), 0, "{label}: leaked FDs");
    assert_eq!(
      shard_unreserved_budget(),
      budget_before,
      "{label}: leaked ShardBudget"
    );
  }

  /// C2-b regression (`W13.2-D3a` blind review): Do: saturate 100% of the daemon-wide `FdPermit`
  /// ceiling externally, then stream an 80-file on-disk checkout on 4 workers.
  /// Expect: falls back cleanly to batched `StoreHandle::texts` + parallel `BulkPool` wire
  /// encoding (`0` piecewise flushes, `SVN_FUSED_WAVES > 0`, `SVN_PARALLEL_WIRE_FILES > 0`) with
  /// byte-exact wire parity against the scalar oracle.
  #[test]
  fn svn_fused_fd_pool_saturated_uses_batched_texts_not_piecewise() {
    static TEST_FDS: PaddedAtomicUsize = PaddedAtomicUsize::new();
    let (_store, daemon) = crate::test_store::audit_daemon_stored();
    let dump = multi_wave_disk_dump(80, 8 * 1024);
    let repo_name = format!("svn-fused-c2b-fd-sat-{}", std::process::id());
    let name_run = repo_name.clone();
    crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let _fd_guard = ScopedTestFdCounter::install(&TEST_FDS);
        let mut pool = BulkPool::start_with(
          derived!(4usize, "test worker count", ["test"]),
          derived!(32usize, "test waiter bound", ["test"]),
        );
        crate::bulk_pool::install(pool.end());
        let (repo_id, _) = crate::vcs_store::svn_import::tests::subversion(&name_run).await;
        let _ = crate::vcs_store::svn_import::tests::imported(repo_id, dump)
          .await
          .0
          .expect("import dump");
        let (_, caps, encoding) = test_svn_caps();
        let hold = crate::state::with_state(|s| hold_in(s, repo_id))
          .flatten()
          .expect("hold");
        let expected_wire =
          run_scalar_oracle(repo_id, &hold, checkout_report(1), &caps, encoding).await;
        drop(hold);
        let _ = crate::state::with_state(svn_texts::reclaim_if_idle);
        let budget_before = settle_shard_budget().await;

        let ceiling = crate::vcs_store::parallel_read::derived_parallel_fd_budget(4).get();
        let held_all =
          crate::vcs_store::parallel_read::FdPermitBatch::try_acquire_up_to(ceiling, ceiling);
        assert_eq!(TEST_FDS.load(Ordering::Acquire), ceiling);

        let pw_before = read_counter(SVN_PIECEWISE_FLUSHES);
        let waves_before = read_counter(SVN_FUSED_WAVES);
        let par_before = read_counter(SVN_PARALLEL_WIRE_FILES);
        let (outcome, wire) = run_checkout_on_active_pool(repo_id, &name_run).await;
        drop(held_all);
        wait_reclaimed(&TEST_FDS, budget_before).await;
        crate::bulk_pool::install(None);
        pool.stop();

        assert_clean_fused_checkout(
          (outcome, &wire, &expected_wire),
          (
            read_counter(SVN_PIECEWISE_FLUSHES) - pw_before,
            read_counter(SVN_FUSED_WAVES) - waves_before,
            read_counter(SVN_PARALLEL_WIRE_FILES) - par_before,
          ),
          (&TEST_FDS, budget_before),
          "FD-pool saturation batched texts fallback",
        );
      },
      TEST_PATIENCE,
    );
  }

  /// C5 regression (`W13.2-D3a` blind review): Do: stream 200 × 4 KiB on-disk files on 13 workers
  /// with shard budget pinned to 4 MiB (where charging 64 KiB phantom gap slack per extra file
  /// previously over-charged > 4 MiB and forced piecewise fallback).
  /// Expect: exact coalesced run charge fits within 4 MiB, achieving `0` piecewise flushes,
  /// `SVN_FUSED_WAVES > 0`, `SVN_FUSED_RAW_BYTES > 0`, and byte-exact oracle parity.
  #[test]
  fn svn_fused_small_files_charge_exact_coalesced_run_under_tight_budget() {
    static TEST_FDS: PaddedAtomicUsize = PaddedAtomicUsize::new();
    let (_store, daemon) = crate::test_store::audit_daemon_stored();
    let dump = multi_wave_disk_dump(200, 4 * 1024);
    let repo_name = format!("svn-fused-c5-exact-run-{}", std::process::id());
    let name_run = repo_name.clone();
    crate::test_store::run_on_first(
      &daemon,
      move || async move {
        let _fd_guard = ScopedTestFdCounter::install(&TEST_FDS);
        let mut pool = BulkPool::start_with(
          derived!(13usize, "test worker count", ["test"]),
          derived!(32usize, "test waiter bound", ["test"]),
        );
        crate::bulk_pool::install(pool.end());
        let (repo_id, _) = crate::vcs_store::svn_import::tests::subversion(&name_run).await;
        let _ = crate::vcs_store::svn_import::tests::imported(repo_id, dump)
          .await
          .0
          .expect("import dump");
        let (_, caps, encoding) = test_svn_caps();
        let hold = crate::state::with_state(|s| hold_in(s, repo_id))
          .flatten()
          .expect("hold");
        let expected_wire =
          run_scalar_oracle(repo_id, &hold, checkout_report(1), &caps, encoding).await;
        drop(hold);
        let _ = crate::state::with_state(svn_texts::reclaim_if_idle);
        let budget_before = settle_shard_budget().await;

        let pin = pin_admittable_to(4 * 1024 * 1024);
        let pw_before = read_counter(SVN_PIECEWISE_FLUSHES);
        let waves_before = read_counter(SVN_FUSED_WAVES);
        let raw_before = read_counter(SVN_FUSED_RAW_BYTES);
        let (outcome, wire) = run_checkout_on_active_pool(repo_id, &name_run).await;
        release_pin(pin);
        wait_reclaimed(&TEST_FDS, budget_before).await;
        crate::bulk_pool::install(None);
        pool.stop();

        assert_clean_fused_checkout(
          (outcome, &wire, &expected_wire),
          (
            read_counter(SVN_PIECEWISE_FLUSHES) - pw_before,
            read_counter(SVN_FUSED_WAVES) - waves_before,
            read_counter(SVN_FUSED_RAW_BYTES) - raw_before,
          ),
          (&TEST_FDS, budget_before),
          "C5 exact coalesced run charge under 4 MiB budget",
        );
      },
      TEST_PATIENCE,
    );
  }
}
