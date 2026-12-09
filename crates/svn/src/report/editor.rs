//! A drive's calls written as ra_svn's editor commands (§4.17.4 "5. The wire", the reporter's
//! drive; A-616, its second part): byte for byte as `svnserve` writes them through
//! `libsvn_ra_svn/editorp.c`'s editor and `marshal.c`'s `svn_ra_svn__write_cmd_*` (Subversion's
//! `1.14.x` at `d434dc14`; 1.15.0's `editorp.c` alike).
//!
//! What the writer holds to:
//! - **Tokens.** Every opened node gets a token, `d` for a directory and `c` for a file, then a
//!   number from one counter that starts at 0 and counts every open and add in order
//!   (`make_token`). A command on a node names its token; one on an entry names its directory's.
//! - **Absent entries** are written only to a client that announced `absent-entries`; to any other
//!   nothing is written, as `ra_svn_absent_dir` and `ra_svn_absent_file` skip them.
//! - **A text delta** is `apply-textdelta`, then the svndiff stream as `textdelta-chunk`s, then
//!   `textdelta-end`, the chunks as `svndiff.c`'s stream writes make them (`d434dc14` and 1.15.0
//!   alike). A version-0 window of new data alone, no source copy and one instruction, is
//!   `send_simple_insertion_window`'s (89-151, chosen at 259-261): the stream's four-byte header,
//!   when it is not out yet, its integers and its instruction as one chunk, then its new data.
//!   Every other window is `window_handler`'s (250-303): the header as a chunk of its own when it
//!   is not out yet, then up to three chunks, its integers, its instruction section and its
//!   new-data section, each when it is not empty. A delta with no window has the header alone at
//!   its end (the last call's empty window writes it). `DeltaWrites` is the one writer of these
//!   writes: `get-file-revs` sends its deltas through it too, a string for each write, as
//!   `svnserve` does (`crate::reads`, A-613; A-616 continued (7)).
//! - **The svndiff version** is 2, each section LZ4 when that is shorter, to a client that accepts
//!   it; 0 to any other (`svn_ra_svn__svndiff_version`). Never 1, which is zlib: slates sends no
//!   zlib, and every client takes 0 (A-500).
//! - **Order.** A call the editor's order does not allow where it comes is refused, typed, with
//!   nothing written ([`EditorRefused::OutOfOrder`]): the drive's own mistake, never a panic.
//!
//! One difference, in bytes alone: an LZ4 block is `lz4_flex`'s, where `svnserve`'s is liblz4's, so
//! a compressed section may differ while it decodes to the same window. Every section stored
//! uncompressed is `svnserve`'s byte for byte.
//!
//! No I/O, no clock, no randomness, no panic.

#[cfg(test)]
mod tests;

use super::drive::{COMMITTED_DATE, COMMITTED_REV, Call, ENTRY_UUID, LAST_AUTHOR};
use crate::handshake::ClientCapabilities;
use crate::index::{NodeKind, Revision};
use crate::ra_svn::{self, ItemError, Value};
use crate::svndiff::{
  Compression, Encoder, HEADER_LEN, INTEGER_LIMIT, Instruction, SvndiffError, Version,
  WINDOW_LIMIT, Window,
};

/// The first letter of a directory's token.
/// Format: `editorp.c`'s `make_token('d', ...)` in `ra_svn_open_root`, `ra_svn_add_dir` and
/// `ra_svn_open_dir`.
const DIRECTORY_TOKEN: char = 'd';

/// The first letter of a file's token.
/// Format: `editorp.c`'s `make_token('c', ...)` in `ra_svn_add_file` and `ra_svn_open_file`.
const FILE_TOKEN: char = 'c';

/// The start of `target-rev`, before its revision.
/// Format: `marshal.c` `svn_ra_svn__write_cmd_target_rev`.
const TARGET_REV: &[u8] = b"( target-rev ( ";

/// The start of `open-root`, before its revision's list.
/// Format: `marshal.c` `svn_ra_svn__write_cmd_open_root`.
const OPEN_ROOT: &[u8] = b"( open-root ( ";

/// The start of `delete-entry`, before its path.
/// Format: `marshal.c` `svn_ra_svn__write_cmd_delete_entry`.
const DELETE_ENTRY: &[u8] = b"( delete-entry ( ";

/// The start of `add-dir`, before its path.
/// Format: `marshal.c` `svn_ra_svn__write_cmd_add_dir`.
const ADD_DIR: &[u8] = b"( add-dir ( ";

/// The start of `open-dir`, before its path.
/// Format: `marshal.c` `svn_ra_svn__write_cmd_open_dir`.
const OPEN_DIR: &[u8] = b"( open-dir ( ";

/// The start of `change-dir-prop`, before its token.
/// Format: `marshal.c` `svn_ra_svn__write_cmd_change_dir_prop`.
const CHANGE_DIR_PROP: &[u8] = b"( change-dir-prop ( ";

/// The start of `close-dir`, before its token.
/// Format: `marshal.c` `svn_ra_svn__write_cmd_close_dir`.
const CLOSE_DIR: &[u8] = b"( close-dir ( ";

/// The start of `absent-dir`, before its path.
/// Format: `marshal.c` `svn_ra_svn__write_cmd_absent_dir`.
const ABSENT_DIR: &[u8] = b"( absent-dir ( ";

/// The start of `add-file`, before its path.
/// Format: `marshal.c` `svn_ra_svn__write_cmd_add_file`.
const ADD_FILE: &[u8] = b"( add-file ( ";

/// The start of `open-file`, before its path.
/// Format: `marshal.c` `svn_ra_svn__write_cmd_open_file`.
const OPEN_FILE: &[u8] = b"( open-file ( ";

