//! Unified parallel `ra_svn` `update` report driver (§4.17.4 "4. Reads" and "5. The wire", R3,
//! R4, R8, R9, Wave-13 Card 8).
//!
//! Runs authenticated `update` commands over ONE unified path (R8):
//! 1. Drives `slates_svn::report::Reporter` until `finish-report` / `abort-report`.
//! 2. Collects bounded wire batches via `Drive::collect_wire_batch` (eliminating per-file
//!    `Box<FileFrame>` churn and duplicate `dirent()` lookups while preserving exact sequential
//!    editor tokens `d0`, `c1`, ...).
//! 3. Loads batch target texts via `svn_texts::load_batch_texts` (zero-copy harvest from 1-deep
//!    overlapped `SvnPrefetch` plus bounded `StoreHandle::texts` fetches) and immediately launches
//!    the next batch's `SvnPrefetch` so `StoreOwner` I/O overlaps wire encoding and TCP writes.
//! 4. Encodes multi-file batches in parallel across all `crate::bulk_pool` helper threads (falling
//!    back inline when `workers == 0` or `file_count <= 1`, R8) and streams contiguous multi-MiB
//!    wire slabs straight to the socket via `written_timed`.

use std::collections::BTreeMap;

use slates_db::catalog::RepositoryId;
use slates_rt::futures::{now_ns, others_waiting, polls_so_far, yield_now};
use slates_rt::tcp::TcpStream;
use slates_svn::authz::{Access, PrincipalRules, may_read};
use slates_svn::index::ContentIdentity;
use slates_svn::ra_svn::{self, Bounds, Parsed, Parser, Value};
use slates_svn::report::drive::batch::{
  BatchFileWireInput, BatchOp, CollectedWireBatch, PreparedBatchOp, RaSvnDriveEncoder,
  encode_batch_ops_wire, report_encoding,
};
use slates_svn::report::drive::{Drive, DriveFailure, Sources as DriveSources};
use slates_svn::report::{Begun, Context, Progress, Reporter, Request, RequestKind};
use slates_svn::serve::Limits;

use crate::vcs_http::svn::Lent;
use crate::vcs_store::svn_texts::{self, SvnPrefetch, SvnView};
use crate::vcs_store::svn_view::{FetchedPiece, hold_in, lend_held_in, lend_in};

use super::{
  ANSWER_NS, ANSWERS, Conversation, FETCH_WAIT_NS, Opened, SVN_IDLE_YIELDS_SKIPPED, Seat, Stepped,
  WRITE_WAIT_NS, YIELD_WAIT_NS, access_for_record, consume, count_since, read_step,
  sync_session_rules, turn_yield_bounds, written_timed,
};

/// Counter: `ra_svn` files whose wire commands (`add-file`/`open-file` + props + `svndiff0` +
/// `close-file`) were encoded in parallel across `crate::bulk_pool` helper threads. Format:
/// counter name.
pub(crate) const SVN_PARALLEL_WIRE_FILES: &str = "vcs_svn.parallel_wire_files";

