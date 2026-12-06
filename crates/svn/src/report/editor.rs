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
//! - **The svndiff version** is adaptive when a link rate is provided ([`encoding_for`], S8a):
//!   version 0 stored (`Compression::Stored`) when uncompressed wire time is shorter than LZ4
//!   compression plus compressed wire time against the machine's measured LZ4 profile
//!   ([`Lz4Profile::measured`]), and version 2 LZ4 when the link is slow enough for LZ4 to pay
//!   (and the client accepts `accepts-svndiff2`). Without a link rate, version 2 LZ4 is chosen for
//!   clients that accept it (`svn_ra_svn__svndiff_version`), and version 0 for any other. Never 1,
//!   which is zlib: slates sends no zlib, and every client takes 0 (A-500).
//! - **Order.** A call the editor's order does not allow where it comes is refused, typed, with
//!   nothing written ([`EditorRefused::OutOfOrder`]): the drive's own mistake, never a panic.
//!
//! One difference, in bytes alone: an LZ4 block is `lz4_flex`'s, where `svnserve`'s is liblz4's, so
//! a compressed section may differ while it decodes to the same window. Every section stored
//! uncompressed is `svnserve`'s byte for byte.
//!
//! No I/O, no randomness, no panic.

#[cfg(test)]
mod tests;

use std::cell::Cell;
use std::sync::OnceLock;
use std::time::Instant;

use super::drive::Call;
use crate::handshake::ClientCapabilities;
use crate::index::{NodeKind, Revision};
use crate::ra_svn::{self, ItemError, Value};
use crate::svndiff::{
  Compression, Encoder, HEADER_LEN, INTEGER_LIMIT, Instruction, SvndiffError, Version,
  WINDOW_LIMIT, Window,
};

/// The first byte of a directory's token.
/// Format: `editorp.c`'s `make_token('d', ...)` in `ra_svn_open_root`, `ra_svn_add_dir` and
/// `ra_svn_open_dir`.
const DIRECTORY_TOKEN: u8 = b'd';

/// The first byte of a file's token.
/// Format: `editorp.c`'s `make_token('c', ...)` in `ra_svn_add_file` and `ra_svn_open_file`.
const FILE_TOKEN: u8 = b'c';

/// Maximum bytes of an editor node token: 1 letter prefix (`d` or `c`) plus at most 20 decimal
/// digits of `u64::MAX`.
/// Shape: `1 + 20 = 21` bytes fits inline on the stack without heap allocation.
const TOKEN_MAX_BYTES: usize = 21;

/// Base of decimal token digits.
/// Format: `editorp.c` formats token counters in base 10.
const DECIMAL_BASE: u64 = 10;

/// Byte index of the svndiff version within the 4-byte `SVN<ver>` stream header.
/// Format: `notes/svndiff` header `"SVN\0"` / `"SVN\x02"`, byte index 3.
const HEADER_VERSION_INDEX: usize = 3;

/// Svndiff version 0 marker byte in the 4-byte stream header.
/// Format: `notes/svndiff` version 0 (`b'0'` is NOT used; binary `0x00`).
const SVNDIFF_VERSION_ZERO: u8 = 0;

/// Svndiff version 2 marker byte in the 4-byte stream header.
/// Format: Subversion 1.10 svndiff2 (`0x02`).
const SVNDIFF_VERSION_TWO: u8 = 2;

/// Index of the instruction-section length integer in the 5-integer svndiff window header.
/// Format: `notes/svndiff` window header: 0=sview_off, 1=sview_len, 2=tview_len, 3=ins_len, 4=new_len.
const INSTRUCTION_LEN_INDEX: usize = 3;

/// Index of the new-data-section length integer in the 5-integer svndiff window header.
/// Format: `notes/svndiff` window header field 4.
const NEW_DATA_LEN_INDEX: usize = 4;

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

/// Stack-inline editor node token (`d0`, `c1`, ...), avoiding per-node heap allocations during
/// full-tree checkouts and updates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Token {
  /// ASCII bytes of the token, valid in `0..usize::from(len)`.
  bytes: [u8; TOKEN_MAX_BYTES],
  /// Active byte length (`<= TOKEN_MAX_BYTES`).
  len: u8,
}