/// The start of `change-file-prop`, before its token.
/// Format: `marshal.c` `svn_ra_svn__write_cmd_change_file_prop`.
const CHANGE_FILE_PROP: &[u8] = b"( change-file-prop ( ";

/// The start of `close-file`, before its token.
/// Format: `marshal.c` `svn_ra_svn__write_cmd_close_file`.
const CLOSE_FILE: &[u8] = b"( close-file ( ";

/// The start of `absent-file`, before its path.
/// Format: `marshal.c` `svn_ra_svn__write_cmd_absent_file`.
const ABSENT_FILE: &[u8] = b"( absent-file ( ";

/// The start of `textdelta-chunk`, before its token.
/// Format: `marshal.c` `svn_ra_svn__write_cmd_textdelta_chunk`.
const TEXTDELTA_CHUNK: &[u8] = b"( textdelta-chunk ( ";

/// The start of `textdelta-end`, before its token.
/// Format: `marshal.c` `svn_ra_svn__write_cmd_textdelta_end`.
const TEXTDELTA_END: &[u8] = b"( textdelta-end ( ";

/// The start of `apply-textdelta`, before its token.
/// Format: `marshal.c` `svn_ra_svn__write_cmd_apply_textdelta`.
const APPLY_TEXTDELTA: &[u8] = b"( apply-textdelta ( ";

/// `close-edit`, whole.
/// Format: `marshal.c` `svn_ra_svn__write_cmd_close_edit`.
const CLOSE_EDIT: &[u8] = b"( close-edit ( ) ) ";

/// `abort-edit`, whole.
/// Format: `marshal.c` `svn_ra_svn__write_cmd_abort_edit`.
const ABORT_EDIT: &[u8] = b"( abort-edit ( ) ) ";

/// The start of a list inside a command.
/// Format: `marshal.c` `svn_ra_svn__start_list`.
const START_LIST: &[u8] = b"( ";

/// The end of a list inside a command.
/// Format: `marshal.c` `svn_ra_svn__end_list`.
const END_LIST: &[u8] = b") ";

/// The end of a command: its parameters' list and the command's own.
/// Format: `marshal.c`'s `writebuf_write_literal(conn, pool, ") ) ")` closing every command.
const END_COMMAND: &[u8] = b") ) ";

/// The digits a digest is written in, lowercase.
/// Format: `svn_checksum_to_cstring`, through `svn__digest_to_cstring`'s lowercase table.
const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

/// The bits of one hexadecimal digit, by which a byte's high digit is shifted down.
/// Format: a byte is two hexadecimal digits of four bits.
const NIBBLE_BITS: u32 = 4;

/// The mask of a byte's low hexadecimal digit.
/// Format: a byte is two hexadecimal digits of four bits.
const NIBBLE_MASK: u8 = 0x0f;

/// The bit an svndiff integer's byte carries when another byte follows it.
/// Format: `notes/svndiff`: "the high bit of each byte is set on all bytes but the last".
const CONTINUATION_BIT: u8 = 0x80;

/// The bits of an svndiff integer one byte carries.
/// Format: `notes/svndiff`: seven bits a byte, the most significant group first.
const GROUP_BITS: u32 = 7;

/// The integers that begin an svndiff window: source view offset and length, target view length,
/// instruction section length, new-data section length.
/// Format: `notes/svndiff` 37-43, the window header.
pub(super) const WINDOW_HEADER_INTEGERS: usize = 5;

/// The selector bits for a new-data copy instruction (`0b10 << 6`).
/// Format: `notes/svndiff` 49, instruction action 2 (copy from new data).
const NEW_SELECTOR: u8 = 0x80;

/// The maximum inline instruction length encoded in the selector byte's low six bits.
/// Format: `notes/svndiff` 50-51, 6-bit length field under 64.
const SHORT_LENGTH_MASK: u8 = 0x3f;

/// The low seven value bits of one svndiff integer byte.
/// Format: `notes/svndiff` 25-27, seven-bit base-128 groups.
const GROUP_MASK: u8 = 0x7f;

/// Decimal radix for formatting revision numbers and tokens on the stack.
/// Format: base-10 ASCII digits `0..=9`.
const DECIMAL_BASE: u64 = 10;

/// Most decimal digits in a `u64` (`u64::MAX` has 20 digits).
/// Shape: `floor(log10(u64::MAX)) + 1 = 20`.
pub(crate) const DECIMAL_DIGITS: usize = 20;

/// Most bytes in a stack-allocated node token (`'d'`/`'c'` + up to 20 decimal digits).
/// Shape: 1 letter prefix + [`DECIMAL_DIGITS`].
const TOKEN_BYTES: usize = 1 + DECIMAL_DIGITS;

/// Exact byte ceiling of an uncompressed `svndiff0` simple-insertion header chunk for target
/// lengths up to [`WINDOW_LIMIT`] (102,400 < 2^21): 4-byte `SVN\0` header + five window-header
/// varints (`source_offset=0` [1] + `source_len=0` [1] + `target_len` [<=3] + `inst_len<=4` [1] +
/// `new_len` [<=3] = 9 bytes) + one `Instruction::New` (1 selector + <=3 length bytes = 4 bytes).
/// Derived: `4 + 1 + 1 + 3 + 1 + 3 + 4 = 17` bytes (`notes/svndiff`, `WINDOW_LIMIT`).
pub(crate) const SIMPLE_PREFIX_LIMIT: usize = HEADER_LEN + 1 + 1 + 3 + 1 + 3 + 4;

