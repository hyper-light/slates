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

use std::collections::BTreeMap;

use slates_db::catalog::RepositoryId;
use slates_rt::futures::{now_ns, others_waiting, polls_so_far, yield_now};
use slates_rt::tcp::TcpStream;
use slates_svn::authz::{Access, PrincipalRules, may_read};
use slates_svn::index::ContentIdentity;
use slates_svn::ra_svn::{Parsed, Parser, Value};
use slates_svn::report::drive::batch::{
  BatchFileWireInput, BatchOp, CollectedWireBatch, FILE_WIRE_ENVELOPE_BYTES, PreparedBatchOp,
  RaSvnDriveEncoder, encode_batch_ops_wire, report_encoding,
};
use slates_svn::report::drive::{Drive, DriveFailure, Sources as DriveSources};
use slates_svn::report::exchange::{
  ClientAnswer, answer_bounds, decode_answer, write_edit_outcome,
};
use slates_svn::report::{Begun, Context, LONGEST_WORD, Progress, Reporter, Request, RequestKind};
use slates_svn::serve::{Limits, command_bounds};

use crate::vcs_http::svn::Lent;
use crate::vcs_store::svn_texts::{self, SvnPrefetch, SvnView};
use crate::vcs_store::svn_view::{FetchedPiece, SvnHold, hold_in, lend_held_in, lend_in};

use super::{
  ANSWER_NS, ANSWERS, Conversation, FETCH_WAIT_NS, NOT_AUTHORIZED, RulesStamp,
  SVN_IDLE_YIELDS_SKIPPED, Seat, Stepped, WRITE_WAIT_NS, YIELD_WAIT_NS, consume, count_since,
  fail_store_missing, read_step, sync_session_rules, turn_yield_bounds, written_timed,
};

/// Counter: `ra_svn` files whose wire commands (`add-file`/`open-file` + props + `svndiff0` +
/// `close-file`) were encoded in parallel across `crate::bulk_pool` helper threads. Format:
/// counter name.
pub(crate) const SVN_PARALLEL_WIRE_FILES: &str = "vcs_svn.parallel_wire_files";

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
  let [Value::Word(name), Value::List(params)] = parts.as_slice() else {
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
  if access < Access::Read || !may_read(conversation.connection.read_rules(), &target) {
    return None;
  }
  let repo_id = opened.id;
  crate::state::with_state(|state| lend_in(state, repo_id, |lent| lent.index.youngest())).flatten()
}

/// Re-validates live repository access and `target_path` readability against the shard's current
/// catalog record (`A-947`), dropping any stale `prefetch`/`fetched` buffers whenever
/// `policy.version` changed. Returns `true` if the session remains authorized to read `target_path`.
fn refresh_live_authz(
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
  access >= Access::Read && may_read(conversation.connection.read_rules(), target_path)
}

