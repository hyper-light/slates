//! Parallelizable `ra_svn` wire batch collection and stateless file-batch encoding (§4.17.4
//! "4. Reads" and "5. The wire", R4, R8, Wave-13 Card 8).
//!
//! Eliminates per-file `Box<FileFrame>` and `VecDeque<Owned>` heap churn on clean directory-add
//! and loopback direct-update file runs (`svn_checkout`, `svn_update_1000`, `svn_update_1`),
//! producing `Send`-safe [`BatchOp`] items with deterministic sequential editor tokens (`d0`,
//! `c1`, ...) that worker pools (`BulkPool`) or inline callers encode byte-for-byte identically to
//! [`super::Drive::next`] + [`crate::report::editor::EditorWriter`].
//!
//! No I/O, no clock, no randomness, no panic.

use std::collections::{BTreeMap, BTreeSet};

use super::super::editor::{
  DECIMAL_DIGITS, DeltaWrites, EditorRefused, SIMPLE_PREFIX_LIMIT, encoding_of, format_decimal,
  simple_insertion_prefix, validate_delta_piece,
};
use super::{
  COMMITTED_DATE, COMMITTED_REV, Call, DirectoryPhase, Drive, DriveFailure, ENTRY_UUID, Frame,
  LAST_AUTHOR, Next, Owned, REVISION_AUTHOR, REVISION_DATE, Sources, entry_revprops,
  property_changes, property_list, target_update,
};
use crate::authz::may_read;
use crate::handshake::ClientCapabilities;
use crate::index::{ContentIdentity, NodeKind, PropertyList, Revision};
use crate::ra_svn::{self, Value};
use crate::reads::{Repository, Wanted};
use crate::svndiff::{Compression, HEADER_LEN, SvndiffError, Version, WINDOW_LIMIT, Window};

/// Format: directory token prefix (`editorp.c` `make_token('d', ...)`).
const DIRECTORY_TOKEN: u8 = b'd';
/// Format: file token prefix (`editorp.c` `make_token('c', ...)`).
const FILE_TOKEN: u8 = b'c';
/// Format: `target-rev` command prefix (`marshal.c`).
const TARGET_REV: &[u8] = b"( target-rev ( ";
/// Format: `open-root` command prefix (`marshal.c`).
const OPEN_ROOT: &[u8] = b"( open-root ( ";
/// Format: `delete-entry` command prefix (`marshal.c`).
const DELETE_ENTRY: &[u8] = b"( delete-entry ( ";
/// Format: `add-dir` command prefix (`marshal.c`).
const ADD_DIR: &[u8] = b"( add-dir ( ";
/// Format: `open-dir` command prefix (`marshal.c`).
const OPEN_DIR: &[u8] = b"( open-dir ( ";
/// Format: `change-dir-prop` command prefix (`marshal.c`).
const CHANGE_DIR_PROP: &[u8] = b"( change-dir-prop ( ";
/// Format: `close-dir` command prefix (`marshal.c`).
const CLOSE_DIR: &[u8] = b"( close-dir ( ";
/// Format: `absent-dir` command prefix (`marshal.c`).
const ABSENT_DIR: &[u8] = b"( absent-dir ( ";
/// Format: `add-file` command prefix (`marshal.c`).
const ADD_FILE: &[u8] = b"( add-file ( ";
/// Format: `open-file` command prefix (`marshal.c`).
const OPEN_FILE: &[u8] = b"( open-file ( ";
/// Format: `change-file-prop` command prefix (`marshal.c`).
const CHANGE_FILE_PROP: &[u8] = b"( change-file-prop ( ";
/// Format: `close-file` command prefix (`marshal.c`).
const CLOSE_FILE: &[u8] = b"( close-file ( ";
/// Format: `absent-file` command prefix (`marshal.c`).
const ABSENT_FILE: &[u8] = b"( absent-file ( ";
/// Format: `textdelta-chunk` command prefix (`marshal.c`).
const TEXTDELTA_CHUNK: &[u8] = b"( textdelta-chunk ( ";
/// Format: `textdelta-end` command prefix (`marshal.c`).
const TEXTDELTA_END: &[u8] = b"( textdelta-end ( ";
/// Format: `apply-textdelta` command prefix (`marshal.c`).
const APPLY_TEXTDELTA: &[u8] = b"( apply-textdelta ( ";
/// Format: complete `close-edit` command (`marshal.c`).
const CLOSE_EDIT: &[u8] = b"( close-edit ( ) ) ";
/// Format: complete `abort-edit` command (`marshal.c`).
const ABORT_EDIT: &[u8] = b"( abort-edit ( ) ) ";
/// Format: nested list start (`marshal.c`).
const START_LIST: &[u8] = b"( ";
/// Format: nested list end (`marshal.c`).
const END_LIST: &[u8] = b") ";
/// Format: command tuple close (`marshal.c`).
const END_COMMAND: &[u8] = b") ) ";
/// Format: empty `svndiff0` stream header emitted when no window precedes `textdelta-end`.
const SVNDIFF0_HEADER: [u8; HEADER_LEN] = *b"SVN\0";
/// Format: lowercase hex digits (`svn_checksum_to_cstring`).
const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";
/// Format: high nibble bit shift in a byte.
const NIBBLE_BITS: u32 = 4;
/// Format: low nibble bit mask in a byte.
const NIBBLE_MASK: u8 = 0x0f;
/// Shape: stack token buffer length (`'d'`/`'c'` + up to `DECIMAL_DIGITS`).
const TOKEN_BYTES: usize = 1 + DECIMAL_DIGITS;
/// Format: MD5 digest rendered as two lowercase hex digits per byte (RFC 1321).
const MD5_HEX_BYTES: usize = 2 * size_of::<[u8; 16]>();
/// Format: RFC 3339 microsecond timestamp (`YYYY-MM-DDTHH:MM:SS.ffffffZ`, `svn_time_to_cstring`).
const ENTRY_DATE_BYTES: usize = b"0000-00-00T00:00:00.000000Z".len();
/// Format: canonical RFC 4122 hyphenated UUID string (`svn_uuid_generate`).
const ENTRY_UUID_STR_BYTES: usize = b"00000000-0000-4000-8000-000000000000".len();
/// Format: count of `svn:entry:*` properties emitted on a file (`committed-rev`, `committed-date`,
/// `last-author`, `uuid`).
const ENTRY_PROP_COUNT: usize = 4;
/// Format: decimal radix for computing exact `ra_svn` string-length and number digit counts.
const DECIMAL_BASE: u64 = 10;
/// Format: two delimiter bytes around an `ra_svn` string payload (`:` after length and trailing
/// space, `protocol` §1).
const STRING_DELIMITERS_BYTES: u64 = 2;
/// Format: single trailing space terminating an `ra_svn` number item (`protocol` §1).
const NUMBER_TRAILER_BYTES: u64 = 1;
/// Format: colon separating an `ra_svn` string's decimal byte length from its payload (`protocol` §1).
const STRING_COLON: u8 = b':';
/// Derived: fixed per-file `ra_svn` wire envelope bytes (`open-file`/`add-file`, four
/// `change-file-prop` entry properties, `apply-textdelta`, `textdelta-end`, and `close-file`
/// command frames, tokens, and fixed-length digest/date/UUID fields) used to pre-size wire chunk
/// allocations and balance `BulkPool` byte weights without arbitrary tuning constants (R3).
pub const FILE_WIRE_ENVELOPE_BYTES: usize = (OPEN_FILE.len()
  + 2 * TOKEN_BYTES
  + START_LIST.len()
  + DECIMAL_DIGITS
  + END_LIST.len()
  + END_COMMAND.len())
  + ENTRY_PROP_COUNT
    * (CHANGE_FILE_PROP.len()
      + TOKEN_BYTES
      + START_LIST.len()
      + END_LIST.len()
      + END_COMMAND.len())
  + (COMMITTED_REV.len()
    + DECIMAL_DIGITS
    + COMMITTED_DATE.len()
    + ENTRY_DATE_BYTES
    + LAST_AUTHOR.len()
    + ENTRY_UUID.len()
    + ENTRY_UUID_STR_BYTES)
  + (APPLY_TEXTDELTA.len()
    + TOKEN_BYTES
    + START_LIST.len()
    + MD5_HEX_BYTES
    + END_LIST.len()
    + END_COMMAND.len())
  + (TEXTDELTA_END.len() + TOKEN_BYTES + END_COMMAND.len())
  + (CLOSE_FILE.len()
    + TOKEN_BYTES
    + START_LIST.len()
    + MD5_HEX_BYTES
    + END_LIST.len()
    + END_COMMAND.len());

/// Typed refusal returned by [`encode_batch_ops_wire`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchEncodeError {
  /// Underlying editor or svndiff encoding refused an operation.
  Editor(EditorRefused),
  /// Output buffer reservation failed (`try_reserve` OOM guard).
  Capacity,
}

impl From<EditorRefused> for BatchEncodeError {
  fn from(error: EditorRefused) -> Self {
    Self::Editor(error)
  }
}

impl std::fmt::Display for BatchEncodeError {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::Editor(err) => write!(f, "batch wire editor refused: {err:?}"),
      Self::Capacity => write!(
        f,
        "batch wire buffer reservation exceeded available capacity"
      ),
    }
  }
}

impl std::error::Error for BatchEncodeError {}

/// Stack-allocated editor node token matching `EditorWriter`'s exact `d<N>` / `c<N>` format.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WireToken {
  bytes: [u8; TOKEN_BYTES],
  len: u8,
}

impl WireToken {
  /// Builds `letter` followed by `number` in base-10 ASCII on the stack.
  fn new(letter: u8, number: u64) -> Self {
    let mut digits = [0u8; DECIMAL_DIGITS];
    let formatted = format_decimal(number, &mut digits);
    let mut bytes = [0u8; TOKEN_BYTES];
    if let Some(first) = bytes.first_mut() {
      *first = letter;
    }
    let tail_end = 1usize.saturating_add(formatted.len());
    if let Some(tail) = bytes.get_mut(1..tail_end) {
      tail.copy_from_slice(formatted);
    }
    Self {
      bytes,
      len: u8::try_from(tail_end).unwrap_or(1),
    }
  }

  /// Borrows the formatted token bytes.
  fn as_bytes(&self) -> &[u8] {
    self.bytes.get(..usize::from(self.len)).unwrap_or_default()
  }
}

/// Returns the negotiated `(Version, Compression)` svndiff encoding for `(capabilities,
/// is_loopback)` (re-export of `editor::encoding_of` for server report runners).
pub fn report_encoding(
  capabilities: &ClientCapabilities,
  is_loopback: bool,
) -> (Version, Compression) {
  encoding_of(capabilities, is_loopback)
}

/// Whether a batched file is newly added or opened against an existing working-copy base revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BatchFileKind {
  /// Newly added file (`add-file` with empty copy-from list and empty `apply-textdelta` base).
  Add,
  /// Modified file under loopback direct updates (`open-file` with `base_rev`, optional `base_md5`,
  /// and whether text bytes differ from the source).
  Open {
    /// Working-copy base revision passed to `open-file`.
    base_rev: Revision,
    /// Base MD5 checksum passed to `apply-textdelta` when `send_text` is true.
    base_md5: Option<[u8; 16]>,
    /// Whether `apply-textdelta` / windows / `textdelta-end` are emitted.
    send_text: bool,
  },
}

/// Complete, `Send`-safe metadata specification for one batched file ready for parallel `ra_svn`
/// wire encoding once its text bytes are attached.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchFileSpec {
  /// Enclosing open directory token id (`d<parent_token_id>`).
  pub parent_token_id: u64,
  /// Reserved file token id (`c<file_token_id>`).
  pub file_token_id: u64,
  /// Editor-relative path (`foo/bar.rs`).
  pub editor_path: String,
  /// Canonical repository target fspath (`/trunk/foo/bar.rs`, or the `link-path` target).
  pub target_path: String,
  /// Add vs direct-update Open mode.
  pub kind: BatchFileKind,
  /// `svn:entry:committed-rev`.
  pub committed_rev: Revision,
  /// `svn:entry:committed-date`: `Some(Some)` set, `Some(None)` delete, `None` omit.
  pub committed_date: Option<Option<Vec<u8>>>,
  /// `svn:entry:last-author`: `Some(Some)` set, `Some(None)` delete, `None` omit.
  pub last_author: Option<Option<Vec<u8>>>,
  /// `svn:entry:uuid`.
  pub uuid: Vec<u8>,
  /// User property changes in canonical name order.
  pub user_props: Vec<(String, Option<Vec<u8>>)>,
  /// Target text identity when non-empty bytes must be attached (`None` for empty or unchanged
  /// text).
  pub text_identity: Option<ContentIdentity>,
  /// Exact byte length of `text_identity` (0 when `text_identity` is `None`).
  pub text_size: u64,
  /// Target text MD5 digest passed to `close-file`.
  pub md5: [u8; 16],
  /// Whether `text_deltas` is enabled on the report (`false` sends empty `SVN\0` header only).
  pub text_deltas: bool,
}

impl BatchFileSpec {
  /// Whether this file emits `apply-textdelta` ... `textdelta-end`.
  pub fn sends_text(&self) -> bool {
    match self.kind {
      BatchFileKind::Add => true,
      BatchFileKind::Open { send_text, .. } => send_text,
    }
  }

  /// Exact mathematical upper bound (in bytes) on the `ra_svn` wire commands produced for this
  /// file, including `add-file`/`open-file`, `svn:entry:*` properties, all `user_props`,
  /// multi-window `textdelta-chunk` headers (`ceil(text_size / WINDOW_LIMIT)`), `textdelta-end`,
  /// and `close-file`. Guarantees `try_reserve` never underestimates or reallocates past its cap.
  pub fn wire_size_bound(&self) -> u64 {
    self.wire_size_bound_for_text(self.text_size)
  }

  /// [`Self::wire_size_bound`] evaluated against an explicit `text_len` payload size (using
  /// `self.text_size.max(text_len)` so callers with an attached buffer never under-reserve).
  pub fn wire_size_bound_for_text(&self, text_len: u64) -> u64 {
    let parent_tok_wire = token_wire_len(self.parent_token_id);
    let file_tok_wire = token_wire_len(self.file_token_id);
    let open_bytes = self.open_wire_bytes(parent_tok_wire, file_tok_wire);
    let prop_bytes = self.all_props_wire_bytes(file_tok_wire);
    let delta_bytes = self.delta_wire_bytes(file_tok_wire, self.text_size.max(text_len));
    let close_bytes = u64_len(CLOSE_FILE.len())
      .saturating_add(file_tok_wire)
      .saturating_add(u64_len(START_LIST.len()))
      .saturating_add(string_wire_len(u64_len(MD5_HEX_BYTES)))
      .saturating_add(u64_len(END_LIST.len()))
      .saturating_add(u64_len(END_COMMAND.len()));
    open_bytes
      .saturating_add(prop_bytes)
      .saturating_add(delta_bytes)
      .saturating_add(close_bytes)
  }