/// The `svndiff0` four-byte stream magic header.
/// Format: `notes/svndiff` 14-16, `"SVN\0"` for version 0.
const SVNDIFF0_HEADER: [u8; HEADER_LEN] = *b"SVN\0";

/// Stack-allocated editor node token (`'d'` or `'c'` followed by decimal counter), avoiding per-node
/// heap allocation on checkout and update drives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Token {
  /// UTF-8 ASCII bytes of the token in `bytes[..len]`.
  bytes: [u8; TOKEN_BYTES],
  /// Valid byte length (`2..=TOKEN_BYTES`).
  len: u8,
}

impl Token {
  /// Builds `letter` followed by `number` in decimal on the stack.
  fn new(letter: char, number: u64) -> Self {
    let mut digits = [0u8; DECIMAL_DIGITS];
    let formatted = format_decimal(number, &mut digits);
    let mut bytes = [0u8; TOKEN_BYTES];
    if let Some(first) = bytes.first_mut() {
      *first = u8::try_from(letter).unwrap_or(b'd');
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

  /// Token bytes as a slice.
  fn as_bytes(&self) -> &[u8] {
    self.bytes.get(..usize::from(self.len)).unwrap_or_default()
  }
}

/// Formats `value` in shortest base-10 ASCII inside `digits` and returns the formatted tail slice.
pub(crate) fn format_decimal(value: u64, digits: &mut [u8; DECIMAL_DIGITS]) -> &[u8] {
  let mut rest = value;
  let mut used = 0usize;
  for slot in digits.iter_mut().rev() {
    let [low, ..] = rest.wrapping_rem(DECIMAL_BASE).to_le_bytes();
    *slot = b'0' | low;
    used = used.saturating_add(1);
    rest = rest.wrapping_div(DECIMAL_BASE);
    if rest == 0 {
      break;
    }
  }
  digits
    .get(DECIMAL_DIGITS.saturating_sub(used)..)
    .unwrap_or_default()
}

/// Encodes `value` in svndiff's big-endian 7-bit continuation format into `buf` at `*len`.
fn push_svndiff_int(value: u64, buf: &mut [u8], len: &mut usize) -> bool {
  let mut encoded = [0u8; INTEGER_LIMIT];
  let mut rest = value;
  let mut used = 0usize;
  for slot in encoded.iter_mut().rev() {
    let [low, ..] = rest.to_le_bytes();
    *slot = low & GROUP_MASK;
    used = used.saturating_add(1);
    rest = rest.wrapping_shr(GROUP_BITS);
    if rest == 0 {
      break;
    }
  }
  let slice = encoded
    .get(INTEGER_LIMIT.saturating_sub(used)..)
    .unwrap_or_default();
  let last = slice.len().saturating_sub(1);
  for (index, &digit) in slice.iter().enumerate() {
    let Some(slot) = buf.get_mut(*len) else {
      return false;
    };
    *slot = if index < last {
      digit | CONTINUATION_BIT
    } else {
      digit
    };
    *len = len.saturating_add(1);
  }
  true
}

/// Encodes a single `svndiff0` `Instruction::New` of `target_len` bytes onto the stack.
fn encode_new_instruction(target_len: u64) -> Option<([u8; INTEGER_LIMIT + 1], usize)> {
  let mut inst = [0u8; INTEGER_LIMIT + 1];
  let mut inst_len = 1usize;
  match u8::try_from(target_len) {
    Ok(short) if short <= SHORT_LENGTH_MASK => {
      *inst.first_mut()? = NEW_SELECTOR | short;
    }
    _ => {
      *inst.first_mut()? = NEW_SELECTOR;
      push_svndiff_int(target_len, &mut inst, &mut inst_len).then_some(())?;
    }
  }
  Some((inst, inst_len))
}

/// Encodes the `svndiff0` prefix for a single fulltext simple-insertion window of `length` bytes
/// (`1..=WINDOW_LIMIT`): optional `SVN\0` header, five window integers, and the single
/// `Instruction::New`, all on the stack with zero heap allocation (`svndiff.c`
/// `send_simple_insertion_window`).
pub(crate) fn simple_insertion_prefix(
  header: bool,
  length: usize,
) -> Option<([u8; SIMPLE_PREFIX_LIMIT], usize)> {
  let target_len = u64::try_from(length)
    .ok()
    .filter(|&n| n > 0 && n <= WINDOW_LIMIT)?;
  let (inst, inst_len) = encode_new_instruction(target_len)?;
  let mut prefix = [0u8; SIMPLE_PREFIX_LIMIT];
  let mut prefix_len = 0usize;
  if header {
    prefix
      .get_mut(..HEADER_LEN)?
      .copy_from_slice(&SVNDIFF0_HEADER);
    prefix_len = HEADER_LEN;
  }
  let inst_len_u64 = u64::try_from(inst_len).ok()?;
  for field in [0u64, 0u64, target_len, inst_len_u64, target_len] {
    push_svndiff_int(field, &mut prefix, &mut prefix_len).then_some(())?;
  }
  let end = prefix_len.checked_add(inst_len)?;
  prefix
    .get_mut(prefix_len..end)?
    .copy_from_slice(inst.get(..inst_len)?);
  Some((prefix, end))
}

/// Why a call could not be written; nothing was appended to the output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditorRefused {
  /// A call the editor's order does not allow where it came: a node call with no directory open,
  /// a property change inside a delta, a window outside one, a close of the wrong kind, anything
  /// after the edit ended.
  OutOfOrder,
  /// A node opened past the most nodes the writer holds open at once.
  TooDeep,
  /// A window the svndiff encoder refuses.
  Window(SvndiffError),
  /// An item that could not be written.
  Item(ItemError),
}

/// Where the edit stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
  /// Nothing written yet: the target revision or the root may come.
  Begun,
  /// The target revision written: the root comes next.
  Targeted,
  /// The root opened.
  Rooted,
  /// `close-edit` written: only an `abort-edit` may follow, when the client refuses the edit
  /// (`ra_svn_close_edit` writes one after a failure answers it).
  Closed,
  /// The edit aborted, or closed and answered: nothing more comes.
  Ended,
}

