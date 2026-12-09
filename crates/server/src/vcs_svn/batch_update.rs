//! Unified parallel `ra_svn` `update` report driver (§4.17.4 "4. Reads" and "5. The wire", R3,
//! R4, R8, R9, Wave-13 Card 8).
//!
//! Runs authenticated `update` commands over ONE unified path (R8):
//! 1. Drives `slates_svn::report::Reporter` in O(N) linear time under A-783 cooperative pacing until
//!    `finish-report` / `abort-report`.
//! 2. Re-validates live `SvnPolicy` access and per-path read rules after report receipt and on
//!    every streaming batch turn (A-947), holding a generation-pinned `SvnHold` across all reads.
//! 3. Collects bounded wire batches via `Drive::collect_wire_batch` under live `ShardBudget` caps
//!    (falling back to bounded `WINDOW_LIMIT` piece streaming under pressure holds or for single
//!    files exceeding `max_bytes`).
//! 4. Loads batch target texts via `svn_texts::load_batch_texts` (keeping `ShardBudget` reserved
//!    across `loaded`, `wire_slabs`, and overlapped `SvnPrefetch`), encodes multi-file batches in
//!    parallel across `crate::bulk_pool`, and streams wire slabs straight to the socket via
//!    `written_timed`, delegating client edit answers to canonical `slates_svn::report::exchange`.

use std::collections::{BTreeMap, BTreeSet};