  /// Exact wire bytes for `add-file` or `open-file`.
  fn open_wire_bytes(&self, parent_tok_wire: u64, file_tok_wire: u64) -> u64 {
    let path_wire = string_wire_len(u64_len(self.editor_path.len()));
    let (cmd_len, extra) = match self.kind {
      BatchFileKind::Add => (ADD_FILE.len(), 0u64),
      BatchFileKind::Open { base_rev, .. } => (OPEN_FILE.len(), number_wire_len(base_rev)),
    };
    u64_len(cmd_len)
      .saturating_add(path_wire)
      .saturating_add(parent_tok_wire)
      .saturating_add(file_tok_wire)
      .saturating_add(u64_len(START_LIST.len()))
      .saturating_add(extra)
      .saturating_add(u64_len(END_LIST.len()))
      .saturating_add(u64_len(END_COMMAND.len()))
  }

  /// Exact wire bytes for all `svn:entry:*` and `user_props` `change-file-prop` commands.
  fn all_props_wire_bytes(&self, file_tok_wire: u64) -> u64 {
    let mut total = prop_wire_len(
      file_tok_wire,
      u64_len(COMMITTED_REV.len()),
      Some(decimal_digit_count(self.committed_rev)),
    );
    if let Some(date) = &self.committed_date {
      total = total.saturating_add(prop_wire_len(
        file_tok_wire,
        u64_len(COMMITTED_DATE.len()),
        date.as_ref().map(|v| u64_len(v.len())),
      ));
    }
    if let Some(author) = &self.last_author {
      total = total.saturating_add(prop_wire_len(
        file_tok_wire,
        u64_len(LAST_AUTHOR.len()),
        author.as_ref().map(|v| u64_len(v.len())),
      ));
    }
    total = total.saturating_add(prop_wire_len(
      file_tok_wire,
      u64_len(ENTRY_UUID.len()),
      Some(u64_len(self.uuid.len())),
    ));
    for (name, value) in &self.user_props {
      total = total.saturating_add(prop_wire_len(
        file_tok_wire,
        u64_len(name.len()),
        value.as_ref().map(|v| u64_len(v.len())),
      ));
    }
    total
  }

  /// Upper-bound wire bytes for `apply-textdelta`, all `textdelta-chunk`s, and `textdelta-end`.
  fn delta_wire_bytes(&self, file_tok_wire: u64, text_len: u64) -> u64 {
    if !self.sends_text() {
      return 0;
    }
    let has_base_md5 = matches!(
      self.kind,
      BatchFileKind::Open {
        base_md5: Some(_),
        ..
      }
    );
    let apply = u64_len(APPLY_TEXTDELTA.len())
      .saturating_add(file_tok_wire)
      .saturating_add(u64_len(START_LIST.len()))
      .saturating_add(if has_base_md5 {
        string_wire_len(u64_len(MD5_HEX_BYTES))
      } else {
        0
      })
      .saturating_add(u64_len(END_LIST.len()))
      .saturating_add(u64_len(END_COMMAND.len()));
    let chunks = if !self.text_deltas || text_len == 0 {
      chunk_wire_len(file_tok_wire, u64_len(HEADER_LEN))
    } else {
      let windows = text_len.div_ceil(WINDOW_LIMIT);
      let prefix_chunk = chunk_wire_len(file_tok_wire, u64_len(SIMPLE_PREFIX_LIMIT));
      let data_overhead = u64_len(TEXTDELTA_CHUNK.len())
        .saturating_add(file_tok_wire)
        .saturating_add(decimal_digit_count(WINDOW_LIMIT))
        .saturating_add(STRING_DELIMITERS_BYTES)
        .saturating_add(u64_len(END_COMMAND.len()));
      let per_window = prefix_chunk.saturating_add(data_overhead);
      text_len.saturating_add(windows.saturating_mul(per_window))
    };
    let end = u64_len(TEXTDELTA_END.len())
      .saturating_add(file_tok_wire)
      .saturating_add(u64_len(END_COMMAND.len()));
    apply.saturating_add(chunks).saturating_add(end)
  }
}

/// Converts a `usize` byte length to `u64` saturating cleanly on every target width.
fn u64_len(len: usize) -> u64 {
  u64::try_from(len).unwrap_or(u64::MAX)
}

/// Base-10 ASCII digit count of `value` (`>= 1`).
fn decimal_digit_count(mut value: u64) -> u64 {
  let mut digits = 1u64;
  while value >= DECIMAL_BASE {
    value /= DECIMAL_BASE;
    digits = digits.saturating_add(1);
  }
  digits
}

/// Exact wire bytes for an `ra_svn` string item (`<len>:<bytes> `).
fn string_wire_len(byte_len: u64) -> u64 {
  decimal_digit_count(byte_len)
    .saturating_add(STRING_DELIMITERS_BYTES)
    .saturating_add(byte_len)
}

/// Exact wire bytes for an `ra_svn` number item (`<value> `).
fn number_wire_len(value: u64) -> u64 {
  decimal_digit_count(value).saturating_add(NUMBER_TRAILER_BYTES)
}

/// Exact wire bytes for a node token string item (`"<prefix><id>"`).
fn token_wire_len(token_id: u64) -> u64 {
  string_wire_len(1u64.saturating_add(decimal_digit_count(token_id)))
}

/// Exact wire bytes for one `change-file-prop` command.
fn prop_wire_len(file_tok_wire: u64, name_len: u64, value_len: Option<u64>) -> u64 {
  u64_len(CHANGE_FILE_PROP.len())
    .saturating_add(file_tok_wire)
    .saturating_add(string_wire_len(name_len))
    .saturating_add(u64_len(START_LIST.len()))
    .saturating_add(value_len.map_or(0, string_wire_len))
    .saturating_add(u64_len(END_LIST.len()))
    .saturating_add(u64_len(END_COMMAND.len()))
}

/// Exact wire bytes for one `textdelta-chunk` command with a payload of `payload_len` bytes.
fn chunk_wire_len(file_tok_wire: u64, payload_len: u64) -> u64 {
  u64_len(TEXTDELTA_CHUNK.len())
    .saturating_add(file_tok_wire)
    .saturating_add(string_wire_len(payload_len))
    .saturating_add(u64_len(END_COMMAND.len()))
}

/// Ordered user-property deltas `(name, Some(value) | None)` for one batched file.
pub type BatchUserProps = Vec<(String, Option<Vec<u8>>)>;

/// Borrowed `svn:entry:*` metadata fields passed to [`write_entry_props`].
struct EntryPropRefs<'a> {
  committed_date: Option<Option<&'a [u8]>>,
  last_author: Option<Option<&'a [u8]>>,
  uuid: &'a [u8],
}

/// One ordered item collected by [`Drive::collect_wire_batch`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BatchOp {
  /// Already-encoded non-file editor bytes (directory open/add/props/close, deletes, absents,
  /// non-`SimpleInsertion` delta pieces, or `close-edit`/`abort-edit`).
  Raw(Vec<u8>),
  /// Eligible `SimpleInsertion` file waiting for its text bytes to be attached and encoded in
  /// parallel.
  File(Box<BatchFileSpec>),
}

/// One file specification paired with its resident/loaded target bytes for parallel encoding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchFileWireInput {
  /// File metadata, properties, and pre-assigned editor tokens.
  pub spec: BatchFileSpec,
  /// Target fulltext bytes (empty when `spec.text_identity.is_none()` or `!spec.text_deltas`).
  pub text: Vec<u8>,
}

/// One fully prepared batch item ready for [`encode_batch_ops_wire`] on a `BulkPool` helper thread
/// or inline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreparedBatchOp {
  /// Pre-encoded non-file wire bytes copied verbatim into the output slab.
  Raw(Vec<u8>),
  /// File metadata + text bytes encoded into `ra_svn` commands in parallel.
  File(Box<BatchFileWireInput>),
}

/// Result of one bounded [`Drive::collect_wire_batch`] collection turn.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CollectedWireBatch {
  /// Ordered operations preserving exact DFS editor semantics.
  pub ops: Vec<BatchOp>,
  /// Number of `BatchOp::File` items inside `ops`.
  pub file_count: usize,
  /// Combined byte size of target texts referenced by `BatchOp::File` items.
  pub text_bytes: u64,
  /// Cumulative byte size of all pre-encoded `BatchOp::Raw` buffers inside `ops`.
  pub raw_bytes: u64,
  /// Cumulative non-text wire overhead (properties, entry metadata, framing) of all
  /// `BatchOp::File` items inside `ops`.
  pub prop_bytes: u64,
  /// Deduplicated canonical repository target fspaths (`t_path`) for every `BatchOp::Raw` editor
  /// call emitted into `ops`, verified against live authz rules if policy changes across async
  /// awaits.
  pub raw_target_paths: Vec<String>,
  /// Non-batchable fallback file waiting for an asynchronous store fetch, if any.
  pub waiting: Option<Wanted>,
  /// Whether `close-edit` was emitted at the end of `ops`.
  pub closed_edit: bool,
  /// Drive failure if `abort-edit` was emitted at the end of `ops`.
  pub aborted: Option<DriveFailure>,
  /// Whether `ops` contains any editor call before which `editorp.c` checks for an early client
  /// answer (`exchange::looks_for_answer`).
  pub has_answer_checked_call: bool,
}

impl CollectedWireBatch {
  /// Combined upper-bound wire bytes accumulated in `ops` (`text_bytes + raw_bytes + prop_bytes`).
  pub fn total_wire_bytes(&self) -> u64 {
    self
      .text_bytes
      .saturating_add(self.raw_bytes)
      .saturating_add(self.prop_bytes)
  }
}

/// Cached `(svn:date, svn:author)` revprop values for one revision.
pub type CachedRevprops = (Option<Vec<u8>>, Option<Vec<u8>>);

/// Property action for one entry revprop (`Some(Some(v))` set, `Some(None)` delete, `None` omit).
pub type RevpropAction<'a> = Option<Option<&'a [u8]>>;

/// Pair of `(svn:entry:committed-date, svn:entry:last-author)` entry revprop actions.
pub type EntryRevpropActions<'a> = (RevpropAction<'a>, RevpropAction<'a>);

/// Interned per-wave repository UUID and per-revision `(committed_date, last_author)` revprop
/// table eliminating per-file heap clones across multi-thousand-file checkout/update waves
/// (`W13.2-D3a`, `A-998`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct BatchSharedMeta {
  /// Repository `svn:entry:uuid` interned once per wave.
  pub uuid: Vec<u8>,
  /// Cached `(svn:date, svn:author)` revprop values indexed by `Revision`.
  pub revprops: BTreeMap<Revision, CachedRevprops>,
}

impl BatchSharedMeta {
  /// Creates an empty wave metadata table carrying `uuid` once.
  pub fn new(uuid: Vec<u8>) -> Self {
    Self {
      uuid,
      revprops: BTreeMap::new(),
    }
  }

  /// Resolves `svn:entry:committed-date` and `svn:entry:last-author` prop actions for `created`
  /// matching `super::entry_revprops` exactly (`Some(Some)` set, `Some(None)` delete, `None` omit).
  pub fn entry_revprops(&self, created: Revision, has_source: bool) -> EntryRevpropActions<'_> {
    let (date, author) = self
      .revprops
      .get(&created)
      .map_or((None, None), |(d, a)| (d.as_deref(), a.as_deref()));
    (
      (date.is_some() || has_source).then_some(date),
      (author.is_some() || has_source).then_some(author),
    )
  }

  /// Clones `uuid` and ONLY the `revprops` entries referenced by `FusedBatchOp::File` ops in
  /// `ops`, keeping each `BulkPool` worker's owned metadata minimal.
  pub fn slice_for_ops(&self, ops: &[FusedBatchOp]) -> Self {
    let mut revprops = BTreeMap::new();
    for op in ops {
      let FusedBatchOp::File(spec) = op else {
        continue;
      };
      if !revprops.contains_key(&spec.committed_rev)
        && let Some(entry) = self.revprops.get(&spec.committed_rev)
      {
        revprops.insert(spec.committed_rev, entry.clone());
      }
    }
    Self {
      uuid: self.uuid.clone(),
      revprops,
    }
  }

  /// Interns `(svn:date, svn:author)` for `created` once per distinct revision in this wave.
  fn intern_revision<R: Repository + ?Sized>(
    &mut self,
    sources: &Sources<'_, R>,
    created: Revision,
  ) -> Result<(), DriveFailure> {
    if self.revprops.contains_key(&created) {
      return Ok(());
    }
    let date = sources
      .repository
      .revision_property(created, REVISION_DATE)
      .ok_or_else(DriveFailure::corrupt)?;
    let author = sources
      .repository
      .revision_property(created, REVISION_AUTHOR)
      .ok_or_else(DriveFailure::corrupt)?;
    self.revprops.insert(
      created,
      (date.map(<[u8]>::to_vec), author.map(<[u8]>::to_vec)),
    );
    Ok(())
  }
}

/// Compact, `Send`-safe file specification referencing wave-interned [`BatchSharedMeta`] instead
/// of cloning `uuid`, `committed_date`, and `last_author` per file (`W13.2-D3a`, `A-998`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FusedFileSpec {
  /// Enclosing open directory token id (`d<parent_token_id>`).
  pub parent_token_id: u64,
  /// Reserved file token id (`c<file_token_id>`).
  pub file_token_id: u64,
  /// Editor-relative path (`foo/bar.rs`).
  pub editor_path: String,
  /// Canonical repository target fspath (`/trunk/foo/bar.rs`, or the `link-path` target).
  pub target_path: String,
  /// Add vs direct-update Open mode.
  pub kind: BatchFileKind,
  /// `svn:entry:committed-rev`.
  pub committed_rev: Revision,
  /// Whether the file had a related source entry (governs delete-vs-omit when revprops are absent).
  pub has_source: bool,
  /// User property changes in canonical name order.
  pub user_props: BatchUserProps,
  /// Target text identity when non-empty bytes must be attached (`None` for empty or unchanged).
  pub text_identity: Option<ContentIdentity>,
  /// Exact byte length of `text_identity` (0 when `text_identity` is `None`).
  pub text_size: u64,
  /// Target text MD5 digest passed to `close-file`.
  pub md5: [u8; 16],
  /// Whether `text_deltas` is enabled on the report (`false` sends empty `SVN\0` header only).
  pub text_deltas: bool,
}

impl FusedFileSpec {
  /// Whether this file emits `apply-textdelta` ... `textdelta-end`.
  pub fn sends_text(&self) -> bool {
    match self.kind {
      BatchFileKind::Add => true,
      BatchFileKind::Open { send_text, .. } => send_text,
    }
  }