/// A node open now and the token that names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OpenNode {
  /// A directory or a file.
  kind: NodeKind,
  /// Its token, `d` or `c` and its number.
  token: Token,
}

/// Writes one drive's calls as ra_svn's editor commands, holding the tokens of the nodes open.
#[derive(Clone, Debug)]
pub struct EditorWriter {
  /// The svndiff version the client takes.
  version: Version,
  /// How a version-2 window's sections are stored.
  compression: Compression,
  /// Whether the client takes `absent-dir` and `absent-file`.
  absent_entries: bool,
  /// The most nodes open at once, the caller's bound.
  most_open: usize,
  /// The next token's number.
  next_token: u64,
  /// The nodes open now, the innermost last.
  open: Vec<OpenNode>,
  /// The text delta being written, if any: its svndiff stream's writes.
  delta: Option<DeltaWrites>,
  /// Active multi-piece `textdelta-chunk` string `(total_write, next_at)`, guarding against
  /// injecting another command (including `abort-edit` or `textdelta-end`) mid-string.
  open_delta_piece: Option<(usize, usize)>,
  /// Where the edit stands.
  phase: Phase,
  /// One window's encoding, kept between windows.
  window_bytes: Vec<u8>,
}

impl EditorWriter {
  /// A writer for a client that announced `capabilities`, holding at most `most_open` nodes open at
  /// once (the caller's bound: the depth its drive reaches).
  pub fn new(capabilities: &ClientCapabilities, most_open: usize) -> Self {
    Self::with_encoding(capabilities, most_open, encoding_of(capabilities, false))
  }