/// Format: maximum nested list depth of an `ra_svn` command tuple (`serve.rs` `COMMAND_DEPTH`).
const COMMAND_DEPTH: usize = 6;
/// Format: maximum nested list depth of a client edit response (`exchange.rs` `ANSWER_DEPTH`).
const ANSWER_DEPTH: usize = 3;
/// Format: maximum length of an `ra_svn` protocol word (`report.rs` `LONGEST_WORD`).
const LONGEST_WORD: usize = 64;
/// Format: minimum wire bytes occupied by one parsed `ra_svn` item (`report.rs`
/// `PARSED_ITEM_BYTES`).
const PARSED_ITEM_BYTES: usize = 2;
/// Format: `ra_svn` command name for `update`.
const UPDATE_CMD: &str = "update";
/// Format: `ra_svn` command name for `reparent`.
const REPARENT_CMD: &str = "reparent";
/// Format: `ra_svn` status word for success (`exchange.rs`).
const SUCCESS_WORD: &str = "success";
/// Format: `ra_svn` status word for failure (`exchange.rs`).
const FAILURE_WORD: &str = "failure";
/// Format: `ra_svn` empty success reply (`( success ( ) ) `).
const EMPTY_SUCCESS: &[u8] = b"( success ( ) ) ";
/// Format: `ra_svn` `abort-edit` command (`( abort-edit ( ) ) `).
const ABORT_EDIT_WIRE: &[u8] = b"( abort-edit ( ) ) ";
/// Format: `ra_svn` failure list prefix (`marshal.c`).
const FAILURE_PREFIX: &[u8] = b"( failure ( ";
/// Format: `ra_svn` failure list suffix (`marshal.c`).
const FAILURE_SUFFIX: &[u8] = b") ) ";
/// Format: `SVN_ERR_RA_SVN_CMD_ERR` wrapper dropped when forwarding client failures (`exchange.rs`).
const SVN_ERR_RA_SVN_CMD_ERR: u32 = 210_000;
/// Format: `SVN_ERR_RA_SVN_MALFORMED_DATA` (`svn_error_codes.h`).
const SVN_ERR_MALFORMED: u32 = 210_004;
/// Format: bit mask keeping the low 32 bits of an `apr_status_t`.
const STATUS_BITS: u64 = 0xffff_ffff;
/// Format: bit shift for the high hex nibble in percent-encoding (`RFC 3986 §2.1`).
const HEX_NIBBLE_BITS: u32 = 4;
/// Format: base value for hex letters `'a'`..`'f'`.
const HEX_LETTER_BASE: u8 = 10;
/// Format: length in bytes of one RFC 3986 `%XX` percent-escape sequence.
const PERCENT_ESCAPE_LEN: usize = 3;
/// Shape: approximate wire envelope bytes per file used to balance byte-weighted `BulkPool` chunks.
const FILE_CHUNK_OVERHEAD_BYTES: usize = 512;
/// Shape: stack probe buffer size for non-blocking early client abort checks between batches.
const EARLY_ABORT_PROBE_BYTES: usize = LONGEST_WORD;

/// Classification of the next complete `ra_svn` command at the head of `conversation.input`.
pub(crate) enum PeekedCommand {
  /// Valid `update` command ready for parallel report driving.
  Update { request: Request, consumed: usize },
  /// `reparent` command whose target `base_path` (if inside `root_url`) should be tracked after
  /// `Connection::receive` succeeds.
  Reparent(Option<String>),
  /// Any other command, incomplete input, or malformed bytes (handled by `Connection::receive`).
  Other,
}

/// Peeks at the head of `input` without consuming it, classifying `update` and `reparent` commands.
pub(crate) fn peek_command(input: &[u8], limits: Limits, root_url: &str) -> PeekedCommand {
  if input.is_empty() {
    return PeekedCommand::Other;
  }
  let Ok(Parsed::Item { value, consumed }) = Parser::new(command_bounds(limits)).parse(input)
  else {
    return PeekedCommand::Other;
  };
  let Value::List(parts) = &value else {
    return PeekedCommand::Other;
  };
  let [Value::Word(name), Value::List(params)] = parts.as_slice() else {
    return PeekedCommand::Other;
  };
  if *name == UPDATE_CMD {
    return match Request::read(RequestKind::Update, params) {
      Ok(request) => PeekedCommand::Update { request, consumed },
      Err(_) => PeekedCommand::Other,
    };
  }
  if *name == REPARENT_CMD {
    let next_base = params
      .first()
      .and_then(|item| match item {
        Value::String(bytes) if !bytes.contains(&0) => std::str::from_utf8(bytes).ok(),
        _ => None,
      })
      .and_then(|url| repository_path_of(root_url, url));
    return PeekedCommand::Reparent(next_base);
  }
  PeekedCommand::Other
}

/// Computes the canonical repository path (`"/"` or `"/a/b"`) from `found.segments[depth..]`.
pub(crate) fn initial_base_path(found: &slates_svn::find::Found, depth: usize) -> Option<String> {
  let tail = found.segments.get(depth..).unwrap_or_default();
  if tail.is_empty() {
    return Some(String::from("/"));
  }
  let mut path = String::new();
  for segment in tail {
    path.push('/');
    path.push_str(std::str::from_utf8(segment).ok()?);
  }
  Some(path)
}

/// Derives the repository-relative path of `url` beneath `root_url`, mirroring `serve.rs`'s
/// `repository_path` (`svn_uri_skip_ancestor` + URI decode).
fn repository_path_of(root_url: &str, url: &str) -> Option<String> {
  let root = root_url.trim_end_matches('/');
  let rest = url.strip_prefix(root)?;
  if rest.is_empty() {
    return Some(String::from("/"));
  }
  let tail = rest.strip_prefix('/')?;
  let decoded = percent_decode(tail);
  let decoded = String::from_utf8(decoded).ok()?;
  let mut out = String::new();
  for segment in decoded
    .split('/')
    .filter(|seg| !seg.is_empty() && *seg != ".")
  {
    if segment == ".." {
      return None;
    }
    out.push('/');
    out.push_str(segment);
  }
  Some(if out.is_empty() {
    String::from("/")
  } else {
    out
  })
}