  /// Exact mathematical wire byte length of this file's `ra_svn` commands under `meta` (zero
  /// slack, enabling direct single-copy encoding into a pre-sized worker `wire_slab`).
  pub fn exact_wire_len(&self, meta: &BatchSharedMeta) -> Option<u64> {
    let parent_tok_wire = token_wire_len(self.parent_token_id);
    let file_tok_wire = token_wire_len(self.file_token_id);
    let open = fused_open_wire_bytes(&self.editor_path, self.kind, parent_tok_wire, file_tok_wire);
    let props = self.exact_props_wire_bytes(file_tok_wire, meta);
    let delta = exact_delta_wire_bytes(file_tok_wire, self.kind, self.text_deltas, self.text_size)?;
    let close = exact_close_file_wire_bytes(file_tok_wire);
    open
      .checked_add(props)?
      .checked_add(delta)?
      .checked_add(close)
  }

  /// Exact wire bytes for all `svn:entry:*` (from `meta`) and `user_props` commands.
  fn exact_props_wire_bytes(&self, file_tok_wire: u64, meta: &BatchSharedMeta) -> u64 {
    let (date, author) = meta.entry_revprops(self.committed_rev, self.has_source);
    let mut total = prop_wire_len(
      file_tok_wire,
      u64_len(COMMITTED_REV.len()),
      Some(decimal_digit_count(self.committed_rev)),
    );
    if let Some(date) = date {
      total = total.saturating_add(prop_wire_len(
        file_tok_wire,
        u64_len(COMMITTED_DATE.len()),
        date.map(|v| u64_len(v.len())),
      ));
    }
    if let Some(author) = author {
      total = total.saturating_add(prop_wire_len(
        file_tok_wire,
        u64_len(LAST_AUTHOR.len()),
        author.map(|v| u64_len(v.len())),
      ));
    }
    total = total.saturating_add(prop_wire_len(
      file_tok_wire,
      u64_len(ENTRY_UUID.len()),
      Some(u64_len(meta.uuid.len())),
    ));
    for (name, value) in &self.user_props {
      total = total.saturating_add(prop_wire_len(
        file_tok_wire,
        u64_len(name.len()),
        value.as_ref().map(|v| u64_len(v.len())),
      ));
    }
    total
  }

  /// Materializes an owned [`BatchFileSpec`] from `self` and `meta` for bounded piecewise
  /// fallback under transient `ShardBudget` pressure.
  pub fn into_batch_file_spec(self, meta: &BatchSharedMeta) -> BatchFileSpec {
    let (date, author) = meta.entry_revprops(self.committed_rev, self.has_source);
    BatchFileSpec {
      parent_token_id: self.parent_token_id,
      file_token_id: self.file_token_id,
      editor_path: self.editor_path,
      target_path: self.target_path,
      kind: self.kind,
      committed_rev: self.committed_rev,
      committed_date: date.map(|opt| opt.map(<[u8]>::to_vec)),
      last_author: author.map(|opt| opt.map(<[u8]>::to_vec)),
      uuid: meta.uuid.clone(),
      user_props: self.user_props,
      text_identity: self.text_identity,
      text_size: self.text_size,
      md5: self.md5,
      text_deltas: self.text_deltas,
    }
  }
}

/// One ordered item collected by [`Drive::collect_fused_wire_batch`] referencing wave-interned
/// [`BatchSharedMeta`] (`W13.2-D3a`, `A-998`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FusedBatchOp {
  /// Already-encoded non-file editor bytes.
  Raw(Vec<u8>),
  /// Eligible `SimpleInsertion` file referencing [`BatchSharedMeta`] without per-file clones.
  File(Box<FusedFileSpec>),
}

/// Result of one bounded [`Drive::collect_fused_wire_batch`] collection turn (`W13.2-D3a`,
/// `A-998`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CollectedFusedBatch {
  /// Ordered operations preserving exact DFS editor semantics.
  pub ops: Vec<FusedBatchOp>,
  /// Wave-interned repository UUID and per-revision revprop table.
  pub meta: BatchSharedMeta,
  /// Number of `FusedBatchOp::File` items inside `ops`.
  pub file_count: usize,
  /// Combined byte size of target texts referenced by `FusedBatchOp::File` items.
  pub text_bytes: u64,
  /// Cumulative byte size of all pre-encoded `FusedBatchOp::Raw` buffers inside `ops`.
  pub raw_bytes: u64,
  /// Cumulative non-text wire overhead of all `FusedBatchOp::File` items inside `ops`.
  pub prop_bytes: u64,
  /// Deduplicated canonical repository target fspaths (`t_path`) for every `FusedBatchOp::Raw`.
  pub raw_target_paths: Vec<String>,
  /// Non-batchable fallback file waiting for an asynchronous store fetch, if any.
  pub waiting: Option<Wanted>,
  /// Whether `close-edit` was emitted at the end of `ops`.
  pub closed_edit: bool,
  /// Drive failure if `abort-edit` was emitted at the end of `ops`.
  pub aborted: Option<DriveFailure>,
  /// Whether `ops` contains any editor call before which `editorp.c` checks for an early answer.
  pub has_answer_checked_call: bool,
}

impl CollectedFusedBatch {
  /// Combined exact wire bytes accumulated in `ops` (`text_bytes + raw_bytes + prop_bytes`).
  pub fn total_wire_bytes(&self) -> u64 {
    self
      .text_bytes
      .saturating_add(self.raw_bytes)
      .saturating_add(self.prop_bytes)
  }
}

/// Exact wire bytes for `add-file` or `open-file` given `editor_path`, `kind`, and token wire
/// widths.
fn fused_open_wire_bytes(
  editor_path: &str,
  kind: BatchFileKind,
  parent_tok_wire: u64,
  file_tok_wire: u64,
) -> u64 {
  let path_wire = string_wire_len(u64_len(editor_path.len()));
  let (cmd_len, extra) = match kind {
    BatchFileKind::Add => (ADD_FILE.len(), 0u64),
    BatchFileKind::Open { base_rev, .. } => (OPEN_FILE.len(), number_wire_len(base_rev)),
  };
  u64_len(cmd_len)
    .saturating_add(path_wire)
    .saturating_add(parent_tok_wire)
    .saturating_add(file_tok_wire)
    .saturating_add(u64_len(START_LIST.len()))
    .saturating_add(extra)
    .saturating_add(u64_len(END_LIST.len()))
    .saturating_add(u64_len(END_COMMAND.len()))
}

/// Exact wire bytes for `close-file` with one 32-byte hex MD5 checksum.
fn exact_close_file_wire_bytes(file_tok_wire: u64) -> u64 {
  u64_len(CLOSE_FILE.len())
    .saturating_add(file_tok_wire)
    .saturating_add(u64_len(START_LIST.len()))
    .saturating_add(string_wire_len(u64_len(MD5_HEX_BYTES)))
    .saturating_add(u64_len(END_LIST.len()))
    .saturating_add(u64_len(END_COMMAND.len()))
}

/// Exact wire bytes for `apply-textdelta` and `textdelta-end` around one file's delta windows.
fn exact_delta_envelope_wire_bytes(file_tok_wire: u64, has_base_md5: bool) -> u64 {
  let md5_wire = if has_base_md5 {
    string_wire_len(u64_len(MD5_HEX_BYTES))
  } else {
    0
  };
  let apply = u64_len(APPLY_TEXTDELTA.len())
    .saturating_add(file_tok_wire)
    .saturating_add(u64_len(START_LIST.len()))
    .saturating_add(md5_wire)
    .saturating_add(u64_len(END_LIST.len()))
    .saturating_add(u64_len(END_COMMAND.len()));
  let end = u64_len(TEXTDELTA_END.len())
    .saturating_add(file_tok_wire)
    .saturating_add(u64_len(END_COMMAND.len()));
  apply.saturating_add(end)
}

/// Exact mathematical wire bytes for `apply-textdelta`, every `svndiff0` `SimpleInsertion`
/// `textdelta-chunk` pair, and `textdelta-end` (computing exact `simple_insertion_prefix` length
/// per window with zero slack).
fn exact_delta_wire_bytes(
  file_tok_wire: u64,
  kind: BatchFileKind,
  text_deltas: bool,
  text_len: u64,
) -> Option<u64> {
  let (sends_text, has_base_md5) = match kind {
    BatchFileKind::Add => (true, false),
    BatchFileKind::Open {
      send_text,
      base_md5,
      ..
    } => (send_text, base_md5.is_some()),
  };
  if !sends_text {
    return Some(0);
  }
  let envelope = exact_delta_envelope_wire_bytes(file_tok_wire, has_base_md5);
  let chunks = exact_delta_chunks_wire_bytes(file_tok_wire, text_deltas, text_len)?;
  envelope.checked_add(chunks)
}

/// Exact wire bytes for all `textdelta-chunk` commands of a file with `text_len` bytes.
fn exact_delta_chunks_wire_bytes(
  file_tok_wire: u64,
  text_deltas: bool,
  text_len: u64,
) -> Option<u64> {
  if !text_deltas || text_len == 0 {
    return Some(chunk_wire_len(file_tok_wire, u64_len(HEADER_LEN)));
  }
  let mut remaining = text_len;
  let mut first = true;
  let mut total = 0u64;
  while remaining > 0 {
    let win_u64 = remaining.min(WINDOW_LIMIT);
    let win_usize = usize::try_from(win_u64).ok()?;
    let (_, prefix_len) = simple_insertion_prefix(first, win_usize)?;
    let pair = chunk_wire_len(file_tok_wire, u64_len(prefix_len))
      .checked_add(chunk_wire_len(file_tok_wire, win_u64))?;
    total = total.checked_add(pair)?;
    remaining = remaining.saturating_sub(win_u64);
    first = false;
  }
  Some(total)
}

/// Edit lifecycle phase tracked by [`RaSvnDriveEncoder`], matching `EditorWriter`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WirePhase {
  Begun,
  Targeted,
  Rooted,
  Closed,
  Ended,
}

/// One open node on [`RaSvnDriveEncoder`]'s stack, carrying its canonical repository target path
/// (`t_path`) so live authz checks resolve canonical paths even across `link-path` subtrees and
/// multi-batch `Raw` operations.
#[derive(Clone, Debug, PartialEq, Eq)]
struct OpenWireNode {
  kind: NodeKind,
  token_id: u64,
  t_path: String,
}

/// Stateful `ra_svn` editor wire encoder matching [`crate::report::editor::EditorWriter`] byte for
/// byte while exposing deterministic sequential file-token reservation for parallel `BulkPool`
/// file-batch encoding.
#[derive(Clone, Debug)]
pub struct RaSvnDriveEncoder {
  version: Version,
  compression: Compression,
  absent_entries: bool,
  most_open: usize,
  next_token: u64,
  open: Vec<OpenWireNode>,
  delta: Option<DeltaWrites>,
  delta_header_written: bool,
  open_delta_piece: Option<(usize, usize)>,
  phase: WirePhase,
  window_bytes: Vec<u8>,
}

impl RaSvnDriveEncoder {
  /// Creates an encoder matching `EditorWriter::with_encoding(capabilities, most_open, encoding)`.
  pub fn new(
    capabilities: &ClientCapabilities,
    most_open: usize,
    (version, compression): (Version, Compression),
  ) -> Self {
    Self {
      version,
      compression,
      absent_entries: capabilities.absent_entries,
      most_open,
      next_token: 0,
      open: Vec::new(),
      delta: None,
      delta_header_written: false,
      open_delta_piece: None,
      phase: WirePhase::Begun,
      window_bytes: Vec::new(),
    }
  }

  /// Whether a multi-piece `Call::DeltaPiece` `textdelta-chunk` string is currently open and
  /// awaiting its remaining bytes before the closing `) ) `.
  pub fn in_delta_piece(&self) -> bool {
    self.open_delta_piece.is_some()
  }

  /// Whether one more open node (a batched file) can be opened and closed within `most_open` and
  /// `u64` token limits without error.
  fn can_reserve_file(&self) -> bool {
    self.phase == WirePhase::Rooted
      && self.delta.is_none()
      && self.open.len() < self.most_open
      && self.next_token.checked_add(1).is_some()
      && self
        .open
        .last()
        .is_some_and(|node| node.kind == NodeKind::Directory)
  }

  /// Iterates the canonical repository `t_path`s of all currently open directories and files.
  pub fn open_paths(&self) -> impl Iterator<Item = &str> {
    self.open.iter().map(|node| node.t_path.as_str())
  }

  /// Returns the enclosing open directory's token number.
  pub fn current_dir_token(&self) -> Result<u64, EditorRefused> {
    Ok(self.current_dir_node()?.token_id)
  }

  /// Peeks `(parent_token_id, next_file_token_id)` without advancing `next_token`, so a candidate
  /// file's [`BatchFileSpec::wire_size_bound`] can be verified against `max_bytes` before committing.
  fn peek_file_tokens(&self) -> Result<(u64, u64), EditorRefused> {
    let parent_token_id = self.current_dir_token()?;
    if self.open.len() >= self.most_open || self.next_token.checked_add(1).is_none() {
      return Err(EditorRefused::TooDeep);
    }
    Ok((parent_token_id, self.next_token))
  }

  /// Returns the canonical repository `t_path` of the innermost currently open node (even while a
  /// textdelta is active on an open file).
  fn current_open_path(&self) -> Result<&str, EditorRefused> {
    if self.phase != WirePhase::Rooted {
      return Err(EditorRefused::OutOfOrder);
    }
    self
      .open
      .last()
      .map(|node| node.t_path.as_str())
      .ok_or(EditorRefused::OutOfOrder)
  }

  /// Returns the enclosing open directory node on the stack.
  fn current_dir_node(&self) -> Result<&OpenWireNode, EditorRefused> {
    let node = self.innermost()?;
    match node.kind {
      NodeKind::Directory => Ok(node),
      NodeKind::File => Err(EditorRefused::OutOfOrder),
    }
  }

  /// Reserves the next sequential file token id (`c<N>`) for a self-contained batched file that
  /// opens and closes inside the current open directory.
  pub fn reserve_file_token(&mut self) -> Result<u64, EditorRefused> {
    let _ = self.current_dir_token()?;
    if self.open.len() >= self.most_open || self.next_token.checked_add(1).is_none() {
      return Err(EditorRefused::TooDeep);
    }
    let id = self.next_token;
    self.next_token = self.next_token.saturating_add(1);
    Ok(id)
  }

  /// Appends `call`'s exact `ra_svn` wire bytes to `out` (atomic on error).
  ///
  /// # Errors
  /// [`EditorRefused`] if `call` violates editor ordering, depth, or svndiff bounds.
  pub fn write_call(&mut self, call: &Call<'_>, out: &mut Vec<u8>) -> Result<(), EditorRefused> {
    let start = out.len();
    let written = self.dispatch(call, out);
    if written.is_err() {
      out.truncate(start);
    }
    written
  }