impl Token {
  /// Formats `letter` followed by decimal `number` without heap allocation.
  fn new(letter: u8, mut number: u64) -> Self {
    let mut digits = [0u8; TOKEN_MAX_BYTES];
    let mut count = 0usize;
    loop {
      let rem = u8::try_from(number % DECIMAL_BASE).unwrap_or(0);
      if let Some(slot) = digits.get_mut(count) {
        *slot = b'0'.saturating_add(rem);
      }
      count = count.saturating_add(1);
      number /= DECIMAL_BASE;
      if number == 0 {
        break;
      }
    }
    let mut bytes = [0u8; TOKEN_MAX_BYTES];
    if let Some(first) = bytes.first_mut() {
      *first = letter;
    }
    for index in 0..count {
      let src = count.saturating_sub(1).saturating_sub(index);
      if let (Some(&digit), Some(dst)) = (digits.get(src), bytes.get_mut(index.saturating_add(1))) {
        *dst = digit;
      }
    }
    let len = u8::try_from(count.saturating_add(1)).unwrap_or(0);
    Self { bytes, len }
  }

  /// Borrowed ASCII bytes of this token.
  fn as_bytes(&self) -> &[u8] {
    self.bytes.get(..usize::from(self.len)).unwrap_or_default()
  }
}

/// A node open now and the token that names it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OpenNode {
  /// A directory or a file.
  kind: NodeKind,
  /// Its token, `d` or `c` and its number.
  token: Token,
}

thread_local! {
  /// Thread-local non-vacuity counter: total svndiff version-0 (uncompressed) windows written by
  /// [`EditorWriter`] on this thread. Zero locks and zero cross-thread atomics (R2).
  static THREAD_SVNDIFF0_WINDOWS: Cell<u64> = const { Cell::new(0) };
  /// Thread-local non-vacuity counter: total svndiff version-2 (LZ4-capable) windows written by
  /// [`EditorWriter`] on this thread. Zero locks and zero cross-thread atomics (R2).
  static THREAD_SVNDIFF2_WINDOWS: Cell<u64> = const { Cell::new(0) };
}

/// Total svndiff version-0 windows emitted by [`EditorWriter`] on the current thread.
pub fn svndiff0_windows() -> u64 {
  THREAD_SVNDIFF0_WINDOWS.with(Cell::get)
}

/// Total svndiff version-2 windows emitted by [`EditorWriter`] on the current thread.
pub fn svndiff2_windows() -> u64 {
  THREAD_SVNDIFF2_WINDOWS.with(Cell::get)
}

/// Machine-calibrated LZ4 encoding cost and compression savings on one [`WINDOW_LIMIT`] text-like
/// corpus (R3: measured once per process, never hardcoded).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Lz4Profile {
  /// Raw corpus bytes encoded in the calibration window.
  pub corpus_bytes: u64,
  /// Bytes saved by LZ4 encoding relative to stored encoding on the calibration window.
  pub saved_bytes: u64,
  /// Elapsed nanoseconds to LZ4-encode the calibration window on this machine.
  pub encode_ns: u64,
}

/// Initial non-zero xorshift64 seed for the deterministic LZ4 calibration corpus.
/// Format: Marsaglia xorshift64 golden-ratio seed (`0x9E37_79B9_7F4A_7C15`), matching
/// `slates_git::store::learn::corpus`.
const CORPUS_SEED: u64 = 0x9E37_79B9_7F4A_7C15;

/// Xorshift64 left shift A.
/// Format: Marsaglia (2003) xorshift64 `(13, 7, 17)`.
const XORSHIFT_A: u32 = 13;
/// Xorshift64 right shift B.
/// Format: Marsaglia (2003) xorshift64 `(13, 7, 17)`.
const XORSHIFT_B: u32 = 7;
/// Xorshift64 left shift C.
/// Format: Marsaglia (2003) xorshift64 `(13, 7, 17)`.
const XORSHIFT_C: u32 = 17;

/// Vocabulary entries used in the text-like LZ4 calibration corpus.
/// Shape: 16 short source-code-like tokens repeating across lines so LZ4 achieves realistic source
/// compression without relying on any external fixture file.
const CORPUS_TOKENS: [&[u8]; 16] = [
  b"function ",
  b"return ",
  b"struct ",
  b"import ",
  b"window ",
  b"buffer ",
  b"stream ",
  b"header ",
  b"length ",
  b"offset ",
  b"result ",
  b"status ",
  b"revision ",
  b"property ",
  b"checksum ",
  b"directory\n",
];