/// Decodes RFC 3986 `%XX` escapes in `input`.
fn percent_decode(input: &str) -> Vec<u8> {
  let bytes = input.as_bytes();
  let mut out = Vec::with_capacity(bytes.len());
  let mut idx = 0usize;
  while idx < bytes.len() {
    if bytes.get(idx) == Some(&b'%')
      && let (Some(&hi), Some(&lo)) = (
        bytes.get(idx.saturating_add(1)),
        bytes.get(idx.saturating_add(2)),
      )
      && let (Some(h), Some(l)) = (hex_value(hi), hex_value(lo))
    {
      out.push((h << HEX_NIBBLE_BITS) | l);
      idx = idx.saturating_add(PERCENT_ESCAPE_LEN);
      continue;
    }
    if let Some(&byte) = bytes.get(idx) {
      out.push(byte);
    }
    idx = idx.saturating_add(1);
  }
  out
}

/// Decodes one ASCII hex digit (upper or lower case).
fn hex_value(byte: u8) -> Option<u8> {
  match byte {
    b'0'..=b'9' => byte.checked_sub(b'0'),
    b'a'..=b'f' => byte
      .checked_sub(b'a')
      .and_then(|v| v.checked_add(HEX_LETTER_BASE)),
    b'A'..=b'F' => byte
      .checked_sub(b'A')
      .and_then(|v| v.checked_add(HEX_LETTER_BASE)),
    _ => None,
  }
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

/// Builds `ra_svn::Bounds` matching `serve.rs` command parsing.
fn command_bounds(limits: Limits) -> Bounds {
  Bounds {
    item_bytes: limits.item_bytes,
    word_bytes: LONGEST_WORD,
    depth: COMMAND_DEPTH,
    nodes: limits
      .item_bytes
      .checked_div(PARSED_ITEM_BYTES)
      .unwrap_or(0),
  }
}

/// Builds `ra_svn::Bounds` matching `exchange.rs` client edit-answer parsing.
fn answer_bounds(limits: Limits) -> Bounds {
  Bounds {
    item_bytes: limits.item_bytes,
    word_bytes: LONGEST_WORD,
    depth: ANSWER_DEPTH,
    nodes: limits
      .item_bytes
      .checked_div(PARSED_ITEM_BYTES)
      .unwrap_or(0),
  }
}

/// Validates live repository access, per-path target readability, and store presence for a
/// parallel `update` interception; returns `(youngest, read_rules)` if eligible, or `None` to
/// let `Connection::receive` run its standard refusal path.
pub(crate) fn authorize_update(
  conversation: &mut Conversation,
  request: &Request,
) -> Option<(u64, PrincipalRules)> {
  let (opened, principal) = (
    conversation.opened.as_ref()?,
    conversation.principal.as_ref()?,
  );
  let base_path = opened.base_path.as_deref()?;
  let _session = conversation.connection.session()?;
  let target = join_fspath(base_path, &request.target);
  let access = sync_session_rules(
    &mut conversation.connection,
    opened,
    principal,
    &mut conversation.rules_stamp,
  );
  if access < Access::Read {
    return None;
  }
  let (repo_id, repo_name) = (opened.id, opened.name.clone());
  let principal_owned = principal.clone();
  crate::state::with_state(|state| {
    let record = state
      .db
      .partition()
      .repositories()
      .repository_named(&repo_name)
      .filter(|rec| rec.id == repo_id)?;
    if access_for_record(record, &principal_owned) < Access::Read {
      return None;
    }
    let rules = crate::vcs_policy::svn_read_rules_for(Some(record), &principal_owned);
    if !may_read(Some(&rules), &target) {
      return None;
    }
    let youngest = state.vcs_stores.subversion_records(repo_id)?.youngest();
    Some((youngest, rules))
  })
  .flatten()
}

/// Runs one authenticated `update` command end-to-end on the unified parallel batch path:
/// `Reporter` -> `Drive::collect_wire_batch` -> `svn_texts::load_batch_texts` + overlapped
/// `SvnPrefetch` -> `crate::bulk_pool::run_batch` -> `written_timed` -> terminal client ack.
pub(crate) async fn run_parallel_update(
  stream: &TcpStream,
  conversation: &mut Conversation,
  (request, consumed, youngest, rules): (Request, usize, u64, PrincipalRules),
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
  drive_batched_report(stream, conversation, (report, rules), out, (seat, prefetch)).await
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

/// Begins a [`Reporter`] and flushes its initial trivial-auth reply; returns `Ok`-like `Some(None)`
/// if `Reporter::begin` immediately refused the command.
async fn begin_client_reporter(
  stream: &TcpStream,
  conversation: &Conversation,
  (request, youngest): (Request, u64),
  out: &mut Vec<u8>,
) -> Option<Option<Box<Reporter>>> {
  let opened = conversation.opened.as_ref()?;
  let base_path = opened.base_path.as_deref()?;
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

/// Drives `reporter` over `conversation.input` until `finish-report` or `abort-report`.
async fn drive_client_reporter(
  stream: &TcpStream,
  conversation: &mut Conversation,
  mut reporter: Box<Reporter>,
  out: &mut Vec<u8>,
  seat: &Seat,
) -> Option<Option<slates_svn::report::Report>> {
  loop {
    match reporter.receive(&conversation.input, out).ok()? {
      Progress::NeedMore { .. } => {
        if !flush_raw_out(stream, out).await
          || matches!(read_step(stream, conversation, seat).await, Stepped::End)
        {
          return None;
        }
      }
      Progress::Took { consumed } => consume(conversation, consumed),
      Progress::Failed { consumed, .. } | Progress::Aborted { consumed } => {
        consume(conversation, consumed);
        return flush_raw_out(stream, out).await.then_some(None);
      }
      Progress::Finished { report, consumed } => {
        consume(conversation, consumed);
        return flush_raw_out(stream, out).await.then_some(Some(*report));
      }
    }
  }
}

/// Terminal disposition of the batched drive loop before reading the client's edit answer.
enum DriveOutcome {
  Closed,
  Aborted(Option<DriveFailure>),
  Failed,
}

/// Acquires the repository hold (`SvnHold`), runs the overlapped collect -> fetch -> parallel
/// `BulkPool` encode -> socket write loop, releases all holds/caches, and finishes the `close-edit`
/// or `abort-edit` client handshake.
async fn drive_batched_report(
  stream: &TcpStream,
  conversation: &mut Conversation,
  (report, rules): (slates_svn::report::Report, PrincipalRules),
  out: &mut Vec<u8>,
  (seat, prefetch): (&Seat, &mut Option<SvnPrefetch>),
) -> Stepped {
  let Some((repo_id, capabilities, uuid, is_loopback)) = drive_setup(conversation) else {
    return Stepped::End;
  };
  conversation.held = crate::state::with_state(|state| hold_in(state, repo_id)).flatten();
  let encoding = report_encoding(&capabilities, is_loopback);
  let copy_step = crate::state::with_state(|state| {
    usize::try_from(state.config.copy_slice_bytes())
      .unwrap_or(usize::MAX)
      .max(1)
  })
  .unwrap_or(1);
  let mut drive = Drive::new(report, &uuid)
    .with_encoding(encoding.0, encoding.1)
    .with_direct_updates(is_loopback)
    .with_copy_step(copy_step);
  let mut encoder = RaSvnDriveEncoder::new(&capabilities, conversation.limits.most_open, encoding);
  let outcome = stream_batches(
    stream,
    conversation,
    (repo_id, &rules, &mut drive, &mut encoder),
    out,
    prefetch,
  )
  .await;
  cleanup_drive_holds(conversation, prefetch);
  finish_edit_handshake(stream, conversation, outcome, out, seat).await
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

/// Releases `prefetch`, `fetched`, and `held`, then reclaims idle `Pieces::cached` back to 0.
fn cleanup_drive_holds(conversation: &mut Conversation, prefetch: &mut Option<SvnPrefetch>) {
  *prefetch = None;
  conversation.fetched = None;
  conversation.held = None;
  let _ = crate::state::with_state(svn_texts::reclaim_if_idle);
}

/// Core batch loop: collects wire operations, loads target texts (harvesting overlapped
/// `SvnPrefetch`), launches the next `SvnPrefetch`, encodes multi-file wire slabs across
/// `BulkPool`, and streams them to `stream`.
async fn stream_batches(
  stream: &TcpStream,
  conversation: &mut Conversation,
  (repo_id, rules, drive, encoder): (
    RepositoryId,
    &PrincipalRules,
    &mut Drive,
    &mut RaSvnDriveEncoder,
  ),
  out: &mut Vec<u8>,
  prefetch: &mut Option<SvnPrefetch>,
) -> DriveOutcome {
  let mut turn_began_ns = now_ns();
  loop {
    if check_early_client_bytes(stream, conversation) {
      out.clear();
      out.extend_from_slice(ABORT_EDIT_WIRE);
      return if written_timed(stream, out, prefetch).await {
        DriveOutcome::Aborted(None)
      } else {
        DriveOutcome::Failed
      };
    }
    let poll_at_start = polls_so_far();
    let Some(batch) = collect_one_batch(conversation, (repo_id, rules, drive, encoder)) else {
      return DriveOutcome::Failed;
    };
    if !process_batch_ops(stream, (repo_id, rules, drive, &batch), out, prefetch).await {
      return DriveOutcome::Failed;
    }
    if let Some(wanted) = batch.waiting {
      if !fetch_fallback_piece(conversation, (repo_id, wanted, drive, rules), prefetch).await {
        return DriveOutcome::Failed;
      }
      continue;
    }
    if batch.closed_edit {
      return DriveOutcome::Closed;
    }
    if let Some(failure) = batch.aborted {
      return DriveOutcome::Aborted(Some(failure));
    }
    if batch.ops.is_empty() {
      return DriveOutcome::Closed;
    }
    maybe_yield_batch_turn(&mut turn_began_ns, poll_at_start).await;
  }
}

/// Checks if the client already sent an early edit status (e.g. client-side abort) without
/// blocking.
fn check_early_client_bytes(stream: &TcpStream, conversation: &mut Conversation) -> bool {
  if !conversation.input.is_empty() {
    return true;
  }
  let mut probe = [0u8; EARLY_ABORT_PROBE_BYTES];
  if let Ok(Some(read)) = stream.read_now(&mut probe)
    && read > 0
  {
    conversation
      .input
      .extend_from_slice(probe.get(..read).unwrap_or_default());
    return true;
  }
  false
}

/// Collects one bounded wire batch synchronously on the owner shard under A-783 pacing.
fn collect_one_batch(
  conversation: &Conversation,
  (repo_id, rules, drive, encoder): (
    RepositoryId,
    &PrincipalRules,
    &mut Drive,
    &mut RaSvnDriveEncoder,
  ),
) -> Option<CollectedWireBatch> {
  let began = now_ns();
  let (quantum_ns, ceiling_ns) = turn_yield_bounds();
  let _doing = slates_rt::futures::doing("vcs_svn::batch_collect");
  let collected = crate::state::with_state(|state| {
    let (max_files, max_bytes) = batch_limits_in(state);
    let step = |lent: &Lent<'_, SvnView<'_>>| {
      let sources = DriveSources {
        index: lent.index,
        repository: lent.repository,
        locks: lent.locks,
        now: lent.now,
        rules: Some(rules),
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
/// prefetch limits (R3).
fn batch_limits_in(state: &mut crate::state::ShardState) -> (usize, u64) {
  let (max_items, max_bytes) = svn_texts::prefetch_half_limits_in(state);
  let fallback_bytes = state
    .config
    .large_class_bytes
    .max(u64::try_from(state.config.region.total_bytes()).unwrap_or(u64::MAX));
  (
    max_items.max(1),
    if max_bytes > 0 {
      max_bytes
    } else {
      fallback_bytes
    },
  )
}

/// Loads texts for `batch`, overlaps `SvnPrefetch` for the next batch, encodes wire slabs across
/// `crate::bulk_pool` (or inline when `workers == 0` / `file_count <= 1`), and streams `out` to
/// `stream`.
async fn process_batch_ops(
  stream: &TcpStream,
  (repo_id, rules, drive, batch): (RepositoryId, &PrincipalRules, &Drive, &CollectedWireBatch),
  out: &mut Vec<u8>,
  prefetch: &mut Option<SvnPrefetch>,
) -> bool {
  if batch.ops.is_empty() {
    return true;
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
  let Some(mut loaded) = svn_texts::load_batch_texts(repo_id, &needed, prefetch).await else {
    count_since(FETCH_WAIT_NS, fetch_started);
    return false;
  };
  if !needed.is_empty() {
    count_since(FETCH_WAIT_NS, fetch_started);
  }
  if !batch.closed_edit && batch.aborted.is_none() && batch.waiting.is_none() && prefetch.is_none()
  {
    let upcoming = collect_next_upcoming(repo_id, drive, rules);
    if !upcoming.is_empty() {
      *prefetch = SvnPrefetch::launch(repo_id, upcoming).await;
    }
  }
  let prepared = attach_texts(&batch.ops, &mut loaded);
  let encoded_began = now_ns();
  let Some(wire_slabs) = encode_prepared_batch(prepared, batch.file_count).await else {
    return false;
  };
  count_since(ANSWER_NS, encoded_began);
  out.clear();
  let total_len: usize = wire_slabs.iter().map(Vec::len).sum();
  if out.try_reserve(total_len).is_err() {
    return false;
  }
  for slab in wire_slabs {
    out.extend_from_slice(&slab);
  }
  if out.is_empty() {
    return true;
  }
  let ok = written_timed(stream, out, prefetch).await;
  out.clear();
  ok
}

/// Peeks upcoming non-resident text identities in exact DFS order for 1-deep overlapped prefetch.
fn collect_next_upcoming(
  repo_id: RepositoryId,
  drive: &Drive,
  rules: &PrincipalRules,
) -> Vec<ContentIdentity> {
  crate::state::with_state(|state| {
    let (max_items, max_bytes) = svn_texts::prefetch_half_limits_in(state);
    if max_items == 0 || max_bytes == 0 {
      return Vec::new();
    }
    let Some(records) = state.vcs_stores.subversion_records(repo_id) else {
      return Vec::new();
    };
    drive.upcoming_texts_filtered(records.index(), Some(rules), (max_items, max_bytes), |id| {
      svn_texts::is_resident_in(state, repo_id, id)
    })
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
/// order.
fn partition_balanced_chunks(
  ops: Vec<PreparedBatchOp>,
  target_chunks: usize,
) -> Vec<Vec<PreparedBatchOp>> {
  let total_weight: usize = ops.iter().map(op_weight).sum();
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
    PreparedBatchOp::File(input) => input.text.len().saturating_add(FILE_CHUNK_OVERHEAD_BYTES),
  }
}

/// Fetches a single non-batchable piece (`Drive::next` fallback wait) with overlapped prefetch.
async fn fetch_fallback_piece(
  conversation: &mut Conversation,
  (repo_id, wanted, drive, rules): (
    RepositoryId,
    slates_svn::reads::Wanted,
    &Drive,
    &PrincipalRules,
  ),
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
    let upcoming = collect_next_upcoming(repo_id, drive, rules);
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

/// Completes the `close-edit` or `abort-edit` client reply exchange matching `Exchange::closing`
/// and `Exchange::aborting`.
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
    DriveOutcome::Failed => return Stepped::End,
  };
  let Some(client_answer) = read_client_edit_answer(stream, conversation, seat).await else {
    return Stepped::End;
  };
  out.clear();
  match (abort_reason, client_answer) {
    (None, ClientEditAnswer::Success) => out.extend_from_slice(EMPTY_SUCCESS),
    (None, ClientEditAnswer::Failure(errors)) => {
      out.extend_from_slice(ABORT_EDIT_WIRE);
      write_client_failure(&errors, out);
    }
    (Some(None), ClientEditAnswer::Success) => {
      write_own_failure(
        SVN_ERR_MALFORMED,
        "Successful edit status returned too soon",
        out,
      );
    }
    (Some(None), ClientEditAnswer::Failure(errors)) => {
      write_client_failure(&errors, out);
    }
    (Some(Some(drive_err)), ClientEditAnswer::Success) => {
      write_own_failure(drive_err.code, &drive_err.message, out);
    }
    (Some(Some(drive_err)), ClientEditAnswer::Failure(mut errors)) => {
      let mut combined = vec![ClientError::own(drive_err.code, &drive_err.message)];
      combined.append(&mut errors);
      write_client_failure(&combined, out);
    }
  }
  if flush_raw_out(stream, out).await {
    Stepped::Go
  } else {
    Stepped::End
  }
}

/// Decoded client edit response (`( success ( ... ) )` or `( failure ( ... ) )`).
enum ClientEditAnswer {
  Success,
  Failure(Vec<ClientError>),
}

/// One parsed `ra_svn` error tuple `( code message file line )`.
struct ClientError {
  code: u64,
  message: Vec<u8>,
  file: Vec<u8>,
  line: u64,
}

impl ClientError {
  fn own(code: u32, message: &str) -> Self {
    Self {
      code: u64::from(code),
      message: message.as_bytes().to_vec(),
      file: Vec::new(),
      line: 0,
    }
  }
}

/// Reads and parses the client's `ra_svn` response to `close-edit` or `abort-edit`.
async fn read_client_edit_answer(
  stream: &TcpStream,
  conversation: &mut Conversation,
  seat: &Seat,
) -> Option<ClientEditAnswer> {
  let bounds = answer_bounds(conversation.limits);
  loop {
    match Parser::new(bounds).parse(&conversation.input) {
      Ok(Parsed::Item { value, consumed }) => {
        let answer = decode_edit_answer(&value);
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

/// Decodes a client's `( success ( ... ) )` or `( failure ( ( code msg file line ) ... ) )` item.
fn decode_edit_answer(value: &Value<'_>) -> ClientEditAnswer {
  let Value::List(parts) = value else {
    return ClientEditAnswer::Failure(vec![ClientError::own(
      SVN_ERR_MALFORMED,
      "Malformed network data",
    )]);
  };
  let [Value::Word(status), Value::List(params)] = parts.as_slice() else {
    return ClientEditAnswer::Failure(vec![ClientError::own(
      SVN_ERR_MALFORMED,
      "Malformed network data",
    )]);
  };
  if *status == SUCCESS_WORD {
    return ClientEditAnswer::Success;
  }
  if *status != FAILURE_WORD {
    return ClientEditAnswer::Failure(vec![ClientError::own(
      SVN_ERR_MALFORMED,
      &format!("Unknown status '{status}' in command response"),
    )]);
  }
  ClientEditAnswer::Failure(decode_error_list(params))
}

/// Decodes `ra_svn` failure list items matching `exchange.rs`.
fn decode_error_list(params: &[Value<'_>]) -> Vec<ClientError> {
  if params.is_empty() {
    return vec![ClientError::own(SVN_ERR_MALFORMED, "Empty error list")];
  }
  let mut out = Vec::new();
  for entry in params {
    let Value::List(fields) = entry else {
      return vec![ClientError::own(SVN_ERR_MALFORMED, "Malformed error list")];
    };
    let [
      Value::Number(code),
      Value::String(msg),
      Value::String(file),
      Value::Number(line),
    ] = fields.as_slice()
    else {
      return vec![ClientError::own(
        SVN_ERR_MALFORMED,
        "Malformed network data",
      )];
    };
    let status = code & STATUS_BITS;
    if status == u64::from(SVN_ERR_RA_SVN_CMD_ERR) {
      continue;
    }
    out.push(ClientError {
      code: status,
      message: (*msg).to_vec(),
      file: (*file).to_vec(),
      line: *line,
    });
  }
  if out.is_empty() {
    vec![ClientError::own(SVN_ERR_MALFORMED, "Malformed error list")]
  } else {
    out
  }
}

/// Appends one `ra_svn` command failure with a single server error.
fn write_own_failure(code: u32, message: &str, out: &mut Vec<u8>) {
  write_client_failure(&[ClientError::own(code, message)], out);
}

/// Appends `( failure ( ( code msg file line ) ... ) ) ` to `out`.
fn write_client_failure(errors: &[ClientError], out: &mut Vec<u8>) {
  out.extend_from_slice(FAILURE_PREFIX);
  for error in errors {
    out.extend_from_slice(b"( ");
    let _ = ra_svn::write(&Value::Number(error.code), out);
    let _ = ra_svn::write(&Value::String(&error.message), out);
    let _ = ra_svn::write(&Value::String(&error.file), out);
    let _ = ra_svn::write(&Value::Number(error.line), out);
    out.extend_from_slice(b") ");
  }
  out.extend_from_slice(FAILURE_SUFFIX);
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

/// Updates `opened.base_path` after a `reparent` command succeeded (`out` ended with
/// `( success ( ) ) `).
pub(crate) fn apply_reparent_if_succeeded(
  opened: &mut Opened,
  next_base: Option<String>,
  out: &[u8],
) {
  if out.ends_with(EMPTY_SUCCESS) {
    opened.base_path = next_base;
  }
}