  /// Dispatches one editor [`Call`] to its wire formatter.
  fn dispatch(&mut self, call: &Call<'_>, out: &mut Vec<u8>) -> Result<(), EditorRefused> {
    match *call {
      Call::TargetRevision(revision) => self.target_revision(revision, out),
      Call::OpenRoot { base, node } => self.open_root(base, node.repository_path, out),
      Call::Open {
        kind,
        path,
        base,
        node,
      } => self.open_entry(kind, path, node.repository_path, base, out),
      Call::Add {
        kind,
        path,
        copy_from,
        node,
      } => self.add_entry(kind, path, node.repository_path, copy_from, out),
      Call::Delete { path, revision } => self.delete_entry(path, revision, out),
      Call::Absent { kind, path } => self.absent_entry(kind, path, out),
      Call::ChangeProperty { name, value } => self.change_property(name, value, out),
      Call::EntryProperties {
        committed_rev,
        committed_date,
        last_author,
        uuid,
      } => self.entry_properties(committed_rev, committed_date, last_author, uuid, out),
      Call::ApplyTextDelta { base_md5 } => self.apply_text_delta(base_md5, out),
      Call::Window(window) => self.window(window, out),
      Call::DeltaPiece { write, at, bytes } => self.delta_piece((write, at, bytes), out),
      Call::SimpleInsertion { header, bytes } => self.simple_insertion(header, bytes, out),
      Call::TextDeltaEnd => self.text_delta_end(out),
      Call::CloseFile { md5 } => self.close_file(&md5, out),
      Call::CloseDirectory => self.close_directory(out),
      Call::CloseEdit => self.close_edit(out),
      Call::AbortEdit => self.abort_edit(out),
    }
  }

  fn target_revision(
    &mut self,
    revision: Revision,
    out: &mut Vec<u8>,
  ) -> Result<(), EditorRefused> {
    if self.phase != WirePhase::Begun {
      return Err(EditorRefused::OutOfOrder);
    }
    out.extend_from_slice(TARGET_REV);
    write_number(revision, out)?;
    out.extend_from_slice(END_COMMAND);
    self.phase = WirePhase::Targeted;
    Ok(())
  }

  fn open_root(
    &mut self,
    base: Option<Revision>,
    t_path: &str,
    out: &mut Vec<u8>,
  ) -> Result<(), EditorRefused> {
    if !matches!(self.phase, WirePhase::Begun | WirePhase::Targeted) {
      return Err(EditorRefused::OutOfOrder);
    }
    let root = self.next_node(NodeKind::Directory, t_path)?;
    let token = token_of(&root);
    out.extend_from_slice(OPEN_ROOT);
    write_optional_revision(base, out)?;
    write_string(token.as_bytes(), out)?;
    out.extend_from_slice(END_COMMAND);
    self.push(root);
    self.phase = WirePhase::Rooted;
    Ok(())
  }

  fn open_entry(
    &mut self,
    kind: NodeKind,
    path: &str,
    t_path: &str,
    base: Option<Revision>,
    out: &mut Vec<u8>,
  ) -> Result<(), EditorRefused> {
    let parent = WireToken::new(DIRECTORY_TOKEN, self.current_dir_token()?);
    let child = self.next_node(kind, t_path)?;
    let child_tok = token_of(&child);
    out.extend_from_slice(match kind {
      NodeKind::Directory => OPEN_DIR,
      NodeKind::File => OPEN_FILE,
    });
    write_string(path.as_bytes(), out)?;
    write_string(parent.as_bytes(), out)?;
    write_string(child_tok.as_bytes(), out)?;
    write_optional_revision(base, out)?;
    out.extend_from_slice(END_COMMAND);
    self.push(child);
    Ok(())
  }

  fn add_entry(
    &mut self,
    kind: NodeKind,
    path: &str,
    t_path: &str,
    copy_from: Option<(&str, Revision)>,
    out: &mut Vec<u8>,
  ) -> Result<(), EditorRefused> {
    let parent = WireToken::new(DIRECTORY_TOKEN, self.current_dir_token()?);
    let child = self.next_node(kind, t_path)?;
    let child_tok = token_of(&child);
    out.extend_from_slice(match kind {
      NodeKind::Directory => ADD_DIR,
      NodeKind::File => ADD_FILE,
    });
    write_string(path.as_bytes(), out)?;
    write_string(parent.as_bytes(), out)?;
    write_string(child_tok.as_bytes(), out)?;
    out.extend_from_slice(START_LIST);
    if let Some((source, revision)) = copy_from {
      write_string(source.as_bytes(), out)?;
      write_number(revision, out)?;
    }
    out.extend_from_slice(END_LIST);
    out.extend_from_slice(END_COMMAND);
    self.push(child);
    Ok(())
  }

  fn delete_entry(
    &self,
    path: &str,
    revision: Option<Revision>,
    out: &mut Vec<u8>,
  ) -> Result<(), EditorRefused> {
    let parent = WireToken::new(DIRECTORY_TOKEN, self.current_dir_token()?);
    out.extend_from_slice(DELETE_ENTRY);
    write_string(path.as_bytes(), out)?;
    write_optional_revision(revision, out)?;
    write_string(parent.as_bytes(), out)?;
    out.extend_from_slice(END_COMMAND);
    Ok(())
  }

  fn absent_entry(
    &self,
    kind: NodeKind,
    path: &str,
    out: &mut Vec<u8>,
  ) -> Result<(), EditorRefused> {
    let parent = WireToken::new(DIRECTORY_TOKEN, self.current_dir_token()?);
    if !self.absent_entries {
      return Ok(());
    }
    out.extend_from_slice(match kind {
      NodeKind::Directory => ABSENT_DIR,
      NodeKind::File => ABSENT_FILE,
    });
    write_string(path.as_bytes(), out)?;
    write_string(parent.as_bytes(), out)?;
    out.extend_from_slice(END_COMMAND);
    Ok(())
  }

  fn change_property(
    &self,
    name: &str,
    value: Option<&[u8]>,
    out: &mut Vec<u8>,
  ) -> Result<(), EditorRefused> {
    let node = self.innermost()?;
    let token = token_of(node);
    write_node_prop(node.kind, token.as_bytes(), name, value, out)
  }

  fn entry_properties(
    &self,
    committed_rev: Revision,
    committed_date: Option<Option<&[u8]>>,
    last_author: Option<Option<&[u8]>>,
    uuid: &[u8],
    out: &mut Vec<u8>,
  ) -> Result<(), EditorRefused> {
    let node = self.innermost()?;
    let token = token_of(node);
    write_entry_props(
      node.kind,
      token.as_bytes(),
      committed_rev,
      EntryPropRefs {
        committed_date,
        last_author,
        uuid,
      },
      out,
    )
  }

  fn apply_text_delta(
    &mut self,
    base_md5: Option<[u8; 16]>,
    out: &mut Vec<u8>,
  ) -> Result<(), EditorRefused> {
    let token = WireToken::new(FILE_TOKEN, self.current_file_token()?);
    write_apply_textdelta(token.as_bytes(), base_md5, out)?;
    self.delta = Some(DeltaWrites::new(self.version));
    self.delta_header_written = false;
    self.open_delta_piece = None;
    Ok(())
  }

  fn window(&mut self, window: &Window, out: &mut Vec<u8>) -> Result<(), EditorRefused> {
    let (WirePhase::Rooted, Some(node), Some(delta), None) = (
      self.phase,
      self.open.last(),
      self.delta.as_mut(),
      self.open_delta_piece,
    ) else {
      return Err(EditorRefused::OutOfOrder);
    };
    if node.kind != NodeKind::File {
      return Err(EditorRefused::OutOfOrder);
    }
    let token = WireToken::new(FILE_TOKEN, node.token_id);
    let mut writes = delta.clone();
    let window_writes = writes
      .window(window, self.compression, &mut self.window_bytes)
      .map_err(EditorRefused::Window)?;
    for write in window_writes.iter() {
      write_chunk(token.as_bytes(), write, out)?;
    }
    *delta = writes;
    self.delta_header_written = true;
    Ok(())
  }

  fn simple_insertion(
    &mut self,
    header: bool,
    bytes: &[u8],
    out: &mut Vec<u8>,
  ) -> Result<(), EditorRefused> {
    let (WirePhase::Rooted, Some(node), Some(_), None) = (
      self.phase,
      self.open.last(),
      &self.delta,
      self.open_delta_piece,
    ) else {
      return Err(EditorRefused::OutOfOrder);
    };
    if node.kind != NodeKind::File {
      return Err(EditorRefused::OutOfOrder);
    }
    let token = WireToken::new(FILE_TOKEN, node.token_id);
    write_simple_insertion_window(
      token.as_bytes(),
      header && !self.delta_header_written,
      bytes,
      out,
    )?;
    self.delta_header_written = true;
    Ok(())
  }

  fn delta_piece(
    &mut self,
    (write, at, bytes): (usize, usize, &[u8]),
    out: &mut Vec<u8>,
  ) -> Result<(), EditorRefused> {
    let (WirePhase::Rooted, Some(node), Some(_)) = (self.phase, self.open.last(), &self.delta)
    else {
      return Err(EditorRefused::OutOfOrder);
    };
    if node.kind != NodeKind::File {
      return Err(EditorRefused::OutOfOrder);
    }
    let end = validate_delta_piece(self.open_delta_piece, write, at, bytes.len())?;
    let token = WireToken::new(FILE_TOKEN, node.token_id);
    if self.open_delta_piece.is_none() {
      out.extend_from_slice(TEXTDELTA_CHUNK);
      write_string(token.as_bytes(), out)?;
      let length = u64::try_from(write).map_err(|_| EditorRefused::OutOfOrder)?;
      ra_svn::write_string_head(length, out);
    }
    out.extend_from_slice(bytes);
    if end == write {
      out.push(ra_svn::ITEM_END);
      out.extend_from_slice(END_COMMAND);
    }
    self.open_delta_piece = (end < write).then_some((write, end));
    self.delta_header_written = true;
    Ok(())
  }

  fn text_delta_end(&mut self, out: &mut Vec<u8>) -> Result<(), EditorRefused> {
    let (WirePhase::Rooted, Some(node), Some(delta), None) = (
      self.phase,
      self.open.last(),
      &self.delta,
      self.open_delta_piece,
    ) else {
      return Err(EditorRefused::OutOfOrder);
    };
    if node.kind != NodeKind::File {
      return Err(EditorRefused::OutOfOrder);
    }
    let token = WireToken::new(FILE_TOKEN, node.token_id);
    if !self.delta_header_written
      && let Some(header) = delta.end()
    {
      write_chunk(token.as_bytes(), &header, out)?;
    }
    write_textdelta_end(token.as_bytes(), out)?;
    self.delta = None;
    self.delta_header_written = false;
    self.open_delta_piece = None;
    Ok(())
  }

  fn close_file(&mut self, md5: &[u8; 16], out: &mut Vec<u8>) -> Result<(), EditorRefused> {
    let token = WireToken::new(FILE_TOKEN, self.current_file_token()?);
    write_close_file(token.as_bytes(), md5, out)?;
    self.open.pop();
    Ok(())
  }

  fn close_directory(&mut self, out: &mut Vec<u8>) -> Result<(), EditorRefused> {
    let token = WireToken::new(DIRECTORY_TOKEN, self.current_dir_token()?);
    out.extend_from_slice(CLOSE_DIR);
    write_string(token.as_bytes(), out)?;
    out.extend_from_slice(END_COMMAND);
    self.open.pop();
    Ok(())
  }

  fn close_edit(&mut self, out: &mut Vec<u8>) -> Result<(), EditorRefused> {
    let open = matches!(
      self.phase,
      WirePhase::Begun | WirePhase::Targeted | WirePhase::Rooted
    );
    if !open || !self.open.is_empty() || self.delta.is_some() {
      return Err(EditorRefused::OutOfOrder);
    }
    out.extend_from_slice(CLOSE_EDIT);
    self.phase = WirePhase::Closed;
    Ok(())
  }

  fn abort_edit(&mut self, out: &mut Vec<u8>) -> Result<(), EditorRefused> {
    if self.phase == WirePhase::Ended || self.open_delta_piece.is_some() {
      return Err(EditorRefused::OutOfOrder);
    }
    out.extend_from_slice(ABORT_EDIT);
    self.open.clear();
    self.delta = None;
    self.delta_header_written = false;
    self.open_delta_piece = None;
    self.phase = WirePhase::Ended;
    Ok(())
  }

  fn next_node(&self, kind: NodeKind, t_path: &str) -> Result<OpenWireNode, EditorRefused> {
    if self.open.len() >= self.most_open || self.next_token.checked_add(1).is_none() {
      return Err(EditorRefused::TooDeep);
    }
    Ok(OpenWireNode {
      kind,
      token_id: self.next_token,
      t_path: t_path.to_owned(),
    })
  }

  fn push(&mut self, node: OpenWireNode) {
    self.next_token = self.next_token.saturating_add(1);
    self.open.push(node);
  }

  fn innermost(&self) -> Result<&OpenWireNode, EditorRefused> {
    if self.phase != WirePhase::Rooted || self.delta.is_some() {
      return Err(EditorRefused::OutOfOrder);
    }
    self.open.last().ok_or(EditorRefused::OutOfOrder)
  }

  fn current_file_token(&self) -> Result<u64, EditorRefused> {
    let node = self.innermost()?;
    match node.kind {
      NodeKind::File => Ok(node.token_id),
      NodeKind::Directory => Err(EditorRefused::OutOfOrder),
    }
  }
}

/// Encodes the opening section of one batched file (`add-file`/`open-file`, `svn:entry:*`
/// properties, `user_props`, and `apply-textdelta` when [`BatchFileSpec::sends_text`] is true).
///
/// # Errors
/// [`EditorRefused`] if encoding any item fails.
pub fn encode_batch_file_header(
  spec: &BatchFileSpec,
  out: &mut Vec<u8>,
) -> Result<(), EditorRefused> {
  let parent = WireToken::new(DIRECTORY_TOKEN, spec.parent_token_id);
  let file = WireToken::new(FILE_TOKEN, spec.file_token_id);
  write_batch_file_open(spec, parent.as_bytes(), file.as_bytes(), out)?;
  write_entry_props(
    NodeKind::File,
    file.as_bytes(),
    spec.committed_rev,
    EntryPropRefs {
      committed_date: spec.committed_date.as_ref().map(|d| d.as_deref()),
      last_author: spec.last_author.as_ref().map(|a| a.as_deref()),
      uuid: &spec.uuid,
    },
    out,
  )?;
  for (name, value) in &spec.user_props {
    write_node_prop(NodeKind::File, file.as_bytes(), name, value.as_deref(), out)?;
  }
  if spec.sends_text() {
    let base_md5 = match spec.kind {
      BatchFileKind::Add => None,
      BatchFileKind::Open { base_md5, .. } => base_md5,
    };
    write_apply_textdelta(file.as_bytes(), base_md5, out)?;
  }
  Ok(())
}

/// Encodes one non-empty `svndiff0` simple-insertion window (`1..=WINDOW_LIMIT` bytes) for
/// `file_token_id`, prepending the `SVN\0` header on `first_window`.
///
/// # Errors
/// [`EditorRefused`] if `bytes` exceeds `WINDOW_LIMIT` or encoding fails.
pub fn encode_batch_file_window(
  file_token_id: u64,
  first_window: bool,
  bytes: &[u8],
  out: &mut Vec<u8>,
) -> Result<(), EditorRefused> {
  let file = WireToken::new(FILE_TOKEN, file_token_id);
  write_simple_insertion_window(file.as_bytes(), first_window, bytes, out)
}