/// Mask selecting one token from [`CORPUS_TOKENS`].
/// Shape: `CORPUS_TOKENS.len() - 1` (`16 - 1 = 15`).
const CORPUS_TOKEN_MASK: usize = CORPUS_TOKENS.len() - 1;

impl Lz4Profile {
  /// Constructs a profile from explicit measurements (for deterministic tests and overrides).
  pub const fn new(corpus_bytes: u64, saved_bytes: u64, encode_ns: u64) -> Self {
    Self {
      corpus_bytes,
      saved_bytes,
      encode_ns,
    }
  }

  /// Returns this machine's once-per-process measured LZ4 encoding profile over one
  /// [`WINDOW_LIMIT`] deterministic text corpus.
  pub fn measured() -> &'static Self {
    static MEASURED: OnceLock<Lz4Profile> = OnceLock::new();
    MEASURED.get_or_init(Self::measure_now)
  }

  /// Measures LZ4 window encoding time and byte savings on this host over one [`WINDOW_LIMIT`]
  /// corpus.
  fn measure_now() -> Self {
    let corpus_len = usize::try_from(WINDOW_LIMIT).unwrap_or(0);
    let corpus = calibration_corpus(corpus_len);
    let window = Window {
      source_offset: 0,
      source_len: 0,
      target_len: WINDOW_LIMIT,
      instructions: vec![Instruction::New {
        length: WINDOW_LIMIT,
      }],
      new_data: corpus,
    };
    let mut stored_buf = Vec::new();
    let _ = Encoder::new(Version::Zero).window(&window, Compression::Stored, &mut stored_buf);
    let mut lz4_buf = Vec::new();
    let started = Instant::now();
    let _ = Encoder::new(Version::Two).window(&window, Compression::Lz4, &mut lz4_buf);
    let elapsed_ns = u64::try_from(started.elapsed().as_nanos())
      .unwrap_or(u64::MAX)
      .max(1);
    let raw_bytes = u64::try_from(stored_buf.len()).unwrap_or(WINDOW_LIMIT);
    let compressed_bytes = u64::try_from(lz4_buf.len()).unwrap_or(raw_bytes);
    Self {
      corpus_bytes: WINDOW_LIMIT,
      saved_bytes: raw_bytes.saturating_sub(compressed_bytes),
      encode_ns: elapsed_ns,
    }
  }
}

/// Deterministic compressible text-like corpus of `len` bytes for one-time LZ4 calibration.
fn calibration_corpus(len: usize) -> Vec<u8> {
  let mut state = CORPUS_SEED;
  let mut out = Vec::with_capacity(len);
  while out.len() < len {
    state ^= state << XORSHIFT_A;
    state ^= state >> XORSHIFT_B;
    state ^= state << XORSHIFT_C;
    let idx = usize::try_from(state).unwrap_or(0) & CORPUS_TOKEN_MASK;
    if let Some(token) = CORPUS_TOKENS.get(idx) {
      out.extend_from_slice(token);
    }
  }
  out.truncate(len);
  out
}

/// Observed or cold-derived wire drain throughput (`bytes` written to the peer socket in `ns`
/// nanoseconds), used by [`encoding_for`] to choose `svndiff0` vs `svndiff2`/LZ4 without magic
/// constants (R3, S8a).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinkRate {
  /// Bytes drained to the peer.
  pub bytes: u64,
  /// Nanoseconds taken to drain `bytes` (`0` means unpaced / faster than clock resolution).
  pub ns: u64,
}

impl LinkRate {
  /// Constructs a measured link rate (`bytes` drained in `ns` nanoseconds).
  pub const fn new(bytes: u64, ns: u64) -> Self {
    Self { bytes, ns }
  }

  /// An unpaced local link whose writes complete without waiting on the wire (`ns == 0`).
  pub const fn unpaced() -> Self {
    Self { bytes: 1, ns: 0 }
  }

  /// Derives a cold-start link rate from the kernel's TCP handshake RTT (`rtt_ns`), its clock
  /// resolution (`resolution_ns`), and one protocol read buffer window (`window_bytes`).
  ///
  /// When `rtt_ns <= resolution_ns`, the RTT is below the kernel's clock floor (e.g. loopback or
  /// local fabric), so the link starts unpaced (`svndiff0`) until bulk writes measure backpressure.
  pub const fn cold_from_rtt(rtt_ns: u64, resolution_ns: u64, window_bytes: u64) -> Self {
    if rtt_ns <= resolution_ns {
      Self::unpaced()
    } else {
      let bytes = if window_bytes == 0 { 1 } else { window_bytes };
      Self { bytes, ns: rtt_ns }
    }
  }