/// Verifies after an async `.await` that live policy still allows sending `batch` (fast O(1)
/// `policy.version` check when unchanged; checks every batched file path if policy bumped).
fn verify_batch_still_readable(
  conversation: &mut Conversation,
  (target_path, base_path, expected_version): (&str, &str, Option<u64>),
  batch: &CollectedWireBatch,
  prefetch: &mut Option<SvnPrefetch>,
) -> bool {
  if !refresh_live_authz(conversation, target_path, prefetch) {
    return false;
  }
  if live_policy_version(conversation.rules_stamp.as_ref()) == expected_version {
    return true;
  }
  let rules = conversation.connection.read_rules();
  batch.ops.iter().all(|op| match op {
    BatchOp::Raw(_) => true,
    BatchOp::File(spec) => may_read(rules, &join_fspath(base_path, &spec.editor_path)),
  })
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
enum ProcessOutcome {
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
enum DriveOutcome {
  Closed,
  Aborted(Option<DriveFailure>),
  StoreFailed,
  IoFailed,
}

/// Re-validates live authz after `finish-report`, acquires the repository hold (`SvnHold`), runs
/// the overlapped collect -> load -> parallel `BulkPool` encode -> socket write loop, releases all
/// holds/caches, and completes the canonical `close-edit` or `abort-edit` handshake (or emits
/// typed `E160004` on store loss).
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
  let anchor_path = report.anchor.clone();
  if !refresh_live_authz(conversation, &target_path, prefetch) {
    let outcome = send_abort_edit(stream, out, prefetch, Some(not_authorized_failure())).await;
    cleanup_drive_holds(conversation, prefetch);
    return finish_edit_handshake(stream, conversation, outcome, out, seat).await;
  }
  conversation.held = crate::state::with_state(|state| hold_in(state, repo_id)).flatten();
  if conversation.held.is_none() {
    cleanup_drive_holds(conversation, prefetch);
    return end_batch_store_missing(stream, conversation, out).await;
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
    (
      repo_id,
      &target_path,
      &anchor_path,
      &mut drive,
      &mut encoder,
    ),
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

/// Core batch loop: re-validates live authz, collects wire operations, loads target texts under
/// `ShardBudget`, encodes multi-file wire slabs across `BulkPool`, launches overlapped
/// `SvnPrefetch`, and streams wire slabs to `stream`.
async fn stream_batches(
  stream: &TcpStream,
  conversation: &mut Conversation,
  (repo_id, target_path, anchor_path, drive, encoder): (
    RepositoryId,
    &str,
    &str,
    &mut Drive,
    &mut RaSvnDriveEncoder,
  ),
  out: &mut Vec<u8>,
  prefetch: &mut Option<SvnPrefetch>,
) -> DriveOutcome {
  let mut turn_began_ns = now_ns();
  loop {
    if let Some(outcome) = stream_one_batch_turn(
      stream,
      conversation,
      (repo_id, target_path, anchor_path, drive, encoder),
      (out, prefetch, &mut turn_began_ns),
    )
    .await
    {
      return outcome;
    }
  }
}

/// Runs one iteration of [`stream_batches`], returning `Some(DriveOutcome)` when the drive
/// finishes, aborts, or fails, or `None` to continue to the next batch.
async fn stream_one_batch_turn(
  stream: &TcpStream,
  conversation: &mut Conversation,
  (repo_id, target_path, anchor_path, drive, encoder): (
    RepositoryId,
    &str,
    &str,
    &mut Drive,
    &mut RaSvnDriveEncoder,
  ),
  (out, prefetch, turn_began_ns): (&mut Vec<u8>, &mut Option<SvnPrefetch>, &mut u64),
) -> Option<DriveOutcome> {
  if !refresh_live_authz(conversation, target_path, prefetch) {
    return Some(send_abort_edit(stream, out, prefetch, Some(not_authorized_failure())).await);
  }
  let early = check_early_client_bytes(stream, conversation);
  if matches!(early, EarlyClient::Closed) {
    return Some(DriveOutcome::IoFailed);
  }
  let batch_version = live_policy_version(conversation.rules_stamp.as_ref());
  let poll_at_start = polls_so_far();
  let Some(batch) = collect_one_batch(conversation, (repo_id, drive, encoder)) else {
    return Some(DriveOutcome::StoreFailed);
  };
  if matches!(early, EarlyClient::Bytes) && batch.has_answer_checked_call {
    return Some(send_abort_edit(stream, out, prefetch, None).await);
  }
  match process_batch_ops(
    stream,
    conversation,
    (
      repo_id,
      (target_path, anchor_path, batch_version),
      drive,
      &batch,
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
    (repo_id, drive, &batch),
    prefetch,
    (turn_began_ns, poll_at_start),
  )
  .await
}

/// Handles post-batch transitions (`waiting`, `closed_edit`, `aborted`, `drive.is_ended()`, or
/// cooperative yield on empty paced slices and normal batches).
async fn advance_after_batch(
  conversation: &mut Conversation,
  (repo_id, drive, batch): (RepositoryId, &Drive, &CollectedWireBatch),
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
  if batch.ops.is_empty() {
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
    match conversation.held.as_ref() {
      Some(hold) => lend_held_in(state, hold, step),
      None => lend_in(state, repo_id, step),
    }
    .flatten()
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

/// Loads texts for `batch` under a `ShardBudget` `PrefetchLease`, encodes wire slabs across
/// `crate::bulk_pool` (dropping `prepared` and shrinking the lease before launching the next
/// overlapped `SvnPrefetch`), re-verifies live policy after async awaits, and streams wire slabs
/// directly to `stream`.
async fn process_batch_ops(
  stream: &TcpStream,
  conversation: &mut Conversation,
  (repo_id, authz_ctx, drive, batch): (
    RepositoryId,
    (&str, &str, Option<u64>),
    &Drive,
    &CollectedWireBatch,
  ),
  out: &mut Vec<u8>,
  prefetch: &mut Option<SvnPrefetch>,
) -> ProcessOutcome {
  if batch.ops.is_empty() {
    return ProcessOutcome::Sent;
  }
  let needed: Vec<(ContentIdentity, u64)> = batch
    .ops
    .iter()
    .filter_map(|op| match op {
      BatchOp::File(spec) => spec.text_identity.map(|id| (id, spec.text_size)),
      BatchOp::Raw(_) => None,
    })
    .collect();
  let fetch_started = now_ns();
  let Some((mut loaded, mut batch_lease)) =
    svn_texts::load_batch_texts(repo_id, conversation.held.as_ref(), &needed, prefetch).await
  else {
    count_since(FETCH_WAIT_NS, fetch_started);
    return ProcessOutcome::StoreFailed;
  };
  if !needed.is_empty() {
    count_since(FETCH_WAIT_NS, fetch_started);
  }
  let prepared = attach_texts(&batch.ops, &mut loaded);
  let wire_est = estimate_wire_bytes(&prepared);
  let _ = crate::state::with_state(|state| batch_lease.reserve_more_in(state, wire_est));
  let encoded_began = now_ns();
  let Some(wire_slabs) = encode_prepared_batch(prepared, batch.file_count).await else {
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
  if !verify_batch_still_readable(conversation, authz_ctx, batch, prefetch) {
    return ProcessOutcome::PolicyDenied;
  }
  maybe_launch_next_prefetch(conversation, (repo_id, drive, batch), prefetch).await;
  if write_wire_slabs(stream, wire_slabs, total_len, out, prefetch).await {
    ProcessOutcome::Sent
  } else {
    ProcessOutcome::IoFailed
  }
}

/// Estimates encoded wire bytes for `prepared` to reserve `ShardBudget` room prior to encoding.
fn estimate_wire_bytes(prepared: &[PreparedBatchOp]) -> u64 {
  prepared.iter().fold(0u64, |acc, op| match op {
    PreparedBatchOp::Raw(bytes) => {
      acc.saturating_add(u64::try_from(bytes.len()).unwrap_or(u64::MAX))
    }
    PreparedBatchOp::File(input) => acc
      .saturating_add(u64::try_from(input.text.len()).unwrap_or(u64::MAX))
      .saturating_add(u64::try_from(input.spec.editor_path.len()).unwrap_or(u64::MAX))
      .saturating_add(u64::try_from(FILE_WIRE_ENVELOPE_BYTES).unwrap_or(u64::MAX)),
  })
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
    match held {
      Some(hold) => lend_held_in(state, hold, step),
      None => lend_in(state, repo_id, step),
    }
    .unwrap_or_default()
  })
  .unwrap_or_default()
}

/// Pairs each `BatchOp` with its loaded target bytes, moving buffers zero-copy on single-use
/// identities and cloning only when duplicate content identities appear inside the same batch.
fn attach_texts(
  ops: &[BatchOp],
  loaded: &mut BTreeMap<ContentIdentity, Vec<u8>>,
) -> Vec<PreparedBatchOp> {
  let mut remaining_refs: BTreeMap<ContentIdentity, usize> = BTreeMap::new();
  for op in ops {
    if let BatchOp::File(spec) = op
      && let Some(id) = spec.text_identity
    {
      let count = remaining_refs.entry(id).or_insert(0);
      *count = count.saturating_add(1);
    }
  }
  let mut prepared = Vec::with_capacity(ops.len());
  for op in ops {
    match op {
      BatchOp::Raw(bytes) => prepared.push(PreparedBatchOp::Raw(bytes.clone())),
      BatchOp::File(spec) => {
        let text = take_text_for_spec(spec.text_identity, &mut remaining_refs, loaded);
        prepared.push(PreparedBatchOp::File(Box::new(BatchFileWireInput {
          spec: (**spec).clone(),
          text,
        })));
      }
    }
  }
  prepared
}

/// Takes (zero-copy on final reference) or clones the target bytes for one `BatchFileSpec`.
fn take_text_for_spec(
  identity: Option<ContentIdentity>,
  remaining_refs: &mut BTreeMap<ContentIdentity, usize>,
  loaded: &mut BTreeMap<ContentIdentity, Vec<u8>>,
) -> Vec<u8> {
  let Some(id) = identity else {
    return Vec::new();
  };
  let left = remaining_refs.get_mut(&id).map_or(0, |count| {
    *count = count.saturating_sub(1);
    *count
  });
  if left == 0 {
    loaded.remove(&id).unwrap_or_default()
  } else {
    loaded.get(&id).cloned().unwrap_or_default()
  }
}

/// Encodes `prepared` wire operations across `crate::bulk_pool` when multiple files and parked
/// helpers are available, or inline for single-file batches and 0-worker hosts (R8).
async fn encode_prepared_batch(
  prepared: Vec<PreparedBatchOp>,
  file_count: usize,
) -> Option<Vec<Vec<u8>>> {
  let workers = crate::bulk_pool::worker_count();
  if file_count <= 1 || workers == 0 {
    let encoded = encode_batch_ops_wire(&prepared).ok()?;
    return Some(vec![encoded]);
  }
  let target_chunks = workers.min(file_count).max(1);
  let chunks = partition_balanced_chunks(prepared, target_chunks);
  if chunks.len() <= 1 {
    let only = chunks.into_iter().next().unwrap_or_default();
    let encoded = encode_batch_ops_wire(&only).ok()?;
    return Some(vec![encoded]);
  }
  let parallel_files = u64::try_from(file_count).unwrap_or(u64::MAX);
  let _ = crate::state::with_state(|state| state.count(SVN_PARALLEL_WIRE_FILES, parallel_files));
  let results = crate::bulk_pool::run_batch(chunks, |chunk| encode_batch_ops_wire(&chunk)).await;
  let mut slabs = Vec::with_capacity(results.len());
  for result in results {
    slabs.push(result.ok()?);
  }
  Some(slabs)
}

/// Partitions `ops` into `<= target_chunks` contiguous byte-weighted slices preserving exact DFS
/// order (using saturating addition for `i686` overflow safety).
fn partition_balanced_chunks(
  ops: Vec<PreparedBatchOp>,
  target_chunks: usize,
) -> Vec<Vec<PreparedBatchOp>> {
  let total_weight: usize = ops
    .iter()
    .fold(0usize, |acc, op| acc.saturating_add(op_weight(op)));
  let goal = total_weight
    .checked_div(target_chunks.max(1))
    .unwrap_or(total_weight)
    .max(1);
  let mut chunks = Vec::with_capacity(target_chunks);
  let mut current = Vec::new();
  let mut current_weight = 0usize;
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

/// Byte weight estimate for balancing [`PreparedBatchOp`] across `BulkPool` workers.
fn op_weight(op: &PreparedBatchOp) -> usize {
  match op {
    PreparedBatchOp::Raw(bytes) => bytes.len().max(1),
    PreparedBatchOp::File(input) => input
      .text
      .len()
      .saturating_add(input.spec.editor_path.len())
      .saturating_add(FILE_WIRE_ENVELOPE_BYTES),
  }
}

/// Fetches a single non-batchable piece (`Drive::next` fallback wait) with overlapped prefetch.
async fn fetch_fallback_piece(
  conversation: &mut Conversation,
  (repo_id, wanted, drive): (RepositoryId, slates_svn::reads::Wanted, &Drive),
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
  } else if prefetch.is_none() && wanted.offset == 0 {
    let upcoming = collect_next_upcoming(
      repo_id,
      conversation.held.as_ref(),
      drive,
      conversation.connection.read_rules(),
    );
    svn_texts::prefetch_batch(repo_id, wanted, upcoming).await;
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

/// Sends `( abort-edit ( ) ) ` followed by a typed `E160004` (`SVN_ERR_FS_CORRUPT`) command
/// failure matching `vcs_svn::end_store_missing`, then closes TCP cleanly.
async fn end_batch_store_missing(
  stream: &TcpStream,
  conversation: &mut Conversation,
  out: &mut Vec<u8>,
) -> Stepped {
  let name = conversation
    .opened
    .as_ref()
    .map(|opened| opened.name.clone())
    .unwrap_or_default();
  out.clear();
  out.extend_from_slice(ABORT_EDIT_WIRE);
  fail_store_missing(&mut conversation.connection, &name, out);
  if !out.is_empty() {
    let mut no_prefetch = None;
    let _ = written_timed(stream, out, &mut no_prefetch).await;
    out.clear();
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
    DriveOutcome::StoreFailed => return end_batch_store_missing(stream, conversation, out).await,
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