/// Encodes the closing section of one batched file (empty `SVN\0` header chunk when
/// `spec.sends_text() && !wrote_window`, `textdelta-end` when `spec.sends_text()`, and
/// `close-file`).
///
/// # Errors
/// [`EditorRefused`] if encoding any item fails.
pub fn encode_batch_file_trailer(
  spec: &BatchFileSpec,
  wrote_window: bool,
  out: &mut Vec<u8>,
) -> Result<(), EditorRefused> {
  let file = WireToken::new(FILE_TOKEN, spec.file_token_id);
  if spec.sends_text() {
    if !wrote_window {
      write_chunk(file.as_bytes(), &SVNDIFF0_HEADER, out)?;
    }
    write_textdelta_end(file.as_bytes(), out)?;
  }
  write_close_file(file.as_bytes(), &spec.md5, out)
}

/// Pure, stateless `ra_svn` wire encoder for one batched file (`spec` + borrowed `text` slice),
/// byte-for-byte identical to `EditorWriter`.
///
/// # Errors
/// [`EditorRefused`] if encoding any item or svndiff window fails.
pub fn encode_batch_file_with_text(
  spec: &BatchFileSpec,
  text: &[u8],
  out: &mut Vec<u8>,
) -> Result<(), EditorRefused> {
  encode_batch_file_header(spec, out)?;
  let mut wrote_window = false;
  if spec.sends_text() && spec.text_deltas && !text.is_empty() {
    let limit = usize::try_from(WINDOW_LIMIT).unwrap_or(usize::MAX);
    for (index, window) in text.chunks(limit).enumerate() {
      encode_batch_file_window(spec.file_token_id, index == 0, window, out)?;
      wrote_window = true;
    }
  }
  encode_batch_file_trailer(spec, wrote_window, out)
}

/// Pure, stateless `ra_svn` wire encoder for one batched file (`add-file`/`open-file` +
/// `change-file-prop` + `apply-textdelta` + `svndiff0` `SimpleInsertion` chunks + `textdelta-end`
/// + `close-file`), byte-for-byte identical to `EditorWriter`.
///
/// # Errors
/// [`EditorRefused`] if encoding any item or svndiff window fails.
pub fn encode_batch_file_wire(
  input: &BatchFileWireInput,
  out: &mut Vec<u8>,
) -> Result<(), EditorRefused> {
  encode_batch_file_with_text(&input.spec, &input.text, out)
}

/// Pure, stateless encoder for a slice of [`PreparedBatchOp`] items, intended to run across
/// `BulkPool` helper threads in parallel (or inline when `workers == 0`) with deterministic
/// per-chunk ordering. Uses [`BatchFileSpec::wire_size_bound_for_text`] so `try_reserve` never
/// underestimates multi-window files or large `user_props`.
///
/// # Errors
/// [`BatchEncodeError`] if buffer reservation fails or any batched file fails to encode.
pub fn encode_batch_ops_wire(ops: &[PreparedBatchOp]) -> Result<Vec<u8>, BatchEncodeError> {
  let reserve_u64 = ops.iter().try_fold(0u64, |acc, op| {
    let op_bytes = match op {
      PreparedBatchOp::Raw(bytes) => u64_len(bytes.len()),
      PreparedBatchOp::File(input) => input
        .spec
        .wire_size_bound_for_text(u64_len(input.text.len())),
    };
    acc.checked_add(op_bytes)
  });
  let reserve = reserve_u64
    .and_then(|total| usize::try_from(total).ok())
    .ok_or(BatchEncodeError::Capacity)?;
  let mut out = Vec::new();
  out
    .try_reserve(reserve)
    .map_err(|_| BatchEncodeError::Capacity)?;
  for op in ops {
    match op {
      PreparedBatchOp::Raw(bytes) => out.extend_from_slice(bytes),
      PreparedBatchOp::File(input) => encode_batch_file_wire(input, &mut out)?,
    }
  }
  Ok(out)
}

/// Pure, stateless encoder for a slice of [`BatchOp`] items referencing a shared deduplicated
/// `texts` table, eliminating `(K - 1)` duplicate-identity clones and intermediate
/// [`PreparedBatchOp`] allocations while reserving exact upper-bound capacity via
/// [`BatchFileSpec::wire_size_bound_for_text`].
///
/// # Errors
/// [`BatchEncodeError`] if buffer reservation fails, a referenced non-empty text identity is
/// absent/mismatched in `texts`, or encoding any file fails.
pub fn encode_batch_chunk_wire(
  ops: &[BatchOp],
  texts: &BTreeMap<ContentIdentity, Vec<u8>>,
) -> Result<Vec<u8>, BatchEncodeError> {
  let reserve_u64 = ops.iter().try_fold(0u64, |acc, op| {
    let op_bytes = match op {
      BatchOp::Raw(bytes) => u64_len(bytes.len()),
      BatchOp::File(spec) => spec.wire_size_bound(),
    };
    acc.checked_add(op_bytes)
  });
  let reserve = reserve_u64
    .and_then(|total| usize::try_from(total).ok())
    .ok_or(BatchEncodeError::Capacity)?;
  let mut out = Vec::new();
  out
    .try_reserve(reserve)
    .map_err(|_| BatchEncodeError::Capacity)?;
  for op in ops {
    match op {
      BatchOp::Raw(bytes) => out.extend_from_slice(bytes),
      BatchOp::File(spec) => {
        let text = lookup_chunk_text(spec, texts)?;
        encode_batch_file_with_text(spec, text, &mut out)?;
      }
    }
  }
  Ok(out)
}

/// Resolves the borrowed text slice for `spec` from `texts`, verifying exact length match.
fn lookup_chunk_text<'a>(
  spec: &BatchFileSpec,
  texts: &'a BTreeMap<ContentIdentity, Vec<u8>>,
) -> Result<&'a [u8], BatchEncodeError> {
  let Some(id) = spec.text_identity else {
    return Ok(&[]);
  };
  let Some(bytes) = texts.get(&id) else {
    return Err(BatchEncodeError::Editor(EditorRefused::OutOfOrder));
  };
  if u64_len(bytes.len()) != spec.text_size {
    return Err(BatchEncodeError::Editor(EditorRefused::OutOfOrder));
  }
  Ok(bytes.as_slice())
}

/// Internal byte sink unifying `Vec<u8>` growth and exact pre-sized `&mut [u8]` slab writes
/// without duplicating `ra_svn` wire encoding or introducing `unsafe`.
trait WireSink {
  /// Appends all bytes of `bytes` to the sink.
  fn put_slice(&mut self, bytes: &[u8]) -> Result<(), EditorRefused>;
  /// Appends a single byte to the sink.
  fn put_byte(&mut self, byte: u8) -> Result<(), EditorRefused>;
}

impl WireSink for Vec<u8> {
  fn put_slice(&mut self, bytes: &[u8]) -> Result<(), EditorRefused> {
    self.extend_from_slice(bytes);
    Ok(())
  }

  fn put_byte(&mut self, byte: u8) -> Result<(), EditorRefused> {
    self.push(byte);
    Ok(())
  }
}

/// Zero-allocation cursor writing directly into a pre-allocated exact-length slice of a worker
/// `wire_slab` (`W13.2-D3a`, `A-998`).
struct SliceWriter<'a> {
  buf: &'a mut [u8],
  pos: usize,
}

impl<'a> SliceWriter<'a> {
  /// Creates a cursor at byte `0` of `buf`.
  fn new(buf: &'a mut [u8]) -> Self {
    Self { buf, pos: 0 }
  }

  /// Verifies that every byte of `self.buf` was written exactly once (`pos == buf.len()`).
  fn finish_exact(self) -> Result<(), EditorRefused> {
    if self.pos == self.buf.len() {
      Ok(())
    } else {
      Err(EditorRefused::OutOfOrder)
    }
  }
}

impl WireSink for SliceWriter<'_> {
  fn put_slice(&mut self, bytes: &[u8]) -> Result<(), EditorRefused> {
    let end = self
      .pos
      .checked_add(bytes.len())
      .ok_or(EditorRefused::OutOfOrder)?;
    let dst = self
      .buf
      .get_mut(self.pos..end)
      .ok_or(EditorRefused::OutOfOrder)?;
    dst.copy_from_slice(bytes);
    self.pos = end;
    Ok(())
  }

  fn put_byte(&mut self, byte: u8) -> Result<(), EditorRefused> {
    let slot = self
      .buf
      .get_mut(self.pos)
      .ok_or(EditorRefused::OutOfOrder)?;
    *slot = byte;
    self.pos = self.pos.saturating_add(1);
    Ok(())
  }
}

/// Encodes one [`FusedFileSpec`] + `meta` + verified `text` bytes directly into exact-length
/// pre-allocated slice `dst` (zero intermediate buffers, zero `unsafe`, exact byte-count check).
///
/// # Errors
/// [`EditorRefused`] if `text` length disagrees with `spec`, encoding fails, or `dst.len()`
/// disagrees with [`FusedFileSpec::exact_wire_len`].
pub fn encode_fused_file_into_slice(
  spec: &FusedFileSpec,
  meta: &BatchSharedMeta,
  text: &[u8],
  dst: &mut [u8],
) -> Result<(), EditorRefused> {
  let mut writer = SliceWriter::new(dst);
  write_fused_file_to(spec, meta, text, &mut writer)?;
  writer.finish_exact()
}

/// Encodes one [`FusedFileSpec`] + `meta` + verified `text` bytes into `out` (`Vec<u8>`),
/// byte-for-byte identical to `EditorWriter` and [`encode_batch_file_with_text`].
///
/// # Errors
/// [`EditorRefused`] if `text` length disagrees with `spec` or encoding fails.
pub fn encode_fused_file_with_text(
  spec: &FusedFileSpec,
  meta: &BatchSharedMeta,
  text: &[u8],
  out: &mut Vec<u8>,
) -> Result<(), EditorRefused> {
  write_fused_file_to(spec, meta, text, out)
}

/// Core generic `ra_svn` file encoder shared between direct-slab [`SliceWriter`] and `Vec<u8>`.
fn write_fused_file_to<S: WireSink>(
  spec: &FusedFileSpec,
  meta: &BatchSharedMeta,
  text: &[u8],
  sink: &mut S,
) -> Result<(), EditorRefused> {
  if u64_len(text.len()) != spec.text_size {
    return Err(EditorRefused::OutOfOrder);
  }
  let parent = WireToken::new(DIRECTORY_TOKEN, spec.parent_token_id);
  let file = WireToken::new(FILE_TOKEN, spec.file_token_id);
  write_fused_open_to(spec, parent.as_bytes(), file.as_bytes(), sink)?;
  write_fused_props_to(spec, meta, file.as_bytes(), sink)?;
  write_fused_delta_to(spec, file.as_bytes(), text, sink)?;
  write_close_file_to(file.as_bytes(), &spec.md5, sink)
}

/// Encodes `add-file` or `open-file` for `spec` into `sink`.
fn write_fused_open_to<S: WireSink>(
  spec: &FusedFileSpec,
  parent: &[u8],
  file: &[u8],
  sink: &mut S,
) -> Result<(), EditorRefused> {
  let (cmd, base_rev) = match spec.kind {
    BatchFileKind::Add => (ADD_FILE, None),
    BatchFileKind::Open { base_rev, .. } => (OPEN_FILE, Some(base_rev)),
  };
  sink.put_slice(cmd)?;
  write_string_to(spec.editor_path.as_bytes(), sink)?;
  write_string_to(parent, sink)?;
  write_string_to(file, sink)?;
  write_optional_rev_trailer_to(base_rev, sink)
}

/// Writes the `( [rev] ) ) ` trailer for `add-file` (`None`) or `open-file` (`Some(rev)`).
fn write_optional_rev_trailer_to<S: WireSink>(
  base_rev: Option<u64>,
  sink: &mut S,
) -> Result<(), EditorRefused> {
  sink.put_slice(START_LIST)?;
  if let Some(rev) = base_rev {
    write_number_to(rev, sink)?;
  }
  sink.put_slice(END_LIST)?;
  sink.put_slice(END_COMMAND)
}

/// Encodes `svn:entry:*` (from `meta`) and `spec.user_props` into `sink`.
fn write_fused_props_to<S: WireSink>(
  spec: &FusedFileSpec,
  meta: &BatchSharedMeta,
  file: &[u8],
  sink: &mut S,
) -> Result<(), EditorRefused> {
  write_fused_entry_props_to(spec, meta, file, sink)?;
  for (name, value) in &spec.user_props {
    write_file_prop_to(file, name, value.as_deref(), sink)?;
  }
  Ok(())
}

/// Encodes the four `svn:entry:*` properties using wave-interned `meta`.
fn write_fused_entry_props_to<S: WireSink>(
  spec: &FusedFileSpec,
  meta: &BatchSharedMeta,
  file: &[u8],
  sink: &mut S,
) -> Result<(), EditorRefused> {
  let (committed_date, last_author) = meta.entry_revprops(spec.committed_rev, spec.has_source);
  let mut digits = [0u8; DECIMAL_DIGITS];
  let rev_bytes = format_decimal(spec.committed_rev, &mut digits);
  write_file_prop_to(file, COMMITTED_REV, Some(rev_bytes), sink)?;
  if let Some(date) = committed_date {
    write_file_prop_to(file, COMMITTED_DATE, date, sink)?;
  }
  if let Some(author) = last_author {
    write_file_prop_to(file, LAST_AUTHOR, author, sink)?;
  }
  write_file_prop_to(file, ENTRY_UUID, Some(&meta.uuid), sink)
}

/// Encodes `apply-textdelta`, `svndiff0` `SimpleInsertion` windows (or empty `SVN\0` header), and
/// `textdelta-end` into `sink` when `spec.sends_text()` is true.
fn write_fused_delta_to<S: WireSink>(
  spec: &FusedFileSpec,
  file: &[u8],
  text: &[u8],
  sink: &mut S,
) -> Result<(), EditorRefused> {
  if !spec.sends_text() {
    return Ok(());
  }
  let base_md5 = match spec.kind {
    BatchFileKind::Add => None,
    BatchFileKind::Open { base_md5, .. } => base_md5,
  };
  write_apply_textdelta_to(file, base_md5, sink)?;
  write_fused_delta_windows_to(file, spec.text_deltas, text, sink)?;
  sink.put_slice(TEXTDELTA_END)?;
  write_string_to(file, sink)?;
  sink.put_slice(END_COMMAND)
}

/// Encodes `apply-textdelta` with optional base MD5 hex checksum into `sink`.
fn write_apply_textdelta_to<S: WireSink>(
  file: &[u8],
  base_md5: Option<[u8; 16]>,
  sink: &mut S,
) -> Result<(), EditorRefused> {
  sink.put_slice(APPLY_TEXTDELTA)?;
  write_string_to(file, sink)?;
  sink.put_slice(START_LIST)?;
  if let Some(digest) = base_md5 {
    write_string_to(&hex_md5(&digest), sink)?;
  }
  sink.put_slice(END_LIST)?;
  sink.put_slice(END_COMMAND)
}