  /// Returns `true` iff LZ4 compression (`svndiff2`) strictly reduces total CPU + wire time
  /// relative to raw `svndiff0` under `profile`:
  /// `saved_bytes * (link_ns / link_bytes) > encode_ns`.
  ///
  /// Evaluated in overflow-free `u128` arithmetic with zero hardcoded thresholds (R3).
  pub const fn prefers_svndiff2(self, profile: &Lz4Profile) -> bool {
    if self.bytes == 0 {
      return true;
    }
    let wire_saved = (profile.saved_bytes as u128).saturating_mul(self.ns as u128);
    let cpu_cost = (profile.encode_ns as u128).saturating_mul(self.bytes as u128);
    wire_saved > cpu_cost
  }
}

/// Chooses the svndiff `(Version, Compression)` for a client with `capabilities` given an optional
/// measured [`LinkRate`] and machine [`Lz4Profile`] (S8a, R3):
/// - clients without `accepts-svndiff2` always receive `(Version::Zero, Compression::Stored)`;
/// - with `Some(link)` where uncompressed wire time is shorter than LZ4 encode + compressed wire
///   time (`!link.prefers_svndiff2(profile)`), emits `(Version::Zero, Compression::Stored)`;
/// - otherwise emits `(Version::Two, Compression::Lz4)`.
pub const fn encoding_for(
  capabilities: &ClientCapabilities,
  link: Option<LinkRate>,
  profile: &Lz4Profile,
) -> (Version, Compression) {
  if !capabilities.accepts_svndiff2 {
    return (Version::Zero, Compression::Stored);
  }
  match link {
    Some(rate) if !rate.prefers_svndiff2(profile) => (Version::Zero, Compression::Stored),
    _ => (Version::Two, Compression::Lz4),
  }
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
  /// Where the edit stands.
  phase: Phase,
  /// One window's encoding, kept between windows.
  window_bytes: Vec<u8>,
  /// Non-vacuity counter: svndiff version-0 windows emitted by this writer.
  svndiff0_windows: u64,
  /// Non-vacuity counter: svndiff version-2 windows emitted by this writer.
  svndiff2_windows: u64,
}

impl EditorWriter {
  /// A writer for a client that announced `capabilities`, holding at most `most_open` nodes open at
  /// once (the caller's bound: the depth its drive reaches).
  pub fn new(capabilities: &ClientCapabilities, most_open: usize) -> Self {
    let (version, compression) = encoding_of(capabilities);
    Self::with_encoding(capabilities, most_open, version, compression)
  }

  /// A writer with an explicit `(version, compression)` chosen for `capabilities` (S8a adaptive
  /// `svndiff0` vs `svndiff2`).
  pub fn with_encoding(
    capabilities: &ClientCapabilities,
    most_open: usize,
    version: Version,
    compression: Compression,
  ) -> Self {
    Self {
      version,
      compression,
      absent_entries: capabilities.absent_entries,
      most_open,
      next_token: 0,
      open: Vec::new(),
      delta: None,
      phase: Phase::Begun,
      window_bytes: Vec::new(),
      svndiff0_windows: 0,
      svndiff2_windows: 0,
    }
  }

  /// The svndiff `(Version, Compression)` this writer encodes deltas in.
  pub fn encoding(&self) -> (Version, Compression) {
    (self.version, self.compression)
  }

  /// Number of svndiff version-0 windows emitted by this writer so far.
  pub fn svndiff0_windows(&self) -> u64 {
    self.svndiff0_windows
  }

  /// Number of svndiff version-2 windows emitted by this writer so far.
  pub fn svndiff2_windows(&self) -> u64 {
    self.svndiff2_windows
  }