  /// A writer using explicit svndiff `encoding` (matching the drive's link-aware encoding choice).
  pub fn with_encoding(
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
      open_delta_piece: None,
      phase: Phase::Begun,
      window_bytes: Vec::new(),
    }
  }

  /// Whether a multi-piece `Call::DeltaPiece` `textdelta-chunk` string is currently open and
  /// awaiting its remaining bytes before the closing `) ) `.
  pub fn in_delta_piece(&self) -> bool {
    self.open_delta_piece.is_some()
  }

  /// Appends `call`'s commands to `out`: none, one, or for a window up to four.
  ///
  /// # Errors
  /// [`EditorRefused`]; nothing is appended then, and the writer is as it was.
  pub fn write(&mut self, call: &Call<'_>, out: &mut Vec<u8>) -> Result<(), EditorRefused> {
    let start = out.len();
    let written = self.dispatch(call, out);
    if written.is_err() {
      out.truncate(start);
    }
    written
  }

  /// Writes one call; each arm checks the order before it writes or changes anything.
  fn dispatch(&mut self, call: &Call<'_>, out: &mut Vec<u8>) -> Result<(), EditorRefused> {
    match *call {
      Call::TargetRevision(revision) => self.target_revision(revision, out),
      Call::OpenRoot { base, .. } => self.open_root(base, out),
      Call::Open {
        kind, path, base, ..
      } => self.open_entry(kind, path, base, out),
      Call::Add {
        kind,
        path,
        copy_from,
        ..
      } => self.add_entry(kind, path, copy_from, out),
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

  /// `target-rev`: before anything else.
  fn target_revision(
    &mut self,
    revision: Revision,
    out: &mut Vec<u8>,
  ) -> Result<(), EditorRefused> {
    if self.phase != Phase::Begun {
      return Err(EditorRefused::OutOfOrder);
    }
    out.extend_from_slice(TARGET_REV);
    number(revision, out)?;
    out.extend_from_slice(END_COMMAND);
    self.phase = Phase::Targeted;
    Ok(())
  }

  /// `open-root`: once, before any node.
  fn open_root(&mut self, base: Option<Revision>, out: &mut Vec<u8>) -> Result<(), EditorRefused> {
    if !matches!(self.phase, Phase::Begun | Phase::Targeted) {
      return Err(EditorRefused::OutOfOrder);
    }
    let root = self.next_node(NodeKind::Directory)?;
    out.extend_from_slice(OPEN_ROOT);
    optional_revision(base, out)?;
    string(root.token.as_bytes(), out)?;
    out.extend_from_slice(END_COMMAND);
    self.push(root);
    self.phase = Phase::Rooted;
    Ok(())
  }

  /// `open-dir` or `open-file`, inside the innermost open directory.
  fn open_entry(
    &mut self,
    kind: NodeKind,
    path: &str,
    base: Option<Revision>,
    out: &mut Vec<u8>,
  ) -> Result<(), EditorRefused> {
    let parent = self.directory()?;
    let child = self.next_node(kind)?;
    out.extend_from_slice(match kind {
      NodeKind::Directory => OPEN_DIR,
      NodeKind::File => OPEN_FILE,
    });
    string(path.as_bytes(), out)?;
    string(parent.as_bytes(), out)?;
    string(child.token.as_bytes(), out)?;
    optional_revision(base, out)?;
    out.extend_from_slice(END_COMMAND);
    self.push(child);
    Ok(())
  }

  /// `add-dir` or `add-file`, inside the innermost open directory, with its copy source if any.
  fn add_entry(
    &mut self,
    kind: NodeKind,
    path: &str,
    copy_from: Option<(&str, Revision)>,
    out: &mut Vec<u8>,
  ) -> Result<(), EditorRefused> {
    let parent = self.directory()?;
    let child = self.next_node(kind)?;
    out.extend_from_slice(match kind {
      NodeKind::Directory => ADD_DIR,
      NodeKind::File => ADD_FILE,
    });
    string(path.as_bytes(), out)?;
    string(parent.as_bytes(), out)?;
    string(child.token.as_bytes(), out)?;
    out.extend_from_slice(START_LIST);
    if let Some((source, revision)) = copy_from {
      string(source.as_bytes(), out)?;
      number(revision, out)?;
    }
    out.extend_from_slice(END_LIST);
    out.extend_from_slice(END_COMMAND);
    self.push(child);
    Ok(())
  }

  /// `delete-entry`, inside the innermost open directory.
  fn delete_entry(
    &self,
    path: &str,
    revision: Option<Revision>,
    out: &mut Vec<u8>,
  ) -> Result<(), EditorRefused> {
    let parent = self.directory()?;
    out.extend_from_slice(DELETE_ENTRY);
    string(path.as_bytes(), out)?;
    optional_revision(revision, out)?;
    string(parent.as_bytes(), out)?;
    out.extend_from_slice(END_COMMAND);
    Ok(())
  }

  /// `absent-dir` or `absent-file`, inside the innermost open directory; nothing to a client that
  /// did not announce `absent-entries`.
  fn absent_entry(
    &self,
    kind: NodeKind,
    path: &str,
    out: &mut Vec<u8>,
  ) -> Result<(), EditorRefused> {
    let parent = self.directory()?;
    if !self.absent_entries {
      return Ok(());
    }
    out.extend_from_slice(match kind {
      NodeKind::Directory => ABSENT_DIR,
      NodeKind::File => ABSENT_FILE,
    });
    string(path.as_bytes(), out)?;
    string(parent.as_bytes(), out)?;
    out.extend_from_slice(END_COMMAND);
    Ok(())
  }

  /// `change-dir-prop` or `change-file-prop` on the innermost open node, outside a delta.
  fn change_property(
    &self,
    name: &str,
    value: Option<&[u8]>,
    out: &mut Vec<u8>,
  ) -> Result<(), EditorRefused> {
    let node = self.innermost()?;
    out.extend_from_slice(match node.kind {
      NodeKind::Directory => CHANGE_DIR_PROP,
      NodeKind::File => CHANGE_FILE_PROP,
    });
    string(node.token.as_bytes(), out)?;
    string(name.as_bytes(), out)?;
    out.extend_from_slice(START_LIST);
    if let Some(value) = value {
      string(value, out)?;
    }
    out.extend_from_slice(END_LIST);
    out.extend_from_slice(END_COMMAND);
    Ok(())
  }

  /// Writes the four `svn:entry:*` properties directly onto the innermost open node with static
  /// property names and stack decimal formatting (zero heap allocations).
  fn entry_properties(
    &self,
    committed_rev: Revision,
    committed_date: Option<Option<&[u8]>>,
    last_author: Option<Option<&[u8]>>,
    uuid: &[u8],
    out: &mut Vec<u8>,
  ) -> Result<(), EditorRefused> {
    let mut digits = [0u8; DECIMAL_DIGITS];
    let rev_bytes = format_decimal(committed_rev, &mut digits);
    self.change_property(COMMITTED_REV, Some(rev_bytes), out)?;
    if let Some(date) = committed_date {
      self.change_property(COMMITTED_DATE, date, out)?;
    }
    if let Some(author) = last_author {
      self.change_property(LAST_AUTHOR, author, out)?;
    }
    self.change_property(ENTRY_UUID, Some(uuid), out)
  }

  /// `apply-textdelta` on the innermost open node, a file, with the base text's MD5 if any.
  fn apply_text_delta(
    &mut self,
    base_md5: Option<[u8; 16]>,
    out: &mut Vec<u8>,
  ) -> Result<(), EditorRefused> {
    let file = self.file()?;
    out.extend_from_slice(APPLY_TEXTDELTA);
    string(file.as_bytes(), out)?;
    out.extend_from_slice(START_LIST);
    if let Some(digest) = base_md5 {
      string(&hex(&digest), out)?;
    }
    out.extend_from_slice(END_LIST);
    out.extend_from_slice(END_COMMAND);
    self.delta = Some(DeltaWrites::new(self.version));
    self.open_delta_piece = None;
    Ok(())
  }

  /// One window of the open delta, a chunk for each of its stream's writes (`DeltaWrites`, module
  /// documentation). The delta moves past the window only once every chunk is written.
  fn window(&mut self, window: &Window, out: &mut Vec<u8>) -> Result<(), EditorRefused> {
    let (Phase::Rooted, Some(file), Some(delta), None) = (
      self.phase,
      self.open.last(),
      self.delta.as_mut(),
      self.open_delta_piece,
    ) else {
      return Err(EditorRefused::OutOfOrder);
    };
    if file.kind != NodeKind::File {
      return Err(EditorRefused::OutOfOrder);
    }
    let mut writes = delta.clone();
    let window_writes = writes
      .window(window, self.compression, &mut self.window_bytes)
      .map_err(EditorRefused::Window)?;
    for write in window_writes.iter() {
      chunk(file.token.as_bytes(), write, out)?;
    }
    *delta = writes;
    Ok(())
  }

  /// Writes an uncompressed `svndiff0` simple-insertion window directly as `send_simple_insertion_window`'s
  /// two `textdelta-chunk`s (stack header chunk + raw borrowed `bytes`), avoiding all intermediate
  /// window buffers and per-piece allocations.
  fn simple_insertion(
    &mut self,
    header: bool,
    bytes: &[u8],
    out: &mut Vec<u8>,
  ) -> Result<(), EditorRefused> {
    let (Phase::Rooted, Some(file), Some(delta), None) = (
      self.phase,
      self.open.last(),
      self.delta.as_mut(),
      self.open_delta_piece,
    ) else {
      return Err(EditorRefused::OutOfOrder);
    };
    if file.kind != NodeKind::File {
      return Err(EditorRefused::OutOfOrder);
    }
    let (prefix, prefix_len) =
      simple_insertion_prefix(header && !delta.header_written, bytes.len())
        .ok_or(EditorRefused::Window(SvndiffError::WindowTooLarge))?;
    let header_chunk = prefix
      .get(..prefix_len)
      .ok_or(EditorRefused::Window(SvndiffError::CorruptWindowHeader))?;
    chunk(file.token.as_bytes(), header_chunk, out)?;
    chunk(file.token.as_bytes(), bytes, out)?;
    delta.header_written = true;
    Ok(())
  }

  /// A piece of the open delta's svndiff stream, already encoded (A-751): a write's first piece
  /// opens its `textdelta-chunk` and its string's head (the write's whole length), its last ends
  /// them, so a write's pieces are the one chunk `svnserve` sends for it. The stream's header came
  /// with the first window's first write.
  fn delta_piece(
    &mut self,
    (write, at, bytes): (usize, usize, &[u8]),
    out: &mut Vec<u8>,
  ) -> Result<(), EditorRefused> {
    let (Phase::Rooted, Some(file), Some(delta)) =
      (self.phase, self.open.last(), self.delta.as_mut())
    else {
      return Err(EditorRefused::OutOfOrder);
    };
    if file.kind != NodeKind::File {
      return Err(EditorRefused::OutOfOrder);
    }
    let end = validate_delta_piece(self.open_delta_piece, write, at, bytes.len())?;
    if self.open_delta_piece.is_none() {
      out.extend_from_slice(TEXTDELTA_CHUNK);
      string(file.token.as_bytes(), out)?;
      let length = u64::try_from(write).map_err(|_| EditorRefused::OutOfOrder)?;
      ra_svn::write_string_head(length, out);
    }
    out.extend_from_slice(bytes);
    if end == write {
      out.push(ra_svn::ITEM_END);
      out.extend_from_slice(END_COMMAND);
    }
    self.open_delta_piece = (end < write).then_some((write, end));
    delta.header_written = true;
    Ok(())
  }

  /// The end of the open delta: the stream's header if no window brought it, then `textdelta-end`.
  fn text_delta_end(&mut self, out: &mut Vec<u8>) -> Result<(), EditorRefused> {
    let (Phase::Rooted, Some(file), Some(delta), None) = (
      self.phase,
      self.open.last(),
      &self.delta,
      self.open_delta_piece,
    ) else {
      return Err(EditorRefused::OutOfOrder);
    };
    if file.kind != NodeKind::File {
      return Err(EditorRefused::OutOfOrder);
    }
    if let Some(header) = delta.end() {
      chunk(file.token.as_bytes(), &header, out)?;
    }
    out.extend_from_slice(TEXTDELTA_END);
    string(file.token.as_bytes(), out)?;
    out.extend_from_slice(END_COMMAND);
    self.delta = None;
    self.open_delta_piece = None;
    Ok(())
  }

  /// `close-file` on the innermost open node, a file, with its text's MD5.
  fn close_file(&mut self, md5: &[u8; 16], out: &mut Vec<u8>) -> Result<(), EditorRefused> {
    let file = self.file()?;
    out.extend_from_slice(CLOSE_FILE);
    string(file.as_bytes(), out)?;
    out.extend_from_slice(START_LIST);
    string(&hex(md5), out)?;
    out.extend_from_slice(END_LIST);
    out.extend_from_slice(END_COMMAND);
    self.open.pop();
    Ok(())
  }

  /// `close-dir` on the innermost open node, a directory.
  fn close_directory(&mut self, out: &mut Vec<u8>) -> Result<(), EditorRefused> {
    let directory = self.directory()?;
    out.extend_from_slice(CLOSE_DIR);
    string(directory.as_bytes(), out)?;
    out.extend_from_slice(END_COMMAND);
    self.open.pop();
    Ok(())
  }

  /// `close-edit`: with every node closed.
  fn close_edit(&mut self, out: &mut Vec<u8>) -> Result<(), EditorRefused> {
    let open = matches!(self.phase, Phase::Begun | Phase::Targeted | Phase::Rooted);
    if !open || !self.open.is_empty() || self.delta.is_some() {
      return Err(EditorRefused::OutOfOrder);
    }
    out.extend_from_slice(CLOSE_EDIT);
    self.phase = Phase::Closed;
    Ok(())
  }

  /// `abort-edit`: anywhere before the edit ended, a written `close-edit` included, refusing if a
  /// multi-piece `textdelta-chunk` string is still open so `( abort-edit ( ) ) ` can never be
  /// injected inside literal string bytes.
  fn abort_edit(&mut self, out: &mut Vec<u8>) -> Result<(), EditorRefused> {
    if self.phase == Phase::Ended || self.open_delta_piece.is_some() {
      return Err(EditorRefused::OutOfOrder);
    }
    out.extend_from_slice(ABORT_EDIT);
    self.open.clear();
    self.delta = None;
    self.open_delta_piece = None;
    self.phase = Phase::Ended;
    Ok(())
  }

  /// The node an open or an add makes next, `make_token`'s token: its letter and the next number;
  /// refused past the most nodes open at once. Nothing changes until [`Self::push`].
  fn next_node(&self, kind: NodeKind) -> Result<OpenNode, EditorRefused> {
    if self.open.len() >= self.most_open || self.next_token.checked_add(1).is_none() {
      return Err(EditorRefused::TooDeep);
    }
    let letter = match kind {
      NodeKind::Directory => DIRECTORY_TOKEN,
      NodeKind::File => FILE_TOKEN,
    };
    Ok(OpenNode {
      kind,
      token: Token::new(letter, self.next_token),
    })
  }

  /// Opens the node [`Self::next_node`] made, its number counted.
  fn push(&mut self, node: OpenNode) {
    self.next_token = self.next_token.saturating_add(1);
    self.open.push(node);
  }

  /// The innermost open node, outside a delta and before the edit ended.
  fn innermost(&self) -> Result<&OpenNode, EditorRefused> {
    if self.phase != Phase::Rooted || self.delta.is_some() {
      return Err(EditorRefused::OutOfOrder);
    }
    self.open.last().ok_or(EditorRefused::OutOfOrder)
  }

  /// The innermost open node's token when it is a directory, outside a delta.
  fn directory(&self) -> Result<Token, EditorRefused> {
    let node = self.innermost()?;
    match node.kind {
      NodeKind::Directory => Ok(node.token),
      NodeKind::File => Err(EditorRefused::OutOfOrder),
    }
  }

  /// The innermost open node's token when it is a file, outside a delta.
  fn file(&self) -> Result<Token, EditorRefused> {
    let node = self.innermost()?;
    match node.kind {
      NodeKind::File => Ok(node.token),
      NodeKind::Directory => Err(EditorRefused::OutOfOrder),
    }
  }
}

/// Validates a `(write, at, bytes_len)` `Call::DeltaPiece` step against the currently open
/// `textdelta-chunk` string (`None` at string start, `Some((expected_write, expected_at))` while
/// open), returning the piece's end offset (`<= write`) or [`EditorRefused::OutOfOrder`].
pub(super) fn validate_delta_piece(
  open: Option<(usize, usize)>,
  write: usize,
  at: usize,
  bytes_len: usize,
) -> Result<usize, EditorRefused> {
  let continuous = match open {
    None => at == 0 && (write == 0 || bytes_len > 0),
    Some((open_write, open_at)) => open_write == write && open_at == at && bytes_len > 0,
  };
  let end = at.checked_add(bytes_len).filter(|&end| end <= write);
  match end {
    Some(end) if continuous => Ok(end),
    _ => Err(EditorRefused::OutOfOrder),
  }
}

/// Appends a string item.
fn string(bytes: &[u8], out: &mut Vec<u8>) -> Result<(), EditorRefused> {
  ra_svn::write(&Value::String(bytes), out).map_err(EditorRefused::Item)
}

/// Appends a number item.
fn number(value: u64, out: &mut Vec<u8>) -> Result<(), EditorRefused> {
  ra_svn::write(&Value::Number(value), out).map_err(EditorRefused::Item)
}

/// Appends a list holding the revision, or an empty one (`write_tuple_revision_opt` in a list).
fn optional_revision(revision: Option<Revision>, out: &mut Vec<u8>) -> Result<(), EditorRefused> {
  out.extend_from_slice(START_LIST);
  if let Some(revision) = revision {
    number(revision, out)?;
  }
  out.extend_from_slice(END_LIST);
  Ok(())
}

/// The svndiff version and compression a client that announced `capabilities` is sent (module
/// documentation, "The svndiff version"): uncompressed version 0 on loopback links (where loopback
/// bandwidth far exceeds LZ4 encode throughput, matching `svnserve -c 0`), and version 2 with LZ4
/// on non-loopback links when the client accepts `svndiff2` (`svn_ra_svn__svndiff_version`).
pub(crate) fn encoding_of(
  capabilities: &ClientCapabilities,
  is_loopback: bool,
) -> (Version, Compression) {
  if !is_loopback && capabilities.accepts_svndiff2 {
    (Version::Two, Compression::Lz4)
  } else {
    (Version::Zero, Compression::Stored)
  }
}

/// Appends one `textdelta-chunk` of the file named `token`.
fn chunk(token: &[u8], bytes: &[u8], out: &mut Vec<u8>) -> Result<(), EditorRefused> {
  out.extend_from_slice(TEXTDELTA_CHUNK);
  string(token, out)?;
  string(bytes, out)?;
  out.extend_from_slice(END_COMMAND);
  Ok(())
}

/// A digest in lowercase hexadecimal.
fn hex(digest: &[u8; 16]) -> [u8; 32] {
  let mut text = [0u8; 32];
  for (pair, &byte) in text.as_chunks_mut::<2>().0.iter_mut().zip(digest) {
    *pair = [
      hex_digit(byte >> NIBBLE_BITS),
      hex_digit(byte & NIBBLE_MASK),
    ];
  }
  text
}

/// One hexadecimal digit of a nibble.
fn hex_digit(nibble: u8) -> u8 {
  HEX_DIGITS.get(usize::from(nibble)).copied().unwrap_or(b'0')
}

/// An svndiff stream written a window at a time as `svn_txdelta_to_svndiff3` writes it (module
/// documentation, "A text delta"): the one writer of those writes. `svnserve` sends each write as a
/// string of its own, a `textdelta-chunk` in an edit (`editorp.c`) and one of a revision's delta
/// strings in `get-file-revs` (`serve.c` `svndiff_handler`; `crate::reads`, A-613), so both callers
/// send the same bytes for the same windows (A-616 continued (7)).
#[derive(Clone, Debug)]
pub(crate) struct DeltaWrites {
  /// The svndiff version of the stream.
  version: Version,
  /// The svndiff encoder, which holds the previous window's source view.
  encoder: Encoder,
  /// Whether the stream's header is written.
  header_written: bool,
}

impl DeltaWrites {
  /// A stream in `version` with nothing written yet.
  pub(crate) fn new(version: Version) -> Self {
    Self {
      version,
      encoder: Encoder::new(version),
      header_written: false,
    }
  }

  /// Encodes `window` into `buffer`, cleared first, and answers its writes: a version-0 window of
  /// new data alone in two, `send_simple_insertion_window`'s, the stream's header when it is not
  /// out yet leading the first; any other as `window_handler` writes it, the header on its own
  /// first when it is not out yet, then the window's integers, its instruction section and its
  /// new-data section.
  ///
  /// # Errors
  /// The refusal a decoder would make of the window ([`SvndiffError`]); the stream is as it was.
  pub(crate) fn window<'buffer>(
    &mut self,
    window: &Window,
    compression: Compression,
    buffer: &'buffer mut Vec<u8>,
  ) -> Result<Writes<'buffer>, SvndiffError> {
    let malformed = SvndiffError::CorruptWindowHeader;
    let mut encoder = self.encoder.clone();
    buffer.clear();
    if !self.header_written {
      buffer.extend_from_slice(&encoder.header());
    }
    let lead = buffer.len();
    encoder.window(window, compression, buffer)?;
    let bytes: &'buffer Vec<u8> = buffer;
    let [integers, instructions, new_data] = window_sections(bytes.get(lead..).ok_or(malformed)?)?;
    let writes: [&'buffer [u8]; WINDOW_WRITES] = if simple_insertion(self.version, window) {
      let joined_end = lead
        .saturating_add(integers.len())
        .saturating_add(instructions.len());
      [
        bytes.get(..joined_end).ok_or(malformed)?,
        new_data,
        &[],
        &[],
      ]
    } else {
      [
        bytes.get(..lead).ok_or(malformed)?,
        integers,
        instructions,
        new_data,
      ]
    };
    self.encoder = encoder;
    self.header_written = true;
    Ok(Writes(writes))
  }

  /// The stream's end: its header alone when no window wrote it (`window_handler`'s last call, with
  /// no window), else nothing.
  pub(crate) fn end(&self) -> Option<[u8; HEADER_LEN]> {
    (!self.header_written).then(|| self.encoder.header())
  }
}