/// Encodes either all `WINDOW_LIMIT` `SimpleInsertion` windows or the empty `SVN\0` header.
fn write_fused_delta_windows_to<S: WireSink>(
  file: &[u8],
  text_deltas: bool,
  text: &[u8],
  sink: &mut S,
) -> Result<(), EditorRefused> {
  if !text_deltas || text.is_empty() {
    return write_chunk_to(file, &SVNDIFF0_HEADER, sink);
  }
  let limit = usize::try_from(WINDOW_LIMIT).unwrap_or(usize::MAX);
  for (index, window) in text.chunks(limit).enumerate() {
    write_simple_insertion_window_to(file, index == 0, window, sink)?;
  }
  Ok(())
}

/// Encodes one `change-file-prop` command into `sink`.
fn write_file_prop_to<S: WireSink>(
  file: &[u8],
  name: &str,
  value: Option<&[u8]>,
  sink: &mut S,
) -> Result<(), EditorRefused> {
  sink.put_slice(CHANGE_FILE_PROP)?;
  write_string_to(file, sink)?;
  write_string_to(name.as_bytes(), sink)?;
  sink.put_slice(START_LIST)?;
  if let Some(val) = value {
    write_string_to(val, sink)?;
  }
  sink.put_slice(END_LIST)?;
  sink.put_slice(END_COMMAND)
}

/// Encodes one `SimpleInsertion` `svndiff0` window pair into `sink`.
fn write_simple_insertion_window_to<S: WireSink>(
  file: &[u8],
  header: bool,
  bytes: &[u8],
  sink: &mut S,
) -> Result<(), EditorRefused> {
  let (prefix, prefix_len) = simple_insertion_prefix(header, bytes.len())
    .ok_or(EditorRefused::Window(SvndiffError::WindowTooLarge))?;
  let header_chunk = prefix
    .get(..prefix_len)
    .ok_or(EditorRefused::Window(SvndiffError::CorruptWindowHeader))?;
  write_chunk_to(file, header_chunk, sink)?;
  write_chunk_to(file, bytes, sink)
}

/// Encodes one `textdelta-chunk` command into `sink`.
fn write_chunk_to<S: WireSink>(
  file: &[u8],
  bytes: &[u8],
  sink: &mut S,
) -> Result<(), EditorRefused> {
  sink.put_slice(TEXTDELTA_CHUNK)?;
  write_string_to(file, sink)?;
  write_string_to(bytes, sink)?;
  sink.put_slice(END_COMMAND)
}

/// Encodes `close-file` into `sink`.
fn write_close_file_to<S: WireSink>(
  file: &[u8],
  md5: &[u8; 16],
  sink: &mut S,
) -> Result<(), EditorRefused> {
  sink.put_slice(CLOSE_FILE)?;
  write_string_to(file, sink)?;
  sink.put_slice(START_LIST)?;
  write_string_to(&hex_md5(md5), sink)?;
  sink.put_slice(END_LIST)?;
  sink.put_slice(END_COMMAND)
}

/// Appends one `ra_svn` string item (`<len>:<bytes> `) into `sink`.
fn write_string_to<S: WireSink>(bytes: &[u8], sink: &mut S) -> Result<(), EditorRefused> {
  let len = u64::try_from(bytes.len()).map_err(|_| EditorRefused::OutOfOrder)?;
  let mut digits = [0u8; DECIMAL_DIGITS];
  sink.put_slice(format_decimal(len, &mut digits))?;
  sink.put_byte(STRING_COLON)?;
  sink.put_slice(bytes)?;
  sink.put_byte(ra_svn::ITEM_END)
}

/// Appends one `ra_svn` number item (`<value> `) into `sink`.
fn write_number_to<S: WireSink>(value: u64, sink: &mut S) -> Result<(), EditorRefused> {
  let mut digits = [0u8; DECIMAL_DIGITS];
  sink.put_slice(format_decimal(value, &mut digits))?;
  sink.put_byte(ra_svn::ITEM_END)
}

/// Outcome of inspecting the top directory frame for a batch-eligible file entry.
enum BatchProbe<T = Box<BatchFileSpec>> {
  /// Eligible file popped and converted into a file specification.
  File(T),
  /// Unchanged or out-of-depth file popped cleanly with zero wire output.
  Skipped,
  /// Eligible file fits in a fresh batch (`<= max_bytes`) but would overflow the current batch;
  /// left unpopped so the next collection turn picks it up cleanly.
  Full,
  /// Entry is not batch-eligible (or exceeds `max_bytes` / pressure hold); fall through to one
  /// bounded `Drive::next` step.
  Fallback,
}

/// Disposition of advancing one fallback `Drive::next` step into `raw`.
enum RawStep {
  /// More editor work remains and output was appended.
  Continue,
  /// Drive paused without emitting a call (e.g. directory listing or diff slice).
  Paused,
  /// Batch must stop (`Waiting`, `CloseEdit`, `AbortEdit`, or `Ended`).
  Stop,
}

impl Drive {
  /// Collects one bounded batch of `ra_svn` wire operations (mixing pre-encoded directory/control
  /// calls with deferred [`BatchFileSpec`] file entries whose text bytes will be fetched and
  /// encoded in parallel across `BulkPool`). Stops once `max_files` files or `max_bytes` of
  /// collected text + raw wire bytes have been gathered, `should_stop()` fires (including during
  /// fallback raw encoding and skipped-entry walks), a non-batchable file needs an async fetch,
  /// or `close-edit`/`abort-edit` is reached.
  ///
  /// # Errors
  /// [`EditorRefused`] if the encoder rejects an out-of-order or overly deep editor call.
  pub fn collect_wire_batch<R: Repository + ?Sized>(
    &mut self,
    encoder: &mut RaSvnDriveEncoder,
    sources: &Sources<'_, R>,
    (max_files, max_bytes): (usize, u64),
    should_stop: impl Fn() -> bool,
  ) -> Result<CollectedWireBatch, EditorRefused> {
    let mut batch = CollectedWireBatch {
      ops: Vec::new(),
      file_count: 0,
      text_bytes: 0,
      raw_bytes: 0,
      prop_bytes: 0,
      raw_target_paths: Vec::new(),
      waiting: None,
      closed_edit: false,
      aborted: None,
      has_answer_checked_call: false,
    };
    let mut raw = Vec::new();
    let mut seen_raw_paths = BTreeSet::new();
    let max_files = max_files.max(1);
    let raw_cap = if max_bytes > 0 {
      max_bytes
    } else {
      WINDOW_LIMIT
    };
    let mut skipped_since_check = 0usize;
    while encoder.in_delta_piece()
      || !batch_limit_reached(&batch, raw.len(), (max_files, raw_cap), &should_stop)
    {
      let step = self.step_wire_batch_once(
        encoder,
        sources,
        max_bytes,
        (
          &mut raw,
          &mut batch,
          &mut seen_raw_paths,
          &mut skipped_since_check,
        ),
        &should_stop,
      )?;
      if !step {
        break;
      }
    }
    flush_raw(&mut raw, &mut batch);
    Ok(batch)
  }

  /// Collects one bounded batch of `ra_svn` wire operations with wave-interned
  /// [`BatchSharedMeta`] (storing `uuid` once per wave and `(svn:date, svn:author)` once per
  /// distinct revision, eliminating per-file clones on multi-thousand-file checkouts/updates;
  /// `W13.2-D3a`, `A-998`).
  ///
  /// Preserves exact DFS ordering, `raw_target_paths` live-authz tracking, mid-`DeltaPiece`
  /// framing, and `should_stop()` cooperative pacing.
  ///
  /// # Errors
  /// [`EditorRefused`] if the encoder rejects an out-of-order or overly deep editor call.
  pub fn collect_fused_wire_batch<R: Repository + ?Sized>(
    &mut self,
    encoder: &mut RaSvnDriveEncoder,
    sources: &Sources<'_, R>,
    (max_files, max_bytes): (usize, u64),
    should_stop: impl Fn() -> bool,
  ) -> Result<CollectedFusedBatch, EditorRefused> {
    let mut batch = CollectedFusedBatch {
      ops: Vec::new(),
      meta: BatchSharedMeta::new(self.uuid.clone()),
      file_count: 0,
      text_bytes: 0,
      raw_bytes: 0,
      prop_bytes: 0,
      raw_target_paths: Vec::new(),
      waiting: None,
      closed_edit: false,
      aborted: None,
      has_answer_checked_call: false,
    };
    let mut raw = Vec::new();
    let mut seen_raw_paths = BTreeSet::new();
    let max_files = max_files.max(1);
    let raw_cap = if max_bytes > 0 {
      max_bytes
    } else {
      WINDOW_LIMIT
    };
    let mut skipped_since_check = 0usize;
    while encoder.in_delta_piece()
      || !fused_batch_limit_reached(&batch, raw.len(), (max_files, raw_cap), &should_stop)
    {
      let step = self.step_fused_batch_once(
        encoder,
        sources,
        max_bytes,
        (
          &mut raw,
          &mut batch,
          &mut seen_raw_paths,
          &mut skipped_since_check,
        ),
        &should_stop,
      )?;
      if !step {
        break;
      }
    }
    flush_fused_raw(&mut raw, &mut batch);
    Ok(batch)
  }

  /// Executes one iteration of [`Self::collect_fused_wire_batch`], returning `false` when the batch
  /// should stop.
  fn step_fused_batch_once<R: Repository + ?Sized>(
    &mut self,
    encoder: &mut RaSvnDriveEncoder,
    sources: &Sources<'_, R>,
    max_bytes: u64,
    (raw, batch, seen_raw_paths, skipped_since_check): (
      &mut Vec<u8>,
      &mut CollectedFusedBatch,
      &mut BTreeSet<String>,
      &mut usize,
    ),
    should_stop: &impl Fn() -> bool,
  ) -> Result<bool, EditorRefused> {
    let current_bytes = batch.total_wire_bytes().saturating_add(u64_len(raw.len()));
    let has_output = !batch.ops.is_empty() || !raw.is_empty();
    match self.try_collect_fused_file(
      encoder,
      sources,
      &mut batch.meta,
      (max_bytes, current_bytes, has_output),
    ) {
      Ok(BatchProbe::File((spec, exact_wire))) => {
        record_fused_file(raw, batch, spec, exact_wire);
        *skipped_since_check = 0;
        return Ok(true);
      }
      Ok(BatchProbe::Full) => return Ok(false),
      Ok(BatchProbe::Skipped) => return Ok(!skipped_should_stop(skipped_since_check, should_stop)),
      Ok(BatchProbe::Fallback) => {}
      Err(failure) => self.fail(failure),
    }
    Ok(
      match self.step_fused_raw_into(encoder, sources, (raw, batch, seen_raw_paths))? {
        RawStep::Continue => true,
        RawStep::Paused => !should_stop(),
        RawStep::Stop => false,
      },
    )
  }

  /// Advances one non-batched [`Drive::next`] step into `raw` for [`Self::collect_fused_wire_batch`].
  fn step_fused_raw_into<R: Repository + ?Sized>(
    &mut self,
    encoder: &mut RaSvnDriveEncoder,
    sources: &Sources<'_, R>,
    (raw, batch, seen_raw_paths): (
      &mut Vec<u8>,
      &mut CollectedFusedBatch,
      &mut BTreeSet<String>,
    ),
  ) -> Result<RawStep, EditorRefused> {
    let target_path = self.target_path.clone();
    match self.next(sources, 1) {
      Next::Paused => Ok(RawStep::Paused),
      Next::Waiting(wanted) => {
        batch.waiting = Some(wanted);
        Ok(RawStep::Stop)
      }
      Next::Ended => Ok(RawStep::Stop),
      Next::Call(call) => {
        if super::super::exchange::looks_for_answer(&call, encoder.absent_entries) {
          batch.has_answer_checked_call = true;
        }
        let is_delete = matches!(call, Call::Delete { .. });
        record_raw_call_paths(
          &call,
          encoder,
          &target_path,
          (&mut batch.raw_target_paths, seen_raw_paths),
        )?;
        let is_close = matches!(call, Call::CloseEdit);
        let is_abort = matches!(call, Call::AbortEdit);
        encoder.write_call(&call, raw)?;
        if is_delete {
          record_deleted_raw_path(
            self.current.as_ref(),
            sources.rules,
            (&mut batch.raw_target_paths, seen_raw_paths),
          );
        }
        if is_close {
          batch.closed_edit = true;
          return Ok(RawStep::Stop);
        }
        if is_abort {
          batch.aborted = self.failure().cloned();
          return Ok(RawStep::Stop);
        }
        Ok(RawStep::Continue)
      }
    }
  }

  /// Probes and builds one interned [`FusedFileSpec`] + exact wire byte length against `meta`.
  fn try_collect_fused_file<R: Repository + ?Sized>(
    &mut self,
    encoder: &mut RaSvnDriveEncoder,
    sources: &Sources<'_, R>,
    meta: &mut BatchSharedMeta,
    (max_bytes, collected_bytes, has_output): (u64, u64, bool),
  ) -> Result<BatchProbe<(Box<FusedFileSpec>, u64)>, DriveFailure> {
    if max_bytes == 0 || !self.can_probe_batch_file(encoder) {
      return Ok(BatchProbe::Fallback);
    }
    let Some((entry, t_entry)) = self.probe_front_file_entry() else {
      return Ok(BatchProbe::Fallback);
    };
    let Some(entry) = entry else {
      pop_front_target(&mut self.frames);
      return Ok(BatchProbe::Skipped);
    };
    let Some(related) = self.relate(&entry, sources) else {
      pop_front_target(&mut self.frames);
      return Ok(BatchProbe::Skipped);
    };
    if let Some(probe) = self.batch_file_fit(
      sources,
      &entry,
      t_entry,
      related,
      (max_bytes, collected_bytes, has_output),
    ) {
      return Ok(map_empty_probe(probe));
    }
    self.reserve_and_build_fused_file(
      encoder,
      sources,
      meta,
      (&entry, t_entry),
      (related, max_bytes, collected_bytes, has_output),
    )
  }

  /// Interns revprops for `t_entry.created`, builds [`FusedFileSpec`], verifies its exact wire
  /// length against `max_bytes`, and only commits token reservation & pops the entry when it fits.
  fn reserve_and_build_fused_file<R: Repository + ?Sized>(
    &mut self,
    encoder: &mut RaSvnDriveEncoder,
    sources: &Sources<'_, R>,
    meta: &mut BatchSharedMeta,
    (entry, t_entry): (&super::EntryUpdate, super::Dirent),
    (related, max_bytes, collected_bytes, has_output): (bool, u64, u64, bool),
  ) -> Result<BatchProbe<(Box<FusedFileSpec>, u64)>, DriveFailure> {
    let Ok((parent_token_id, file_token_id)) = encoder.peek_file_tokens() else {
      return Ok(BatchProbe::Fallback);
    };
    meta.intern_revision(sources, t_entry.created)?;
    let spec = self.build_fused_file_spec(
      sources,
      entry,
      t_entry,
      related,
      (parent_token_id, file_token_id),
    )?;
    let Some(file_wire) = spec.exact_wire_len(meta) else {
      return Ok(BatchProbe::Fallback);
    };
    self.commit_fused_file_probe(
      encoder,
      spec,
      (file_wire, max_bytes, collected_bytes, has_output),
    )
  }