  /// Records `v0` version-0 and `v2` version-2 windows in both writer and thread-local counters.
  fn record_windows(&mut self, v0: u64, v2: u64) {
    if v0 > 0 {
      self.svndiff0_windows = self.svndiff0_windows.saturating_add(v0);
      THREAD_SVNDIFF0_WINDOWS.with(|count| count.set(count.get().saturating_add(v0)));
    }
    if v2 > 0 {
      self.svndiff2_windows = self.svndiff2_windows.saturating_add(v2);
      THREAD_SVNDIFF2_WINDOWS.with(|count| count.set(count.get().saturating_add(v2)));
    }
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
      Call::ApplyTextDelta { base_md5 } => self.apply_text_delta(base_md5, out),
      Call::Window(window) => self.window(window, out),
      Call::DeltaPiece { write, at, bytes } => self.delta_piece((write, at, bytes), out),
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
    Ok(())
  }

  /// One window of the open delta, a chunk for each of its stream's writes (`DeltaWrites`, module
  /// documentation). The delta moves past the window only once every chunk is written.
  fn window(&mut self, window: &Window, out: &mut Vec<u8>) -> Result<(), EditorRefused> {
    let (Phase::Rooted, Some(&file), Some(delta)) =
      (self.phase, self.open.last(), self.delta.as_mut())
    else {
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
    match self.version {
      Version::Zero => self.record_windows(1, 0),
      Version::Two => self.record_windows(0, 1),
    }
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
    let (Phase::Rooted, Some(&file), Some(delta)) =
      (self.phase, self.open.last(), self.delta.as_mut())
    else {
      return Err(EditorRefused::OutOfOrder);
    };
    let end = at.checked_add(bytes.len()).filter(|end| *end <= write);
    if file.kind != NodeKind::File || end.is_none() {
      return Err(EditorRefused::OutOfOrder);
    }
    if at == 0 {
      out.extend_from_slice(TEXTDELTA_CHUNK);
      string(file.token.as_bytes(), out)?;
      let length = u64::try_from(write).map_err(|_| EditorRefused::OutOfOrder)?;
      ra_svn::write_string_head(length, out);
    }
    out.extend_from_slice(bytes);
    if end == Some(write) {
      out.push(ra_svn::ITEM_END);
      out.extend_from_slice(END_COMMAND);
    }
    delta.header_written = true;
    let (v0, v2) = delta.counter.feed(bytes);
    self.record_windows(v0, v2);
    Ok(())
  }

  /// The end of the open delta: the stream's header if no window brought it, then `textdelta-end`.
  fn text_delta_end(&mut self, out: &mut Vec<u8>) -> Result<(), EditorRefused> {
    let (Phase::Rooted, Some(&file), Some(delta)) = (self.phase, self.open.last(), &self.delta)
    else {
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

  /// `abort-edit`: anywhere before the edit ended, a written `close-edit` included.
  fn abort_edit(&mut self, out: &mut Vec<u8>) -> Result<(), EditorRefused> {
    if self.phase == Phase::Ended {
      return Err(EditorRefused::OutOfOrder);
    }
    out.extend_from_slice(ABORT_EDIT);
    self.open.clear();
    self.delta = None;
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
  fn innermost(&self) -> Result<OpenNode, EditorRefused> {
    if self.phase != Phase::Rooted || self.delta.is_some() {
      return Err(EditorRefused::OutOfOrder);
    }
    self.open.last().copied().ok_or(EditorRefused::OutOfOrder)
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

/// The svndiff version and compression a client that announced `capabilities` is sent without a
/// link-rate override: version 2 LZ4 if accepted, else version 0 stored. Adaptive callers use
/// [`encoding_for`] (S8a).
pub(crate) fn encoding_of(capabilities: &ClientCapabilities) -> (Version, Compression) {
  encoding_for(capabilities, None, Lz4Profile::measured())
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

/// Streaming svndiff window boundary counter over arbitrary chunked `DeltaPiece` streams: reads
/// the 4-byte `SVN<ver>` header, parses each window's 5 varints, and skips the instruction and
/// new-data payloads in O(1) per piece without allocation so `svndiff0_windows` and
/// `svndiff2_windows` count exact windows emitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct StreamWindowCounter {
  /// Stream version byte read from byte 3 of the `SVN<ver>` header (`0` or `2`).
  stream_version: u8,
  /// Current parser state within the svndiff byte stream.
  state: StreamCountState,
}

/// Parser state for [`StreamWindowCounter`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamCountState {
  /// Reading the 4-byte `SVN<ver>` header; `seen` bytes consumed so far.
  Header(usize),
  /// Reading one of the 5 window-header varints (`index` in `0..WINDOW_HEADER_INTEGERS`).
  Varint {
    /// Current varint index within the 5-integer window header.
    index: usize,
    /// Accumulated varint value so far.
    value: u64,
    /// Sum of instruction-section and new-data-section lengths for the current window.
    section_bytes: u64,
  },
  /// Skipping `remaining` payload bytes (instructions + new data) of the current window.
  Body {
    /// Unconsumed payload bytes remaining in the current window.
    remaining: u64,
  },
}

impl StreamWindowCounter {
  /// Fresh counter at the beginning of a new svndiff stream.
  fn new(version: Version) -> Self {
    let stream_version = match version {
      Version::Zero => SVNDIFF_VERSION_ZERO,
      Version::Two => SVNDIFF_VERSION_TWO,
    };
    Self {
      stream_version,
      state: StreamCountState::Header(0),
    }
  }

  /// Feeds `bytes` of the svndiff stream and returns `(svndiff0_completed, svndiff2_completed)`.
  fn feed(&mut self, bytes: &[u8]) -> (u64, u64) {
    let mut pos = 0usize;
    let mut completed = 0u64;
    while let Some(rest) = bytes.get(pos..).filter(|rest| !rest.is_empty()) {
      match self.state {
        StreamCountState::Header(seen) => {
          pos = pos.saturating_add(self.feed_header(seen, rest));
        }
        StreamCountState::Varint {
          index,
          value,
          section_bytes,
        } => {
          let (step, done) = self.feed_varint(index, value, section_bytes, rest);
          pos = pos.saturating_add(step);
          completed = completed.saturating_add(u64::from(done));
        }
        StreamCountState::Body { remaining } => {
          let (step, done) = self.feed_body(remaining, rest);
          pos = pos.saturating_add(step);
          completed = completed.saturating_add(u64::from(done));
        }
      }
    }
    match self.stream_version {
      SVNDIFF_VERSION_ZERO => (completed, 0),
      SVNDIFF_VERSION_TWO => (0, completed),
      _ => (0, 0),
    }
  }

  /// Consumes bytes of the 4-byte `SVN<ver>` header, capturing the stream version byte.
  fn feed_header(&mut self, mut seen: usize, rest: &[u8]) -> usize {
    let need = HEADER_LEN.saturating_sub(seen);
    let take = rest.len().min(need);
    for &byte in rest.get(..take).unwrap_or_default() {
      if seen == HEADER_VERSION_INDEX {
        self.stream_version = byte;
      }
      seen = seen.saturating_add(1);
    }
    self.state = if seen >= HEADER_LEN {
      StreamCountState::Varint {
        index: 0,
        value: 0,
        section_bytes: 0,
      }
    } else {
      StreamCountState::Header(seen)
    };
    take
  }

  /// Consumes one byte of the 5-varint window header; returns `(bytes_consumed, window_completed)`.
  fn feed_varint(
    &mut self,
    index: usize,
    value: u64,
    section_bytes: u64,
    rest: &[u8],
  ) -> (usize, bool) {
    let Some(&byte) = rest.first() else {
      return (0, false);
    };
    let next_value = (value << GROUP_BITS) | u64::from(byte & !CONTINUATION_BIT);
    if byte & CONTINUATION_BIT != 0 {
      self.state = StreamCountState::Varint {
        index,
        value: next_value,
        section_bytes,
      };
      return (1, false);
    }
    let next_sections = if index == INSTRUCTION_LEN_INDEX || index == NEW_DATA_LEN_INDEX {
      section_bytes.saturating_add(next_value)
    } else {
      section_bytes
    };
    let next_index = index.saturating_add(1);
    if next_index < WINDOW_HEADER_INTEGERS {
      self.state = StreamCountState::Varint {
        index: next_index,
        value: 0,
        section_bytes: next_sections,
      };
      return (1, false);
    }
    if next_sections == 0 {
      self.state = StreamCountState::Varint {
        index: 0,
        value: 0,
        section_bytes: 0,
      };
      (1, true)
    } else {
      self.state = StreamCountState::Body {
        remaining: next_sections,
      };
      (1, false)
    }
  }

  /// Skips window payload bytes in O(1); returns `(bytes_consumed, window_completed)`.
  fn feed_body(&mut self, remaining: u64, rest: &[u8]) -> (usize, bool) {
    let avail = u64::try_from(rest.len()).unwrap_or(u64::MAX);
    let take_u64 = remaining.min(avail);
    let take = usize::try_from(take_u64).unwrap_or(rest.len());
    let left = remaining.saturating_sub(take_u64);
    if left == 0 {
      self.state = StreamCountState::Varint {
        index: 0,
        value: 0,
        section_bytes: 0,
      };
      (take, true)
    } else {
      self.state = StreamCountState::Body { remaining: left };
      (take, false)
    }
  }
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
  /// Exact window counter over pre-encoded `DeltaPiece` writes.
  counter: StreamWindowCounter,
}

impl DeltaWrites {
  /// A stream in `version` with nothing written yet.
  pub(crate) fn new(version: Version) -> Self {
    Self {
      version,
      encoder: Encoder::new(version),
      header_written: false,
      counter: StreamWindowCounter::new(version),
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

#[cfg(test)]
mod adaptive_tests {
  use super::*;
  use crate::report::drive::Facts;
  use crate::svndiff::{apply_all, decode_all};

  fn caps_with_svndiff2(accepts_svndiff2: bool) -> ClientCapabilities {
    ClientCapabilities {
      svndiff1: true,
      accepts_svndiff2,
      absent_entries: true,
      depth: true,
      mergeinfo: true,
      log_revprops: true,
    }
  }

  /// S8a: Do measure `Lz4Profile::measured()` and evaluate `encoding_for` across fast loopback,
  /// exact break-even, slow WAN, cold RTT, and legacy client capabilities. Expect: fast links and
  /// break-even select `svndiff0` (`Version::Zero, Compression::Stored`); slow links select
  /// `svndiff2` (`Version::Two, Compression::Lz4`); clients without `accepts_svndiff2` always get
  /// `svndiff0`.
  #[test]
  fn s8a_adaptive_encoding_selects_svndiff0_on_fast_link_and_svndiff2_on_slow_link() {
    let measured = Lz4Profile::measured();
    assert_eq!(measured.corpus_bytes, WINDOW_LIMIT);
    assert!(measured.saved_bytes > 0, "text corpus must compress");
    assert!(measured.encode_ns > 0, "encode duration must be positive");

    // Controlled profile: 100 KiB window saves 50 KiB in 50 us (break-even = 1 B/ns = 1 GB/s).
    let profile = Lz4Profile::new(100_000, 50_000, 50_000);
    let modern = caps_with_svndiff2(true);
    let legacy = caps_with_svndiff2(false);

    // Fast link: 10 B/ns (10 GB/s loopback) -> svndiff0.
    let fast = LinkRate::new(100_000, 10_000);
    assert_eq!(
      encoding_for(&modern, Some(fast), &profile),
      (Version::Zero, Compression::Stored)
    );
    // Exact break-even: 50_000 * 100_000 == 50_000 * 100_000 -> no gain -> svndiff0.
    let breakeven = LinkRate::new(100_000, 100_000);
    assert_eq!(
      encoding_for(&modern, Some(breakeven), &profile),
      (Version::Zero, Compression::Stored)
    );
    // Slow link: 10 MB/s (100 KiB takes 10 ms) -> svndiff2/LZ4 pays overwhelmingly.
    let slow = LinkRate::new(100_000, 10_000_000);
    assert_eq!(
      encoding_for(&modern, Some(slow), &profile),
      (Version::Two, Compression::Lz4)
    );
    // Legacy client without accepts-svndiff2 stays svndiff0 even on slow WAN.
    assert_eq!(
      encoding_for(&legacy, Some(slow), &profile),
      (Version::Zero, Compression::Stored)
    );
    // Cold RTT below clock floor (loopback) -> unpaced -> svndiff0; 50 ms WAN RTT -> svndiff2.
    let cold_local = LinkRate::cold_from_rtt(1_000_000, 1_000_000, 16_384);
    assert_eq!(
      encoding_for(&modern, Some(cold_local), &profile),
      (Version::Zero, Compression::Stored)
    );
    let cold_wan = LinkRate::cold_from_rtt(50_000_000, 1_000_000, 16_384);
    assert_eq!(
      encoding_for(&modern, Some(cold_wan), &profile),
      (Version::Two, Compression::Lz4)
    );
  }

  /// S8a: Do emit two windows via both `Call::Window` and byte-chunked `Call::DeltaPiece` under
  /// `Version::Zero` and `Version::Two`. Expect: exact `svndiff0_windows` / `svndiff2_windows`
  /// non-vacuity counts on both the writer and thread-local counters, and identical decoded file
  /// bytes under both encodings.
  #[test]
  fn s8a_window_counters_move_for_window_and_delta_piece_and_decode_identically() {
    let payload = calibration_corpus(4_096);
    let window = Window {
      source_offset: 0,
      source_len: 0,
      target_len: u64::try_from(payload.len()).unwrap(),
      instructions: vec![Instruction::New {
        length: u64::try_from(payload.len()).unwrap(),
      }],
      new_data: payload.clone(),
    };
    let caps = caps_with_svndiff2(true);
    let facts = Facts {
      repository_path: "/a.txt",
      created_revision: 1,
      sha1: None,
    };
    let v0_before = svndiff0_windows();
    let v2_before = svndiff2_windows();

    for (version, compression, expect_v0, expect_v2) in [
      (Version::Zero, Compression::Stored, 2u64, 0u64),
      (Version::Two, Compression::Lz4, 0u64, 2u64),
    ] {
      let mut writer = EditorWriter::with_encoding(&caps, 8, version, compression);
      let mut out = Vec::new();
      writer
        .write(
          &Call::OpenRoot {
            base: None,
            node: facts,
          },
          &mut out,
        )
        .unwrap();
      writer
        .write(
          &Call::Add {
            kind: NodeKind::File,
            path: "a.txt",
            copy_from: None,
            node: facts,
          },
          &mut out,
        )
        .unwrap();
      writer
        .write(&Call::ApplyTextDelta { base_md5: None }, &mut out)
        .unwrap();
      // Window 1 via Call::Window.
      writer.write(&Call::Window(&window), &mut out).unwrap();
      writer.write(&Call::TextDeltaEnd, &mut out).unwrap();
      writer
        .write(&Call::CloseFile { md5: [0; 16] }, &mut out)
        .unwrap();

      // Window 2 via arbitrarily chunked Call::DeltaPiece.
      let mut encoded = Vec::new();
      let mut enc = Encoder::new(version);
      encoded.extend_from_slice(&enc.header());
      enc.window(&window, compression, &mut encoded).unwrap();
      // Verify the encoded stream decodes back to `payload` verbatim.
      let (decoded_ver, windows) = decode_all(&encoded).unwrap();
      assert_eq!(decoded_ver, version);
      assert_eq!(apply_all(&[], &windows).unwrap(), payload);

      writer
        .write(
          &Call::Add {
            kind: NodeKind::File,
            path: "b.txt",
            copy_from: None,
            node: facts,
          },
          &mut out,
        )
        .unwrap();
      writer
        .write(&Call::ApplyTextDelta { base_md5: None }, &mut out)
        .unwrap();
      let mut at = 0usize;
      while at < encoded.len() {
        let take = 17usize.min(encoded.len() - at);
        writer
          .write(
            &Call::DeltaPiece {
              write: encoded.len(),
              at,
              bytes: &encoded[at..at + take],
            },
            &mut out,
          )
          .unwrap();
        at += take;
      }
      writer.write(&Call::TextDeltaEnd, &mut out).unwrap();
      writer
        .write(&Call::CloseFile { md5: [0; 16] }, &mut out)
        .unwrap();
      writer.write(&Call::CloseDirectory, &mut out).unwrap();
      writer.write(&Call::CloseEdit, &mut out).unwrap();

      assert_eq!(writer.svndiff0_windows(), expect_v0);
      assert_eq!(writer.svndiff2_windows(), expect_v2);
    }

    assert!(svndiff0_windows() >= v0_before + 2);
    assert!(svndiff2_windows() >= v2_before + 2);
  }

  /// Inline `Token` formatting matches `format!("{letter}{n}")` across boundary values.
  #[test]
  fn inline_token_matches_decimal_formatting() {
    for number in [0u64, 1, 9, 10, 99, 4_872, u64::MAX] {
      assert_eq!(
        Token::new(DIRECTORY_TOKEN, number).as_bytes(),
        format!("d{number}").as_bytes()
      );
      assert_eq!(
        Token::new(FILE_TOKEN, number).as_bytes(),
        format!("c{number}").as_bytes()
      );
    }
  }
}