/// The most writes one window makes, `window_handler`'s.
/// Shape: the header, the integers, the instruction section and the new-data section, one
/// `svn_stream_write` each (`svndiff.c` 263-270 and 288-300 at `d434dc14`, 1.15.0 alike).
const WINDOW_WRITES: usize = 4;

/// One window's stream writes in order, slices of the buffer `DeltaWrites::window` encoded it into.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Writes<'bytes>([&'bytes [u8]; WINDOW_WRITES]);

impl<'bytes> Writes<'bytes> {
  /// The writes in order. A part `svndiff.c` does not write, being empty (no header owed, an empty
  /// section; `send_simple_insertion_window`'s `if (len)`), is no write.
  pub(crate) fn iter(self) -> impl Iterator<Item = &'bytes [u8]> {
    self.0.into_iter().filter(|write| !write.is_empty())
  }
}

/// Whether `svndiff.c` writes `window` through `send_simple_insertion_window` (`window_handler`
/// 259-261: version 0, no source copy and one instruction, which is then the new data making the
/// whole target, 101-104).
fn simple_insertion(version: Version, window: &Window) -> bool {
  version == Version::Zero && matches!(window.instructions.as_slice(), [Instruction::New { .. }])
}

/// An encoded window split as `window_handler` writes it: its integers, its instruction section and
/// its new-data section. Refused when the encoding does not hold its own lengths, which the encoder
/// never writes.
fn window_sections(encoded: &[u8]) -> Result<[&[u8]; 3], SvndiffError> {
  let malformed = SvndiffError::CorruptWindowHeader;
  let mut at = 0usize;
  let mut integers = [0u64; WINDOW_HEADER_INTEGERS];
  for slot in &mut integers {
    let rest = encoded.get(at..).ok_or(malformed)?;
    let (value, length) = read_integer(rest).ok_or(malformed)?;
    *slot = value;
    at = at.checked_add(length).ok_or(malformed)?;
  }
  let [_, _, _, instruction_length, new_data_length] = integers;
  let instruction_end = at
    .checked_add(usize::try_from(instruction_length).map_err(|_| malformed)?)
    .ok_or(malformed)?;
  let new_data_end = instruction_end
    .checked_add(usize::try_from(new_data_length).map_err(|_| malformed)?)
    .ok_or(malformed)?;
  if new_data_end != encoded.len() {
    return Err(malformed);
  }
  Ok([
    encoded.get(..at).ok_or(malformed)?,
    encoded.get(at..instruction_end).ok_or(malformed)?,
    encoded.get(instruction_end..).ok_or(malformed)?,
  ])
}

/// One svndiff integer at the start of `bytes`: its value and how many bytes it took; none when it
/// is cut short, longer than the format allows, or past 64 bits.
pub(super) fn read_integer(bytes: &[u8]) -> Option<(u64, usize)> {
  let mut value = 0u64;
  for (index, &byte) in bytes.iter().take(INTEGER_LIMIT).enumerate() {
    if value.leading_zeros() < GROUP_BITS {
      return None;
    }
    value = value.checked_shl(GROUP_BITS)? | u64::from(byte & !CONTINUATION_BIT);
    if byte & CONTINUATION_BIT == 0 {
      return Some((value, index.checked_add(1)?));
    }
  }
  None
}