  /// Checks wire fit against `(max_bytes, collected_bytes)`, reserves the file token, pops the
  /// front entry, and updates the direct-window counter.
  fn commit_fused_file_probe(
    &mut self,
    encoder: &mut RaSvnDriveEncoder,
    spec: FusedFileSpec,
    (file_wire, max_bytes, collected_bytes, has_output): (u64, u64, u64, bool),
  ) -> Result<BatchProbe<(Box<FusedFileSpec>, u64)>, DriveFailure> {
    if file_wire > max_bytes {
      return Ok(BatchProbe::Fallback);
    }
    if has_output && collected_bytes.saturating_add(file_wire) > max_bytes {
      return Ok(BatchProbe::Full);
    }
    if encoder.reserve_file_token().is_err() {
      return Ok(BatchProbe::Fallback);
    }
    pop_front_target(&mut self.frames);
    if spec.sends_text() && spec.text_deltas && spec.text_size > 0 {
      let windows = spec.text_size.div_ceil(WINDOW_LIMIT);
      self.direct_svndiff0_windows = self.direct_svndiff0_windows.saturating_add(windows);
    }
    Ok(BatchProbe::File((Box::new(spec), file_wire)))
  }

  /// Builds [`FusedFileSpec`] without cloning `uuid`, `committed_date`, or `last_author`.
  fn build_fused_file_spec<R: Repository + ?Sized>(
    &self,
    sources: &Sources<'_, R>,
    entry: &super::EntryUpdate,
    t_entry: super::Dirent,
    related: bool,
    (parent_token_id, file_token_id): (u64, u64),
  ) -> Result<FusedFileSpec, DriveFailure> {
    let has_source = related && entry.s_path.is_some();
    let user_props = batch_user_props(sources, entry.s_entry.filter(|_| has_source), t_entry)?;
    let (kind, send_text) = batch_file_kind(related, entry.s_rev, entry.s_entry, t_entry);
    let (text_identity, text_size) = if send_text && self.text_deltas {
      match t_entry.text.filter(|t| t.size > 0) {
        Some(text) => (Some(text.identity), text.size),
        None => (None, 0),
      }
    } else {
      (None, 0)
    };
    Ok(FusedFileSpec {
      parent_token_id,
      file_token_id,
      editor_path: entry.e_path.clone(),
      target_path: entry.t_path.clone(),
      kind,
      committed_rev: t_entry.created,
      has_source,
      user_props,
      text_identity,
      text_size,
      md5: t_entry.md5(),
      text_deltas: self.text_deltas,
    })
  }

  /// Executes one iteration of [`Self::collect_wire_batch`], returning `false` when the batch
  /// should stop.
  fn step_wire_batch_once<R: Repository + ?Sized>(
    &mut self,
    encoder: &mut RaSvnDriveEncoder,
    sources: &Sources<'_, R>,
    max_bytes: u64,
    (raw, batch, seen_raw_paths, skipped_since_check): (
      &mut Vec<u8>,
      &mut CollectedWireBatch,
      &mut BTreeSet<String>,
      &mut usize,
    ),
    should_stop: &impl Fn() -> bool,
  ) -> Result<bool, EditorRefused> {
    let current_bytes = batch.total_wire_bytes().saturating_add(u64_len(raw.len()));
    let has_output = !batch.ops.is_empty() || !raw.is_empty();
    match self.try_collect_batch_file(encoder, sources, (max_bytes, current_bytes, has_output)) {
      Ok(BatchProbe::File(spec)) => {
        record_batched_file(raw, batch, spec);
        *skipped_since_check = 0;
        return Ok(true);
      }
      Ok(BatchProbe::Full) => return Ok(false),
      Ok(BatchProbe::Skipped) => return Ok(!skipped_should_stop(skipped_since_check, should_stop)),
      Ok(BatchProbe::Fallback) => {}
      Err(failure) => self.fail(failure),
    }
    Ok(
      match self.step_raw_into(encoder, sources, (raw, batch, seen_raw_paths))? {
        RawStep::Continue => true,
        RawStep::Paused => !should_stop(),
        RawStep::Stop => false,
      },
    )
  }

  /// Advances one non-batched [`Drive::next`] step into `raw`, recording its canonical repository
  /// `t_path`(s) onto `batch.raw_target_paths` so live authz checks cover every `BatchOp::Raw`.
  fn step_raw_into<R: Repository + ?Sized>(
    &mut self,
    encoder: &mut RaSvnDriveEncoder,
    sources: &Sources<'_, R>,
    (raw, batch, seen_raw_paths): (&mut Vec<u8>, &mut CollectedWireBatch, &mut BTreeSet<String>),
  ) -> Result<RawStep, EditorRefused> {
    let target_path = self.target_path.clone();
    match self.next(sources, 1) {
      Next::Paused => Ok(RawStep::Paused),
      Next::Waiting(wanted) => {
        batch.waiting = Some(wanted);
        Ok(RawStep::Stop)
      }
      Next::Ended => Ok(RawStep::Stop),
      Next::Call(call) => {
        if super::super::exchange::looks_for_answer(&call, encoder.absent_entries) {
          batch.has_answer_checked_call = true;
        }
        let is_delete = matches!(call, Call::Delete { .. });
        record_raw_call_paths(
          &call,
          encoder,
          &target_path,
          (&mut batch.raw_target_paths, seen_raw_paths),
        )?;
        let is_close = matches!(call, Call::CloseEdit);
        let is_abort = matches!(call, Call::AbortEdit);
        encoder.write_call(&call, raw)?;
        if is_delete {
          record_deleted_raw_path(
            self.current.as_ref(),
            sources.rules,
            (&mut batch.raw_target_paths, seen_raw_paths),
          );
        }
        if is_close {
          batch.closed_edit = true;
          return Ok(RawStep::Stop);
        }
        if is_abort {
          batch.aborted = self.failure().cloned();
          return Ok(RawStep::Stop);
        }
        Ok(RawStep::Continue)
      }
    }
  }

  /// Attempts to pop and classify the front target entry of the top open directory frame as a
  /// batch-eligible `SimpleInsertion` file (`Add` or loopback direct-update `Open`) within
  /// `max_bytes`.
  fn try_collect_batch_file<R: Repository + ?Sized>(
    &mut self,
    encoder: &mut RaSvnDriveEncoder,
    sources: &Sources<'_, R>,
    (max_bytes, collected_bytes, has_output): (u64, u64, bool),
  ) -> Result<BatchProbe, DriveFailure> {
    if max_bytes == 0 || !self.can_probe_batch_file(encoder) {
      return Ok(BatchProbe::Fallback);
    }
    let Some((entry, t_entry)) = self.probe_front_file_entry() else {
      return Ok(BatchProbe::Fallback);
    };
    let Some(entry) = entry else {
      pop_front_target(&mut self.frames);
      return Ok(BatchProbe::Skipped);
    };
    let Some(related) = self.relate(&entry, sources) else {
      pop_front_target(&mut self.frames);
      return Ok(BatchProbe::Skipped);
    };
    if let Some(probe) = self.batch_file_fit(
      sources,
      &entry,
      t_entry,
      related,
      (max_bytes, collected_bytes, has_output),
    ) {
      return Ok(probe);
    }
    self.reserve_and_build_batch_file(
      encoder,
      sources,
      &entry,
      t_entry,
      (related, max_bytes, collected_bytes, has_output),
    )
  }

  /// Inspects the front target entry of the top directory frame, returning `None` if fallback is
  /// needed, `Some((None, _))` if the entry should be skipped, or `Some((Some(entry), t_entry))`.
  fn probe_front_file_entry(&self) -> Option<(Option<super::EntryUpdate>, super::Dirent)> {
    let Frame::Directory(dir) = self.frames.last()? else {
      return None;
    };
    if dir.phase != DirectoryPhase::Targets {
      return None;
    }
    let (name, &t_entry) = dir.t_entries.first_key_value()?;
    if t_entry.kind != NodeKind::File {
      return None;
    }
    Some((target_update(dir, name, t_entry), t_entry))
  }

  /// Checks eligibility and quick text-size fit for a candidate batched file, returning
  /// `Some(probe)` if it must fall back or end the current batch, or `None` to build its full
  /// [`BatchFileSpec`] and check [`BatchFileSpec::wire_size_bound`].
  fn batch_file_fit<R: Repository + ?Sized>(
    &self,
    sources: &Sources<'_, R>,
    entry: &super::EntryUpdate,
    t_entry: super::Dirent,
    related: bool,
    (max_bytes, collected_bytes, has_output): (u64, u64, bool),
  ) -> Option<BatchProbe> {
    if !is_batchable_file(related, entry.s_entry.is_some(), self.uses_direct_updates())
      || !may_read(sources.rules, &entry.t_path)
    {
      return Some(BatchProbe::Fallback);
    }
    let (_, send_text) = batch_file_kind(related, entry.s_rev, entry.s_entry, t_entry);
    let text_size = if send_text && self.text_deltas {
      t_entry.text.map_or(0, |t| t.size)
    } else {
      0
    };
    if text_size > max_bytes {
      return Some(BatchProbe::Fallback);
    }
    if has_output && collected_bytes.saturating_add(text_size) > max_bytes {
      return Some(BatchProbe::Full);
    }
    None
  }

  /// Builds [`BatchFileSpec`] against peeked tokens, checks its exact
  /// [`BatchFileSpec::wire_size_bound`] (covering `user_props` and framing) against `max_bytes`,
  /// and only commits the token reservation and pops the directory entry when it fits.
  fn reserve_and_build_batch_file<R: Repository + ?Sized>(
    &mut self,
    encoder: &mut RaSvnDriveEncoder,
    sources: &Sources<'_, R>,
    entry: &super::EntryUpdate,
    t_entry: super::Dirent,
    (related, max_bytes, collected_bytes, has_output): (bool, u64, u64, bool),
  ) -> Result<BatchProbe, DriveFailure> {
    let Ok((parent_token_id, file_token_id)) = encoder.peek_file_tokens() else {
      return Ok(BatchProbe::Fallback);
    };
    let spec = self.build_batch_file_spec(
      sources,
      entry,
      t_entry,
      related,
      (parent_token_id, file_token_id),
    )?;
    let file_wire = spec.wire_size_bound();
    if file_wire > max_bytes {
      return Ok(BatchProbe::Fallback);
    }
    if has_output && collected_bytes.saturating_add(file_wire) > max_bytes {
      return Ok(BatchProbe::Full);
    }
    if encoder.reserve_file_token().is_err() {
      return Ok(BatchProbe::Fallback);
    }
    pop_front_target(&mut self.frames);
    if spec.sends_text() && spec.text_deltas && spec.text_size > 0 {
      let windows = spec.text_size.div_ceil(WINDOW_LIMIT);
      self.direct_svndiff0_windows = self.direct_svndiff0_windows.saturating_add(windows);
    }
    Ok(BatchProbe::File(Box::new(spec)))
  }

  /// Whether the drive and encoder are in the clean `svndiff0` state eligible for whole-file
  /// parallel batching.
  fn can_probe_batch_file(&self, encoder: &RaSvnDriveEncoder) -> bool {
    self.pending.is_empty()
      && !self.ended
      && self.encoding == (Version::Zero, Compression::Stored)
      && !self.send_copyfrom_args
      && encoder.can_reserve_file()
  }

  /// Builds [`BatchFileSpec`] from an already-validated file update without redundant `dirent()`
  /// lookups.
  fn build_batch_file_spec<R: Repository + ?Sized>(
    &self,
    sources: &Sources<'_, R>,
    entry: &super::EntryUpdate,
    t_entry: super::Dirent,
    related: bool,
    (parent_token_id, file_token_id): (u64, u64),
  ) -> Result<BatchFileSpec, DriveFailure> {
    let has_source = related && entry.s_path.is_some();
    let revprops = entry_revprops(sources, t_entry.created, has_source)?;
    let user_props = batch_user_props(sources, entry.s_entry.filter(|_| has_source), t_entry)?;
    let (kind, send_text) = batch_file_kind(related, entry.s_rev, entry.s_entry, t_entry);
    let (text_identity, text_size) = if send_text && self.text_deltas {
      match t_entry.text.filter(|t| t.size > 0) {
        Some(text) => (Some(text.identity), text.size),
        None => (None, 0),
      }
    } else {
      (None, 0)
    };
    Ok(BatchFileSpec {
      parent_token_id,
      file_token_id,
      editor_path: entry.e_path.clone(),
      target_path: entry.t_path.clone(),
      kind,
      committed_rev: t_entry.created,
      committed_date: revprops.committed_date.map(|opt| opt.map(<[u8]>::to_vec)),
      last_author: revprops.last_author.map(|opt| opt.map(<[u8]>::to_vec)),
      uuid: self.uuid.clone(),
      user_props,
      text_identity,
      text_size,
      md5: t_entry.md5(),
      text_deltas: self.text_deltas,
    })
  }
}

/// Pushes `path` onto `out` if not already tracked in `seen` (fast O(1) duplicate check against
/// `out.last()` for repeated calls on the same open node).
fn push_unique_raw_path(path: &str, out: &mut Vec<String>, seen: &mut BTreeSet<String>) {
  if out.last().is_some_and(|last| last == path) || seen.contains(path) {
    return;
  }
  let owned = path.to_owned();
  seen.insert(owned.clone());
  out.push(owned);
}

/// Records the canonical repository target fspath carried on `Owned::Delete` into
/// `raw_target_paths` ONLY when that path was readable at collection time: mid-stream revocation
/// of a previously readable deleted/linked path still aborts, while already-denied WC entries
/// deleted or replaced in the target revision never trigger false `E170001`.
fn record_deleted_raw_path(
  current: Option<&Owned>,
  rules: Option<&crate::authz::PrincipalRules>,
  (out, seen): (&mut Vec<String>, &mut BTreeSet<String>),
) {
  if let Some(Owned::Delete(_, canonical_t_path, _)) = current
    && may_read(rules, canonical_t_path)
  {
    push_unique_raw_path(canonical_t_path, out, seen);
  }
}