use slates_db::catalog::RepositoryId;
use slates_rt::futures::{now_ns, others_waiting, polls_so_far, yield_now};
use slates_rt::tcp::TcpStream;
use slates_svn::authz::{Access, PrincipalRules, may_read};
use slates_svn::handshake::{SVN_ERR_FS_CORRUPT, store_unrecovered_message};
use slates_svn::index::ContentIdentity;
use slates_svn::migration::TextSource;
use slates_svn::ra_svn::{Parsed, Parser, Value};
use slates_svn::reads::Wanted;
use slates_svn::report::drive::batch::{
  BatchFileSpec, BatchOp, CollectedWireBatch, FILE_WIRE_ENVELOPE_BYTES, RaSvnDriveEncoder,
  encode_batch_chunk_wire, encode_batch_file_header, encode_batch_file_trailer,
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
use crate::vcs_store::svn_texts::{self, LoadBatchError, PrefetchLease, SvnPrefetch, SvnView};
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

/// Core batch loop: re-validates live authz (including open frames on policy change), collects
/// wire operations, loads target texts under `ShardBudget`, encodes multi-file wire slabs across
/// `BulkPool`, launches overlapped `SvnPrefetch`, and streams wire slabs to `stream`.
pub(super) async fn stream_batches(
  stream: &TcpStream,
  conversation: &mut Conversation,
  (repo_id, target_path, drive, encoder): (RepositoryId, &str, &mut Drive, &mut RaSvnDriveEncoder),
  out: &mut Vec<u8>,
  prefetch: &mut Option<SvnPrefetch>,
) -> DriveOutcome {
  let mut turn_began_ns = now_ns();
  let mut verified_version = live_policy_version(conversation.rules_stamp.as_ref());
  loop {
    if let Some(outcome) = stream_one_batch_turn(
      stream,
      conversation,
      (repo_id, target_path, drive, encoder),
      (out, prefetch, &mut turn_began_ns, &mut verified_version),
    )
    .await
    {
      return outcome;
    }
  }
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

/// Runs one iteration of [`stream_batches`], returning `Some(DriveOutcome)` when the drive
/// finishes, aborts, or fails, or `None` to continue to the next batch.
async fn stream_one_batch_turn(
  stream: &TcpStream,
  conversation: &mut Conversation,
  (repo_id, target_path, drive, encoder): (RepositoryId, &str, &mut Drive, &mut RaSvnDriveEncoder),
  (out, prefetch, turn_began_ns, verified_version): (
    &mut Vec<u8>,
    &mut Option<SvnPrefetch>,
    &mut u64,
    &mut Option<u64>,
  ),
) -> Option<DriveOutcome> {
  let Some(batch_version) = refresh_turn_authz(
    conversation,
    (target_path, encoder),
    prefetch,
    verified_version,
  ) else {
    return Some(send_abort_edit(stream, out, prefetch, Some(not_authorized_failure())).await);
  };
  let early = check_early_client_bytes(stream, conversation);
  if matches!(early, EarlyClient::Closed) {
    return Some(DriveOutcome::IoFailed);
  }
  let poll_at_start = polls_so_far();
  let Some(mut batch) = collect_one_batch(conversation, (repo_id, drive, encoder)) else {
    return Some(DriveOutcome::StoreFailed);
  };
  if matches!(early, EarlyClient::Bytes) && batch.has_answer_checked_call {
    return Some(send_abort_edit(stream, out, prefetch, None).await);
  }
  let batch_was_empty = batch.ops.is_empty();
  match process_batch_ops(
    stream,
    conversation,
    (
      repo_id,
      (target_path, batch_version),
      drive,
      encoder,
      &mut batch,
    ),
    out,
    prefetch,
  )
  .await
  {
    ProcessOutcome::Sent => {}
    ProcessOutcome::PolicyDenied => {
      return Some(send_abort_edit(stream, out, prefetch, Some(not_authorized_failure())).await);
    }
    ProcessOutcome::StoreFailed => return Some(DriveOutcome::StoreFailed),
    ProcessOutcome::IoFailed => return Some(DriveOutcome::IoFailed),
  }
  advance_after_batch(
    conversation,
    (repo_id, drive, &batch, batch_was_empty),
    prefetch,
    (turn_began_ns, poll_at_start),
  )
  .await
}

/// Handles post-batch transitions (`waiting`, `closed_edit`, `aborted`, `drive.is_ended()`, or
/// cooperative yield on empty paced slices and normal batches).
async fn advance_after_batch(
  conversation: &mut Conversation,
  (repo_id, drive, batch, batch_was_empty): (RepositoryId, &Drive, &CollectedWireBatch, bool),
  prefetch: &mut Option<SvnPrefetch>,
  (turn_began_ns, poll_at_start): (&mut u64, Option<u64>),
) -> Option<DriveOutcome> {
  if let Some(wanted) = batch.waiting {
    if !fetch_fallback_piece(conversation, (repo_id, wanted, drive), prefetch).await {
      return Some(DriveOutcome::StoreFailed);
    }
    return None;
  }
  if batch.closed_edit {
    return Some(DriveOutcome::Closed);
  }
  if let Some(failure) = batch.aborted.clone() {
    return Some(DriveOutcome::Aborted(Some(failure)));
  }
  if drive.is_ended() {
    return Some(DriveOutcome::Closed);
  }
  if batch_was_empty {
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

/// Collects one bounded wire batch synchronously on the owner shard under A-783 pacing, reading
/// through `conversation.held` when present.
fn collect_one_batch(
  conversation: &Conversation,
  (repo_id, drive, encoder): (RepositoryId, &mut Drive, &mut RaSvnDriveEncoder),
) -> Option<CollectedWireBatch> {
  let began = now_ns();
  let (quantum_ns, ceiling_ns) = turn_yield_bounds();
  let rules = conversation.connection.read_rules();
  let _doing = slates_rt::futures::doing("vcs_svn::batch_collect");
  let collected = crate::state::with_state(|state| {
    let (max_files, max_bytes) = batch_limits_in(state);
    let step = |lent: &Lent<'_, SvnView<'_>>| {
      let sources = DriveSources {
        index: lent.index,
        repository: lent.repository,
        locks: lent.locks,
        now: lent.now,
        rules,
      };
      drive
        .collect_wire_batch(encoder, &sources, (max_files, max_bytes), || {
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

/// Derives `(max_files, max_bytes)` for one parallel wire batch from the shard's double-buffered
/// prefetch limits (R3). Returns `max_bytes == 0` under pressure hold (`admittable == 0`) so
/// `collect_wire_batch` falls back to bounded piece streaming without uncharged allocations.
fn batch_limits_in(state: &mut crate::state::ShardState) -> (usize, u64) {
  let (max_items, max_bytes) = svn_texts::prefetch_half_limits_in(state);
  (max_items.max(1), max_bytes)
}

/// Loads texts for `batch` under a strict `ShardBudget` `PrefetchLease`, encodes wire slabs across
/// `crate::bulk_pool` by moving `batch.ops` zero-copy with shared deduplicated texts (or degrades
/// cleanly to bounded `WINDOW_LIMIT` piecewise streaming under transient `ShardBudget` pressure,
/// NEVER emitting false `E160004`), re-verifies live policy across all `Raw` and `File` canonical
/// paths after async awaits, and streams wire slabs directly to `stream`.
async fn process_batch_ops(
  stream: &TcpStream,
  conversation: &mut Conversation,
  (repo_id, authz_ctx, drive, encoder, batch): (
    RepositoryId,
    (&str, Option<u64>),
    &Drive,
    &RaSvnDriveEncoder,
    &mut CollectedWireBatch,
  ),
  out: &mut Vec<u8>,
  prefetch: &mut Option<SvnPrefetch>,
) -> ProcessOutcome {
  if batch.ops.is_empty() {
    return ProcessOutcome::Sent;
  }
  let authz_paths = BatchAuthzPaths::take_from(batch);
  let ops = core::mem::take(&mut batch.ops);
  let file_count = batch.file_count;
  let needed = needed_batch_texts(&ops);
  let fetch_started = now_ns();
  let loaded_res =
    svn_texts::load_batch_texts(repo_id, conversation.held.as_ref(), &needed, prefetch).await;
  if !needed.is_empty() {
    count_since(FETCH_WAIT_NS, fetch_started);
  }
  let (loaded, mut batch_lease) = match loaded_res {
    Ok(pair) => pair,
    Err(LoadBatchError::StoreMissing) => return ProcessOutcome::StoreFailed,
    Err(LoadBatchError::Budget) => {
      *prefetch = None;
      return stream_batch_ops_piecewise(
        stream,
        conversation,
        (repo_id, authz_ctx, encoder, &authz_paths),
        ops,
        out,
      )
      .await;
    }
  };
  let wire_est = estimate_wire_bytes(&ops);
  let reserved =
    crate::state::with_state(|state| batch_lease.reserve_more_in(state, wire_est)).unwrap_or(false);
  if !reserved {
    drop(loaded);
    drop(batch_lease);
    *prefetch = None;
    return stream_batch_ops_piecewise(
      stream,
      conversation,
      (repo_id, authz_ctx, encoder, &authz_paths),
      ops,
      out,
    )
    .await;
  }
  let encoded_began = now_ns();
  let Some(wire_slabs) = encode_batch_chunks(ops, loaded, &mut batch_lease, file_count).await
  else {
    return ProcessOutcome::StoreFailed;
  };
  count_since(ANSWER_NS, encoded_began);
  let Some(total_len) = wire_slabs
    .iter()
    .try_fold(0usize, |acc, slab| acc.checked_add(slab.len()))
  else {
    return ProcessOutcome::StoreFailed;
  };
  let wire_bytes = u64::try_from(total_len).unwrap_or(u64::MAX);
  let _ = crate::state::with_state(|state| batch_lease.shrink_to(state, wire_bytes));
  if !verify_batch_still_readable(conversation, authz_ctx, encoder, &authz_paths, prefetch) {
    return ProcessOutcome::PolicyDenied;
  }
  maybe_launch_next_prefetch(conversation, (repo_id, drive, batch), prefetch).await;
  if write_wire_slabs(stream, wire_slabs, total_len, out, prefetch).await {
    ProcessOutcome::Sent
  } else {
    ProcessOutcome::IoFailed
  }
}

/// Collects `(identity, size)` text requirements from `ops`.
fn needed_batch_texts(ops: &[BatchOp]) -> Vec<(ContentIdentity, u64)> {
  ops
    .iter()
    .filter_map(|op| match op {
      BatchOp::File(spec) => spec.text_identity.map(|id| (id, spec.text_size)),
      BatchOp::Raw(_) => None,
    })
    .collect()
}

/// Exact upper-bound encoded wire bytes for `ops` using [`BatchFileSpec::wire_size_bound`].
fn estimate_wire_bytes(ops: &[BatchOp]) -> u64 {
  ops.iter().fold(0u64, |acc, op| match op {
    BatchOp::Raw(bytes) => acc.saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX)),
    BatchOp::File(spec) => acc.saturating_add(spec.wire_size_bound()),
  })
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

/// Launches 1-deep overlapped `SvnPrefetch` for the next batch if more editor work remains and no
/// prefetch is currently active.
async fn maybe_launch_next_prefetch(
  conversation: &Conversation,
  (repo_id, drive, batch): (RepositoryId, &Drive, &CollectedWireBatch),
  prefetch: &mut Option<SvnPrefetch>,
) {
  if batch.closed_edit || batch.aborted.is_some() || batch.waiting.is_some() || prefetch.is_some() {
    return;
  }
  let upcoming = collect_next_upcoming(
    repo_id,
    conversation.held.as_ref(),
    drive,
    conversation.connection.read_rules(),
  );
  if !upcoming.is_empty() {
    *prefetch = SvnPrefetch::launch_held(repo_id, conversation.held.as_ref(), upcoming).await;
  }
}

/// Streams encoded `wire_slabs` to `stream`, writing single or large slabs directly without
/// copying into `out` and coalescing only small multi-slab batches within `copy_slice_bytes`.
async fn write_wire_slabs(
  stream: &TcpStream,
  wire_slabs: Vec<Vec<u8>>,
  total_len: usize,
  out: &mut Vec<u8>,
  prefetch: &mut Option<SvnPrefetch>,
) -> bool {
  if total_len == 0 {
    return true;
  }
  if wire_slabs.len() > 1 && total_len <= shard_copy_slice_bytes() {
    return write_coalesced_slabs(stream, wire_slabs, total_len, out, prefetch).await;
  }
  for slab in wire_slabs {
    if !slab.is_empty() && !written_timed(stream, &slab, prefetch).await {
      return false;
    }
  }
  true
}

/// Coalesces small multi-slab wire buffers (`<= copy_slice_bytes`) into `out` before writing.
async fn write_coalesced_slabs(
  stream: &TcpStream,
  wire_slabs: Vec<Vec<u8>>,
  total_len: usize,
  out: &mut Vec<u8>,
  prefetch: &mut Option<SvnPrefetch>,
) -> bool {
  out.clear();
  if out.try_reserve(total_len).is_err() {
    return false;
  }
  for slab in wire_slabs {
    out.extend_from_slice(&slab);
  }
  let ok = written_timed(stream, out, prefetch).await;
  out.clear();
  ok
}

/// Peeks upcoming non-resident text identities in exact DFS order through `held` (when present)
/// for 1-deep overlapped prefetch.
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

/// Encodes `ops` with shared deduplicated `loaded` texts across `crate::bulk_pool` when multiple
/// files and parked helpers are available (reserving exact cross-chunk duplicate bytes on
/// `batch_lease` before cloning, or falling back to zero-clone inline encoding if tight), or
/// inline for single-file batches and 0-worker hosts (R8).
async fn encode_batch_chunks(
  ops: Vec<BatchOp>,
  loaded: BTreeMap<ContentIdentity, Vec<u8>>,
  batch_lease: &mut PrefetchLease,
  file_count: usize,
) -> Option<Vec<Vec<u8>>> {
  let workers = crate::bulk_pool::worker_count();
  if file_count <= 1 || workers == 0 {
    let encoded = encode_batch_chunk_wire(&ops, &loaded).ok()?;
    return Some(vec![encoded]);
  }
  let target_chunks = workers.min(file_count).max(1);
  let chunks = partition_balanced_chunks(ops, target_chunks);
  if chunks.len() <= 1 {
    let only = chunks.into_iter().next().unwrap_or_default();
    let encoded = encode_batch_chunk_wire(&only, &loaded).ok()?;
    return Some(vec![encoded]);
  }
  let work = distribute_chunk_texts(chunks, loaded, batch_lease)?;
  match work {
    ChunkWork::Inline(all_ops, texts) => {
      let encoded = encode_batch_chunk_wire(&all_ops, &texts).ok()?;
      Some(vec![encoded])
    }
    ChunkWork::Parallel(items) => {
      let parallel_files = u64::try_from(file_count).unwrap_or(u64::MAX);
      let _ =
        crate::state::with_state(|state| state.count(SVN_PARALLEL_WIRE_FILES, parallel_files));
      let results = crate::bulk_pool::run_batch(items, |(c_ops, c_texts)| {
        encode_batch_chunk_wire(&c_ops, &c_texts)
      })
      .await;
      let mut slabs = Vec::with_capacity(results.len());
      for result in results {
        slabs.push(result.ok()?);
      }
      Some(slabs)
    }
  }
}

/// One balanced parallel worker chunk pairing its ops with the texts referenced by those ops.
type ChunkInput = (Vec<BatchOp>, BTreeMap<ContentIdentity, Vec<u8>>);

/// Disposition of chunk text distribution (`Parallel` across workers or zero-clone `Inline` when
/// cross-chunk duplicate bytes exceed live `ShardBudget`).
enum ChunkWork {
  Inline(Vec<BatchOp>, BTreeMap<ContentIdentity, Vec<u8>>),
  Parallel(Vec<ChunkInput>),
}

/// Assigns deduplicated `loaded` text buffers to partitioned chunks: moves unique-chunk identities
/// zero-copy, and charges any cross-chunk duplicate identity clones onto `batch_lease` BEFORE
/// cloning (falling back to zero-clone `ChunkWork::Inline` if budget refuses the extra clones).
fn distribute_chunk_texts(
  chunks: Vec<Vec<BatchOp>>,
  mut loaded: BTreeMap<ContentIdentity, Vec<u8>>,
  batch_lease: &mut PrefetchLease,
) -> Option<ChunkWork> {
  let per_chunk_ids: Vec<BTreeSet<ContentIdentity>> = chunks
    .iter()
    .map(|chunk| {
      chunk
        .iter()
        .filter_map(|op| match op {
          BatchOp::File(spec) => spec.text_identity,
          BatchOp::Raw(_) => None,
        })
        .collect()
    })
    .collect();
  let mut chunk_refs: BTreeMap<ContentIdentity, usize> = BTreeMap::new();
  for ids in &per_chunk_ids {
    for &id in ids {
      let count = chunk_refs.entry(id).or_insert(0);
      *count = count.saturating_add(1);
    }
  }
  let extra_dup_bytes = chunk_refs.iter().fold(0u64, |acc, (id, &count)| {
    if count <= 1 {
      return acc;
    }
    let len = loaded
      .get(id)
      .map_or(0, |b| u64::try_from(b.len()).unwrap_or(u64::MAX));
    let copies = u64::try_from(count.saturating_sub(1)).unwrap_or(u64::MAX);
    acc.saturating_add(len.saturating_mul(copies))
  });
  if extra_dup_bytes > 0 {
    let reserved =
      crate::state::with_state(|state| batch_lease.reserve_more_in(state, extra_dup_bytes))
        .unwrap_or(false);
    if !reserved {
      let all_ops = chunks.into_iter().flatten().collect();
      return Some(ChunkWork::Inline(all_ops, loaded));
    }
  }
  let mut items = Vec::with_capacity(chunks.len());
  for (chunk, ids) in chunks.into_iter().zip(per_chunk_ids) {
    let mut texts = BTreeMap::new();
    for id in ids {
      let left = chunk_refs.get_mut(&id).map_or(0, |count| {
        *count = count.saturating_sub(1);
        *count
      });
      let bytes = if left == 0 {
        loaded.remove(&id)?
      } else {
        loaded.get(&id)?.clone()
      };
      texts.insert(id, bytes);
    }
    items.push((chunk, texts));
  }
  Some(ChunkWork::Parallel(items))
}

/// Partitions `ops` into `<= target_chunks` contiguous byte-weighted slices preserving exact DFS
/// order (using saturating addition for `i686` overflow safety).
fn partition_balanced_chunks(ops: Vec<BatchOp>, target_chunks: usize) -> Vec<Vec<BatchOp>> {
  let total_weight: u64 = ops
    .iter()
    .fold(0u64, |acc, op| acc.saturating_add(op_weight(op)));
  let target_u64 = u64::try_from(target_chunks.max(1)).unwrap_or(u64::MAX);
  let goal = total_weight
    .checked_div(target_u64)
    .unwrap_or(total_weight)
    .max(1);
  let mut chunks = Vec::with_capacity(target_chunks);
  let mut current = Vec::new();
  let mut current_weight = 0u64;
  for op in ops {
    let weight = op_weight(&op);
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

/// Byte weight estimate for balancing [`BatchOp`] across `BulkPool` workers.
fn op_weight(op: &BatchOp) -> u64 {
  match op {
    BatchOp::Raw(bytes) => u64::try_from(bytes.len()).unwrap_or(u64::MAX).max(1),
    BatchOp::File(spec) => spec.wire_size_bound().max(1),
  }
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