/// Records the canonical repository `t_path`(s) governing `call` into `batch.raw_target_paths`,
/// failing closed (`EditorRefused::OutOfOrder`) if any node-scoped call lacks an open node.
fn record_raw_call_paths(
  call: &Call<'_>,
  encoder: &RaSvnDriveEncoder,
  target_path: &str,
  (out, seen): (&mut Vec<String>, &mut BTreeSet<String>),
) -> Result<(), EditorRefused> {
  match *call {
    Call::TargetRevision(_) | Call::CloseEdit | Call::AbortEdit => {
      push_unique_raw_path(target_path, out, seen);
    }
    Call::OpenRoot { node, .. } | Call::Open { node, .. } => {
      push_unique_raw_path(node.repository_path, out, seen);
    }
    Call::Add {
      node, copy_from, ..
    } => {
      push_unique_raw_path(node.repository_path, out, seen);
      if let Some((copy_src, _)) = copy_from {
        push_unique_raw_path(copy_src, out, seen);
      }
    }
    Call::Delete { .. } | Call::Absent { .. } => {
      let parent = encoder.current_dir_node()?;
      push_unique_raw_path(&parent.t_path, out, seen);
    }
    Call::ChangeProperty { .. }
    | Call::EntryProperties { .. }
    | Call::ApplyTextDelta { .. }
    | Call::Window(_)
    | Call::DeltaPiece { .. }
    | Call::SimpleInsertion { .. }
    | Call::TextDeltaEnd
    | Call::CloseFile { .. }
    | Call::CloseDirectory => {
      let path = encoder.current_open_path()?;
      push_unique_raw_path(path, out, seen);
    }
  }
  Ok(())
}

/// Whether `batch` + buffered `raw_len` bytes has reached its file count, cumulative wire byte
/// cap (`text_bytes + raw_bytes + prop_bytes + raw_len`), or cooperative stop condition.
fn batch_limit_reached(
  batch: &CollectedWireBatch,
  raw_len: usize,
  (max_files, raw_cap): (usize, u64),
  should_stop: &impl Fn() -> bool,
) -> bool {
  let has_output = !batch.ops.is_empty() || raw_len > 0;
  if has_output && should_stop() {
    return true;
  }
  let total_bytes = batch.total_wire_bytes().saturating_add(u64_len(raw_len));
  batch.file_count >= max_files || (has_output && total_bytes >= raw_cap)
}

/// Flushes preceding `raw` wire bytes and appends a newly collected [`BatchFileSpec`], charging
/// both its `text_size` and non-text property/envelope overhead (`prop_bytes`).
fn record_batched_file(
  raw: &mut Vec<u8>,
  batch: &mut CollectedWireBatch,
  spec: Box<BatchFileSpec>,
) {
  flush_raw(raw, batch);
  let file_wire = spec.wire_size_bound();
  batch.text_bytes = batch.text_bytes.saturating_add(spec.text_size);
  batch.prop_bytes = batch
    .prop_bytes
    .saturating_add(file_wire.saturating_sub(spec.text_size));
  batch.file_count = batch.file_count.saturating_add(1);
  batch.has_answer_checked_call = true;
  batch.ops.push(BatchOp::File(spec));
}

/// Tracks consecutive skipped file entries and checks `should_stop()` every [`super::LIST_STEP`]
/// skips so unchanged-WC walks yield cooperatively.
fn skipped_should_stop(skipped_since_check: &mut usize, should_stop: &impl Fn() -> bool) -> bool {
  *skipped_since_check = skipped_since_check.saturating_add(1);
  if *skipped_since_check < super::LIST_STEP {
    return false;
  }
  *skipped_since_check = 0;
  should_stop()
}

/// Whether a file update with `(related, has_source_entry, uses_direct_updates)` can be emitted
/// directly without a preceding `Delete` or non-loopback xdelta computation.
fn is_batchable_file(related: bool, has_source_entry: bool, uses_direct_updates: bool) -> bool {
  if related {
    uses_direct_updates
  } else {
    !has_source_entry
  }
}

/// Computes `BatchFileKind` and whether a textdelta is emitted for a validated batchable file.
fn batch_file_kind(
  related: bool,
  s_rev: Revision,
  s_entry: Option<super::Dirent>,
  t_entry: super::Dirent,
) -> (BatchFileKind, bool) {
  if !related {
    return (BatchFileKind::Add, true);
  }
  let Some(source) = s_entry else {
    return (
      BatchFileKind::Open {
        base_rev: s_rev,
        base_md5: None,
        send_text: true,
      },
      true,
    );
  };
  if source.content() == t_entry.content() {
    (
      BatchFileKind::Open {
        base_rev: s_rev,
        base_md5: None,
        send_text: false,
      },
      false,
    )
  } else {
    (
      BatchFileKind::Open {
        base_rev: s_rev,
        base_md5: Some(source.md5()),
        send_text: true,
      },
      true,
    )
  }
}

/// Computes sorted user-property changes for a batched file using already-cached `Dirent`s.
fn batch_user_props<R: Repository + ?Sized>(
  sources: &Sources<'_, R>,
  source: Option<super::Dirent>,
  target: super::Dirent,
) -> Result<BatchUserProps, DriveFailure> {
  if let Some(src) = source {
    if src.properties == target.properties {
      return Ok(Vec::new());
    }
    let src_props = property_list(sources.repository, src.properties)?;
    let dst_props = property_list(sources.repository, target.properties)?;
    return Ok(property_changes(&src_props, &dst_props));
  }
  if target.properties == PropertyList::Empty {
    return Ok(Vec::new());
  }
  let dst_props = property_list(sources.repository, target.properties)?;
  Ok(dst_props.into_iter().map(|(k, v)| (k, Some(v))).collect())
}

/// Pops the first entry of the top directory frame's `t_entries`.
fn pop_front_target(frames: &mut [Frame]) {
  if let Some(Frame::Directory(dir)) = frames.last_mut() {
    let _ = dir.t_entries.pop_first();
  }
}

/// Maps a non-`File` [`BatchProbe`] produced by [`Drive::batch_file_fit`] to another payload type.
fn map_empty_probe<A, B>(probe: BatchProbe<A>) -> BatchProbe<B> {
  match probe {
    BatchProbe::Skipped => BatchProbe::Skipped,
    BatchProbe::Full => BatchProbe::Full,
    BatchProbe::Fallback | BatchProbe::File(_) => BatchProbe::Fallback,
  }
}

/// Whether fused `batch` + buffered `raw_len` bytes has reached its file count, cumulative exact
/// wire byte cap, or cooperative stop condition.
fn fused_batch_limit_reached(
  batch: &CollectedFusedBatch,
  raw_len: usize,
  (max_files, raw_cap): (usize, u64),
  should_stop: &impl Fn() -> bool,
) -> bool {
  let has_output = !batch.ops.is_empty() || raw_len > 0;
  if has_output && should_stop() {
    return true;
  }
  let total_bytes = batch.total_wire_bytes().saturating_add(u64_len(raw_len));
  batch.file_count >= max_files || (has_output && total_bytes >= raw_cap)
}

/// Flushes preceding `raw` wire bytes and appends a newly collected [`FusedFileSpec`].
fn record_fused_file(
  raw: &mut Vec<u8>,
  batch: &mut CollectedFusedBatch,
  spec: Box<FusedFileSpec>,
  file_wire: u64,
) {
  flush_fused_raw(raw, batch);
  batch.text_bytes = batch.text_bytes.saturating_add(spec.text_size);
  batch.prop_bytes = batch
    .prop_bytes
    .saturating_add(file_wire.saturating_sub(spec.text_size));
  batch.file_count = batch.file_count.saturating_add(1);
  batch.has_answer_checked_call = true;
  batch.ops.push(FusedBatchOp::File(spec));
}

/// Moves accumulated `raw` bytes into `batch.ops` as `FusedBatchOp::Raw` when non-empty.
fn flush_fused_raw(raw: &mut Vec<u8>, batch: &mut CollectedFusedBatch) {
  if !raw.is_empty() {
    batch.raw_bytes = batch.raw_bytes.saturating_add(u64_len(raw.len()));
    batch.ops.push(FusedBatchOp::Raw(std::mem::take(raw)));
  }
}

/// Moves accumulated `raw` bytes into `batch.ops` as `BatchOp::Raw` when non-empty, adding its
/// length to `batch.raw_bytes` so flushed `Raw` ops stay charged against `raw_cap`.
fn flush_raw(raw: &mut Vec<u8>, batch: &mut CollectedWireBatch) {
  if !raw.is_empty() {
    batch.raw_bytes = batch.raw_bytes.saturating_add(u64_len(raw.len()));
    batch.ops.push(BatchOp::Raw(std::mem::take(raw)));
  }
}

/// Formats `node`'s token on the stack (`d<N>` or `c<N>`).
fn token_of(node: &OpenWireNode) -> WireToken {
  let letter = match node.kind {
    NodeKind::Directory => DIRECTORY_TOKEN,
    NodeKind::File => FILE_TOKEN,
  };
  WireToken::new(letter, node.token_id)
}

/// Encodes `add-file` or `open-file` for a batched file.
fn write_batch_file_open(
  spec: &BatchFileSpec,
  parent: &[u8],
  file: &[u8],
  out: &mut Vec<u8>,
) -> Result<(), EditorRefused> {
  match spec.kind {
    BatchFileKind::Add => {
      out.extend_from_slice(ADD_FILE);
      write_string(spec.editor_path.as_bytes(), out)?;
      write_string(parent, out)?;
      write_string(file, out)?;
      out.extend_from_slice(START_LIST);
      out.extend_from_slice(END_LIST);
      out.extend_from_slice(END_COMMAND);
    }
    BatchFileKind::Open { base_rev, .. } => {
      out.extend_from_slice(OPEN_FILE);
      write_string(spec.editor_path.as_bytes(), out)?;
      write_string(parent, out)?;
      write_string(file, out)?;
      write_optional_revision(Some(base_rev), out)?;
      out.extend_from_slice(END_COMMAND);
    }
  }
  Ok(())
}

/// Encodes one `SimpleInsertion` `svndiff0` window as two `textdelta-chunk` commands.
fn write_simple_insertion_window(
  file_token: &[u8],
  header: bool,
  bytes: &[u8],
  out: &mut Vec<u8>,
) -> Result<(), EditorRefused> {
  let (prefix, prefix_len) = simple_insertion_prefix(header, bytes.len())
    .ok_or(EditorRefused::Window(SvndiffError::WindowTooLarge))?;
  let header_chunk = prefix
    .get(..prefix_len)
    .ok_or(EditorRefused::Window(SvndiffError::CorruptWindowHeader))?;
  write_chunk(file_token, header_chunk, out)?;
  write_chunk(file_token, bytes, out)
}

/// Encodes the four `svn:entry:*` properties on `token`.
fn write_entry_props(
  kind: NodeKind,
  token: &[u8],
  committed_rev: Revision,
  props: EntryPropRefs<'_>,
  out: &mut Vec<u8>,
) -> Result<(), EditorRefused> {
  let mut digits = [0u8; DECIMAL_DIGITS];
  let rev_bytes = format_decimal(committed_rev, &mut digits);
  write_node_prop(kind, token, COMMITTED_REV, Some(rev_bytes), out)?;
  if let Some(date) = props.committed_date {
    write_node_prop(kind, token, COMMITTED_DATE, date, out)?;
  }
  if let Some(author) = props.last_author {
    write_node_prop(kind, token, LAST_AUTHOR, author, out)?;
  }
  write_node_prop(kind, token, ENTRY_UUID, Some(props.uuid), out)
}

/// Encodes one `change-dir-prop` or `change-file-prop` command.
fn write_node_prop(
  kind: NodeKind,
  token: &[u8],
  name: &str,
  value: Option<&[u8]>,
  out: &mut Vec<u8>,
) -> Result<(), EditorRefused> {
  out.extend_from_slice(match kind {
    NodeKind::Directory => CHANGE_DIR_PROP,
    NodeKind::File => CHANGE_FILE_PROP,
  });
  write_string(token, out)?;
  write_string(name.as_bytes(), out)?;
  out.extend_from_slice(START_LIST);
  if let Some(value) = value {
    write_string(value, out)?;
  }
  out.extend_from_slice(END_LIST);
  out.extend_from_slice(END_COMMAND);
  Ok(())
}

/// Encodes `apply-textdelta`.
fn write_apply_textdelta(
  file_token: &[u8],
  base_md5: Option<[u8; 16]>,
  out: &mut Vec<u8>,
) -> Result<(), EditorRefused> {
  out.extend_from_slice(APPLY_TEXTDELTA);
  write_string(file_token, out)?;
  out.extend_from_slice(START_LIST);
  if let Some(digest) = base_md5 {
    write_string(&hex_md5(&digest), out)?;
  }
  out.extend_from_slice(END_LIST);
  out.extend_from_slice(END_COMMAND);
  Ok(())
}

/// Encodes `textdelta-end`.
fn write_textdelta_end(file_token: &[u8], out: &mut Vec<u8>) -> Result<(), EditorRefused> {
  out.extend_from_slice(TEXTDELTA_END);
  write_string(file_token, out)?;
  out.extend_from_slice(END_COMMAND);
  Ok(())
}

/// Encodes `close-file`.
fn write_close_file(
  file_token: &[u8],
  md5: &[u8; 16],
  out: &mut Vec<u8>,
) -> Result<(), EditorRefused> {
  out.extend_from_slice(CLOSE_FILE);
  write_string(file_token, out)?;
  out.extend_from_slice(START_LIST);
  write_string(&hex_md5(md5), out)?;
  out.extend_from_slice(END_LIST);
  out.extend_from_slice(END_COMMAND);
  Ok(())
}

/// Encodes one `textdelta-chunk`.
fn write_chunk(token: &[u8], bytes: &[u8], out: &mut Vec<u8>) -> Result<(), EditorRefused> {
  out.extend_from_slice(TEXTDELTA_CHUNK);
  write_string(token, out)?;
  write_string(bytes, out)?;
  out.extend_from_slice(END_COMMAND);
  Ok(())
}

/// Appends one `ra_svn` string item.
fn write_string(bytes: &[u8], out: &mut Vec<u8>) -> Result<(), EditorRefused> {
  ra_svn::write(&Value::String(bytes), out).map_err(EditorRefused::Item)
}

/// Appends one `ra_svn` number item.
fn write_number(value: u64, out: &mut Vec<u8>) -> Result<(), EditorRefused> {
  ra_svn::write(&Value::Number(value), out).map_err(EditorRefused::Item)
}

/// Appends an optional revision tuple `( rev? ) `.
fn write_optional_revision(
  revision: Option<Revision>,
  out: &mut Vec<u8>,
) -> Result<(), EditorRefused> {
  out.extend_from_slice(START_LIST);
  if let Some(revision) = revision {
    write_number(revision, out)?;
  }
  out.extend_from_slice(END_LIST);
  Ok(())
}

/// Formats an MD5 digest as 32 lowercase ASCII hex bytes.
fn hex_md5(digest: &[u8; 16]) -> [u8; 32] {
  let mut text = [0u8; 32];
  for (pair, &byte) in text.as_chunks_mut::<2>().0.iter_mut().zip(digest) {
    *pair = [
      HEX_DIGITS
        .get(usize::from(byte >> NIBBLE_BITS))
        .copied()
        .unwrap_or(b'0'),
      HEX_DIGITS
        .get(usize::from(byte & NIBBLE_MASK))
        .copied()
        .unwrap_or(b'0'),
    ];
  }
  text
}
