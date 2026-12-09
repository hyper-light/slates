//! A revlog's chunk as stock Mercurial 7.2 stores it (goal 93 perf, the stream's size; main's ruling of 2026-11-25):
//! the one place slates makes a revision's stored chunk from its plain bytes and decides whether a revlog is inline, for
//! every writer of revlogs (a rendered store, a stream's count and send passes, and later the changeset store's intake,
//! w-hg's piece (b), which writes each chunk once at arrival).
//!
//! **Decoded** ([`decode`]): every kind 7.2 reads, zlib's too, through the revlog reader's own decoder.
//!
//! **The chunk** (`revlog.py` `revlog.compress` over `utils/compression.py` `zstdrevlogcompressor`, 7.2's default
//! engine since `format.revlog-compression` names zstd first): an empty text is stored empty; a text of 50 bytes or more
//! is one zstd frame at level 3 with its content's size, when that frame is shorter than the text; otherwise the text as
//! it is where it begins with a NUL (a bdiff delta does, its first hunk's start below 2^24), and `u` then the text
//! elsewhere. 7.2 compresses a text over 1,000,000 bytes as a stream of frames' pieces whose frame names no size; slates
//! writes one frame naming its size there too, which every reader of a zstd chunk decodes alike (7.2's
//! `zstdrevlogcompressor.decompress` reads a frame either way, and so does `crate::revlog`).
//!
//! **Inline** (`revlog.py` `_enforceinlinesize`, `_maxinline`): a revlog may keep its chunks in its index file, each
//! after its entry, while they hold under 131,072 bytes; past that 7.2 splits it into an index file and a data file and
//! never joins them again. A changelog is never inline (`changelog.py` opens it `may_inline=False`). A store rendered
//! whole is split exactly where 7.2's would be once the same chunks landed, since chunks only grow a log.
//!
//! **One state a thread.** The zstd context (its tables, a few MiB at level 3) and the buffer a frame is made in are
//! kept on the calling thread (a shard's; the runtime is thread-per-core), made at its first chunk and kept until
//! [`let_go`], so a stream makes one, never one a revision. Measured on git's deflate states (A-868): one a unit made a
//! clone's states O(units). The buffer is at most the largest chunk's zstd bound since the last let-go.
//!
//! **Counted.** [`take_counts`]: each pass's chunks, plain and stored bytes and nanoseconds on the clock the daemon
//! installs ([`install_clock`]; none installed, the nanoseconds stay zero), on this thread since the last call; the
//! server counts them on its shard (`vcs_store.hg_stream_compress_*`), so the per-stream compression piece (b) removes
//! has a number to beat.

use std::cell::{Cell, RefCell};
use std::sync::OnceLock;

use zstd::zstd_safe::{self, CCtx, CParameter, InBuffer, OutBuffer, ResetDirective};

use crate::read::to_u64;

/// Format: 7.2's zstd level for revlog chunks (`storage.revlog.zstd.level`'s default, `zstdrevlogcompressor`'s
/// `level=3`), kept exact for rendered stock-format revlogs (`render::render`).
pub const ZSTD_LEVEL: i32 = 3;
/// Derived: fastest positive RFC 8878 zstd level (`1`, matching `slates_machine::probes::ZSTD_LEVELS[0]`
/// and `vcs_http::hg::FASTEST_COMPRESSING_LEVEL`) for push/import segment revlog-chunk storage
/// (`push::chunked`): ~3-4x faster compression and ~10x smaller `CCtx` working tables than level 3
/// with standard RFC 8878 frames decoded at full speed by stock `hg 7.2` and [`decode`] (W12-A1b /
/// Card W13-9, R3).
pub const STORAGE_ZSTD_LEVEL: i32 = 1;
/// Format: RFC 8878 §3.1.1.2.2 maximum zstd block size (`128 KiB`); streaming multi-block storage
/// payloads in this unit guarantees 100% bit-identical frames across all step budgets (`1..=u64::MAX`)
/// and worker counts (P1-4, R8).
const ZSTD_STREAM_BLOCK_BYTES: usize = 1 << 17;
/// Format: the shortest text 7.2's zstd revlog compressor tries (`zstdrevlogcompressor.compress`, `insize < 50`).
pub const SHORTEST_COMPRESSED: usize = 50;
/// Format: the chunk bytes a revlog may hold and stay inline (`revlog.py` `_maxinline`, its split at `total_size <
/// _maxinline` failing).
pub const MAX_INLINE_DATA: u64 = 131_072;
/// Format: the header of a chunk stored as it is (`revlog.compress`'s `u`).
const UNCOMPRESSED: u8 = b'u';

/// Which writer a chunk was made for, so each is counted apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pass {
  /// A stream's count: its chunks' lengths, for the files' sizes its head names first.
  Count,
  /// A stream's or a rendering's write: the chunks themselves.
  Send,
}

/// One pass's chunks since the last [`take_counts`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PassCounts {
  /// Chunks made.
  pub chunks: u64,
  /// Their plain bytes.
  pub plain_bytes: u64,
  /// Their stored bytes, headers in.
  pub stored_bytes: u64,
  /// Nanoseconds making them, on the installed clock.
  pub ns: u64,
}

/// Each pass's counts on this thread since the last [`take_counts`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChunkCounts {
  /// A stream's count pass.
  pub count: PassCounts,
  /// A stream's send pass and a rendering.
  pub send: PassCounts,
  /// Chunks a fetch decoded on its shard ([`decode_counted`]; goal 93, main's ruling (b): a stored chunk made into the
  /// delta a changegroup sends): its `plain_bytes` what they made.
  pub decode: PassCounts,
  /// The most bytes one of those decodes made (main's ruling (b), its condition (1)).
  pub decode_most: u64,
  /// Chunks a stream's send pass copied as the store keeps them ([`count_kept`]; main's ruling (b)): their
  /// `stored_bytes` what was copied, nothing made or timed.
  pub kept: PassCounts,
}

/// Why a chunk could not be made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChunkRefused {
  /// No zstd context or buffer could be had: libzstd's allocation failed, or this thread's state was already lent
  /// (a chunk asked inside another's making, which no caller does).
  NoState,
  /// libzstd refused the frame: its error's name.
  Engine(&'static str),
}

/// A chunk's form (the module doc's rule), its bytes borrowed from the plain text or the thread's buffer.
enum Stored<'s> {
  /// The plain text, stored empty.
  Empty,
  /// One zstd frame.
  Framed(&'s [u8]),
  /// The plain text as it is: it begins with a NUL.
  Raw(&'s [u8]),
  /// `u` and the plain text.
  Marked(&'s [u8]),
}

impl Stored<'_> {
  /// Its stored length, header in.
  fn len(&self) -> u64 {
    match self {
      Stored::Empty => 0,
      Stored::Framed(bytes) | Stored::Raw(bytes) => to_u64(bytes.len()),
      Stored::Marked(bytes) => to_u64(bytes.len()).saturating_add(1),
    }
  }

  /// Appends its stored bytes to `out`.
  fn put(&self, out: &mut Vec<u8>) {
    match self {
      Stored::Empty => {}
      Stored::Framed(bytes) | Stored::Raw(bytes) => out.extend_from_slice(bytes),
      Stored::Marked(bytes) => {
        out.push(UNCOMPRESSED);
        out.extend_from_slice(bytes);
      }
    }
  }
}

/// A thread's compression state: the context, made at the first chunk, and the buffer a frame is made in.
struct State {
  context: Option<CCtx<'static>>,
  frame: Vec<u8>,
}

/// A thread's revlog-chunk decompression state ([`decode_within`], [`decode_counted`]): one bare
/// [`crate::compression::ZstdDecoder`] (`KEPT_ZSTD_PER_THREAD = 1`, auto-trimmed to zero streaming
/// window buffers) and one bounded scratch buffer shrunk back to [`decode_window_bytes`] after
/// large blobs.
struct DecodeState {
  zstd: crate::compression::ZstdDecoder,
  scratch: Vec<u8>,
}

impl DecodeState {
  fn new() -> Self {
    Self {
      zstd: crate::compression::ZstdDecoder::new(),
      scratch: Vec::new(),
    }
  }
}

thread_local! {
  static STATE: RefCell<State> = const {
    RefCell::new(State {
      context: None,
      frame: Vec::new(),
    })
  };
  static STORAGE_STATE: RefCell<State> = const {
    RefCell::new(State {
      context: None,
      frame: Vec::new(),
    })
  };
  static DECODE_STATE: RefCell<DecodeState> = RefCell::new(DecodeState::new());
  static COUNTS: Cell<ChunkCounts> = const {
    Cell::new(ChunkCounts {
      count: PassCounts {
        chunks: 0,
        plain_bytes: 0,
        stored_bytes: 0,
        ns: 0,
      },
      send: PassCounts {
        chunks: 0,
        plain_bytes: 0,
        stored_bytes: 0,
        ns: 0,
      },
      decode: PassCounts {
        chunks: 0,
        plain_bytes: 0,
        stored_bytes: 0,
        ns: 0,
      },
      decode_most: 0,
      kept: PassCounts {
        chunks: 0,
        plain_bytes: 0,
        stored_bytes: 0,
        ns: 0,
      },
    })
  };
}

/// The clock chunks are timed on: the daemon's, installed once ([`install_clock`]).
static CLOCK: OnceLock<fn() -> u64> = OnceLock::new();

/// Installs the clock every thread's chunks are timed on, in nanoseconds (the daemon's shard clock); whether this call
/// installed it (only the first does).
pub fn install_clock(clock: fn() -> u64) -> bool {
  CLOCK.set(clock).is_ok()
}

/// The installed clock's reading; zero with none.
pub(crate) fn now_ns() -> u64 {
  CLOCK.get().map_or(0, |clock| clock())
}

/// Appends `plain`'s stored chunk to `out` (the module doc's rule), counted under `pass`: its stored length.
///
/// # Errors
/// [`ChunkRefused`] where no zstd state could be had or libzstd refused the frame; `out` is left as it was.
pub fn chunk(plain: &[u8], pass: Pass, out: &mut Vec<u8>) -> Result<u64, ChunkRefused> {
  stored(plain, pass, |stored| {
    stored.put(out);
    stored.len()
  })
}

/// `plain`'s stored chunk's length (the module doc's rule), counted under `pass`, the chunk itself let go.
///
/// # Errors
/// As [`chunk`].
pub fn chunk_len(plain: &[u8], pass: Pass) -> Result<u64, ChunkRefused> {
  stored(plain, pass, |stored| stored.len())
}

/// `stored`, a chunk of revision `rev` (named in a refusal), decoded to its plain bytes by its header, every kind 7.2
/// reads: none, `u`, a leading NUL, zlib's `x` and zstd's `(` (`crate::revlog::decode_chunk`, the reader's own), each
/// byte charged to `admission`.
///
/// # Errors
/// As [`crate::revlog::decode_chunk`].
pub fn decode(
  stored: &[u8],
  rev: u32,
  admission: &mut crate::Admission,
) -> Result<Vec<u8>, crate::revlog::Refused> {
  crate::revlog::decode_chunk(stored, rev, admission)
}

/// Why a stored revlog chunk could not be decoded within its byte limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodeRefused {
  /// The decoded bytes exceed the caller's remaining admission (`most`).
  PastAdmission(crate::PastAdmission),
  /// The stored chunk header, stream, or framing is corrupt or unsupported.
  Corrupt,
}

/// Derived retained capacity ceiling for thread-local decode scratch: Mercurial's inline revlog
/// window ([`MAX_INLINE_DATA`], 128 KiB), preventing RSS spikes after decompressing large blobs.
pub(crate) fn decode_window_bytes() -> usize {
  usize::try_from(MAX_INLINE_DATA).unwrap_or(usize::MAX)
}

/// Clears `buf` and releases its heap allocation whenever capacity exceeds `cap`, preventing
/// oversized TLS scratch retention across both normal and error paths (P2-8).
fn trim_scratch(buf: &mut Vec<u8>, cap: usize) {
  buf.clear();
  if buf.capacity() > cap {
    *buf = Vec::new();
  }
}

/// Clears `scratch` and releases its heap allocation whenever a large blob grew it past
/// [`decode_window_bytes`].
fn trim_decode_scratch(scratch: &mut Vec<u8>) {
  trim_scratch(scratch, decode_window_bytes());
}

/// Maps a [`crate::compression::StreamRefusal`] during one-shot chunk decoding into [`DecodeRefused`].
fn map_stream_refusal(err: crate::compression::StreamRefusal, most: u64) -> DecodeRefused {
  match err {
    crate::compression::StreamRefusal::PastAdmission { past, .. } => {
      DecodeRefused::PastAdmission(crate::PastAdmission {
        asked: past.asked.max(most.saturating_add(1)),
        left: most,
      })
    }
    _ => DecodeRefused::Corrupt,
  }
}

/// Validates that `bytes.len() <= most` and copies `bytes` into an exact-sized `Vec<u8>`.
fn copy_within(bytes: &[u8], most: u64) -> Result<Vec<u8>, DecodeRefused> {
  let len = to_u64(bytes.len());
  if len > most {
    return Err(DecodeRefused::PastAdmission(crate::PastAdmission {
      asked: len,
      left: most,
    }));
  }
  let mut out = Vec::new();
  out
    .try_reserve_exact(bytes.len())
    .map_err(|_| DecodeRefused::Corrupt)?;
  out.extend_from_slice(bytes);
  Ok(out)
}

/// Decodes a zstd or zlib stored revlog chunk using `state`'s reusable bare decoder and bounded
/// scratch buffer, always shrinking `state.scratch` back within [`decode_window_bytes`] on exit.
fn decode_compressed_with(
  state: &mut DecodeState,
  engine: crate::compression::Engine,
  stored: &[u8],
  most: u64,
) -> Result<Vec<u8>, DecodeRefused> {
  let held =
    crate::compression::decoder_held(engine, stored).map_err(|_| DecodeRefused::Corrupt)?;
  let mut admission = crate::Admission::new(most.saturating_add(held));
  state.scratch.clear();
  let inflated = match engine {
    crate::compression::Engine::Zstd => state
      .zstd
      .inflate_into(stored, &mut admission, &mut state.scratch)
      .map(|_| ()),
    crate::compression::Engine::Zlib => {
      crate::compression::inflate_zlib_reused(stored, &mut admission, &mut state.scratch)
        .map(|_| ())
    }
    _ => return Err(DecodeRefused::Corrupt),
  };
  let result = match inflated {
    Ok(()) => copy_within(&state.scratch, most),
    Err(err) => Err(map_stream_refusal(err, most)),
  };
  trim_decode_scratch(&mut state.scratch);
  state.zstd.trim();
  result
}

/// Decodes `stored` into at most `most` plain bytes (charging decoder state separately), reusing
/// this thread's bare `ZstdDecoder` and bounded scratch buffer while distinguishing admission
/// exhaustion from corrupt chunk data.
fn decode_within_typed(stored: &[u8], most: u64) -> Result<Vec<u8>, DecodeRefused> {
  let engine = match stored.first() {
    None => return Ok(Vec::new()),
    Some(&0) => return copy_within(stored, most),
    Some(&UNCOMPRESSED) => return copy_within(stored.get(1..).unwrap_or_default(), most),
    Some(&crate::revlog::ZLIB) => crate::compression::Engine::Zlib,
    Some(&crate::revlog::ZSTD) => crate::compression::Engine::Zstd,
    Some(_) => return Err(DecodeRefused::Corrupt),
  };
  DECODE_STATE.with(|cell| {
    if let Ok(mut state) = cell.try_borrow_mut() {
      return decode_compressed_with(&mut state, engine, stored, most);
    }
    let mut local = DecodeState::new();
    decode_compressed_with(&mut local, engine, stored, most)
  })
}

/// `stored`, a chunk as a revlog keeps it, decoded into at most `most` bytes: its decoder's own memory charged apart
/// ([`crate::compression`]'s `decoder_held`), so `most` bounds what it makes; none where it does not decode or makes
/// more. The changeset store's reader of a text held as a chunk (goal 93, main's ruling (b) of 2026-11-25), installed by
/// the daemon (`slates_store::texts::install_chunk_decoder`).
pub fn decode_within(stored: &[u8], most: u64) -> Option<Vec<u8>> {
  decode_within_typed(stored, most).ok()
}

/// Records a batch of decoded stored revlog chunks on this thread's [`COUNTS`] (`decode` and
/// `decode_most`), operating directly on `u64` counters so batch folding preserves exact chunk
/// counts, per-chunk maxima, and 32-bit (`i686`) totals without `usize` truncation.
pub(crate) fn record_decoded_batch(
  chunks: u64,
  plain_bytes: u64,
  stored_bytes: u64,
  most_bytes: u64,
  ns: u64,
) {
  if chunks == 0 {
    return;
  }
  COUNTS.with(|counts| {
    let mut now = counts.get();
    now.decode.chunks = now.decode.chunks.saturating_add(chunks);
    now.decode.plain_bytes = now.decode.plain_bytes.saturating_add(plain_bytes);
    now.decode.stored_bytes = now.decode.stored_bytes.saturating_add(stored_bytes);
    now.decode.ns = now.decode.ns.saturating_add(ns);
    now.decode_most = now.decode_most.max(most_bytes);
    counts.set(now);
  });
}

/// Records one decoded stored revlog chunk on this thread's [`COUNTS`] (`decode` and
/// `decode_most`), shared by [`decode_counted`] and `serve::getbundle`'s reusable chunk decoder so
/// shard decompression telemetry stays exact without per-chunk heap allocation.
pub(crate) fn record_decoded(plain_bytes: usize, stored_bytes: usize, ns: u64) {
  let plain = to_u64(plain_bytes);
  let stored = to_u64(stored_bytes);
  record_decoded_batch(1, plain, stored, plain, ns);
}

/// [`decode_within`] on a fetch's shard, counted on this thread ([`ChunkCounts::decode`], [`ChunkCounts::decode_most`]):
/// a stored chunk a fetch sends as its delta. Returns [`DecodeRefused::PastAdmission`] when the
/// decoded payload exceeds `most`, and [`DecodeRefused::Corrupt`] when the stored chunk is invalid.
///
/// # Errors
/// [`DecodeRefused::PastAdmission`] if `most` is too small for the decoded bytes, or
/// [`DecodeRefused::Corrupt`] if `stored` fails header or stream decoding.
pub fn decode_counted(stored: &[u8], most: u64) -> Result<Vec<u8>, DecodeRefused> {
  let start = now_ns();
  let plain = decode_within_typed(stored, most)?;
  let spent = now_ns().saturating_sub(start);
  record_decoded(plain.len(), stored.len(), spent);
  Ok(plain)
}

/// Whether a revlog whose chunks hold `data` bytes is inline (the module doc): one that may be (any but a changelog)
/// under 7.2's [`MAX_INLINE_DATA`].
pub fn inline(may_inline: bool, data: u64) -> bool {
  may_inline && data < MAX_INLINE_DATA
}

/// `plain`'s chunk made and handed to `then`, the pass counted. Always trims `STATE.frame` back
/// within [`decode_window_bytes`] on both `Ok` and `Err` exits, matching [`chunk_storage`].
fn stored<T>(
  plain: &[u8],
  pass: Pass,
  then: impl FnOnce(&Stored<'_>) -> T,
) -> Result<T, ChunkRefused> {
  let start = now_ns();
  let made = STATE.with(|state| {
    let mut state = state.try_borrow_mut().map_err(|_| ChunkRefused::NoState)?;
    let State { context, frame } = &mut *state;
    let res = stored_with(context, frame, plain, then);
    trim_scratch(frame, decode_window_bytes());
    res
  });
  let (answer, length) = made?;
  let spent = now_ns().saturating_sub(start);
  COUNTS.with(|counts| {
    let mut now = counts.get();
    let at = match pass {
      Pass::Count => &mut now.count,
      Pass::Send => &mut now.send,
    };
    at.chunks = at.chunks.saturating_add(1);
    at.plain_bytes = at.plain_bytes.saturating_add(to_u64(plain.len()));
    at.stored_bytes = at.stored_bytes.saturating_add(length);
    at.ns = at.ns.saturating_add(spent);
    counts.set(now);
  });
  Ok(answer)
}

/// Inner encoder invoked by [`stored`] so [`trim_scratch`] always runs on both `Ok` and `Err`.
fn stored_with<T>(
  context: &mut Option<CCtx<'static>>,
  frame: &mut Vec<u8>,
  plain: &[u8],
  then: impl FnOnce(&Stored<'_>) -> T,
) -> Result<(T, u64), ChunkRefused> {
  let stored = if plain.is_empty() {
    Stored::Empty
  } else if plain.len() >= SHORTEST_COMPRESSED && framed(context, frame, plain)? < plain.len() {
    Stored::Framed(frame.as_slice())
  } else if plain.first() == Some(&0) {
    Stored::Raw(plain)
  } else {
    Stored::Marked(plain)
  };
  let length = stored.len();
  Ok((then(&stored), length))
}

/// Appends `plain`'s stored revlog chunk to `out` at [`STORAGE_ZSTD_LEVEL`], reusing this thread's
/// storage zstd context (`STORAGE_STATE`) so parallel push segment workers compress thousands of
/// slices with zero per-slice `CCtx` allocations (W12-A1b / Card W13-9).
///
/// # Errors
/// [`ChunkRefused`] where no zstd state could be had or libzstd refused the frame; `out` is left as
/// it was.
pub fn chunk_storage(plain: &[u8], out: &mut Vec<u8>) -> Result<u64, ChunkRefused> {
  STORAGE_STATE.with(|state| {
    let mut state = state.try_borrow_mut().map_err(|_| ChunkRefused::NoState)?;
    let State { context, frame } = &mut *state;
    let res = chunk_storage_with(context, frame, plain, out);
    trim_scratch(frame, decode_window_bytes());
    res
  })
}

/// Inner storage chunk encoder invoked by [`chunk_storage`] so [`trim_scratch`] always runs on
/// both `Ok` and `Err` exits.
fn chunk_storage_with(
  context: &mut Option<CCtx<'static>>,
  frame: &mut Vec<u8>,
  plain: &[u8],
  out: &mut Vec<u8>,
) -> Result<u64, ChunkRefused> {
  let stored = if plain.is_empty() {
    Stored::Empty
  } else if plain.len() >= SHORTEST_COMPRESSED
    && framed_storage(context, frame, plain)? < plain.len()
  {
    Stored::Framed(frame.as_slice())
  } else if plain.first() == Some(&0) {
    Stored::Raw(plain)
  } else {
    Stored::Marked(plain)
  };
  stored.put(out);
  Ok(stored.len())
}

/// Encodes `plain` as one zstd frame at [`STORAGE_ZSTD_LEVEL`] naming its pledged size: single
/// blocks (`<= ZSTD_STREAM_BLOCK_BYTES`) use one-shot `compress2`, while multi-block payloads
/// stream through `compress_stream2` in `ZSTD_STREAM_BLOCK_BYTES` pieces so output is 100%
/// bit-identical to stepped [`crate::push::chunked::Chunked`] across every step budget (P1-4, R8).
fn framed_storage(
  context: &mut Option<CCtx<'static>>,
  frame: &mut Vec<u8>,
  plain: &[u8],
) -> Result<usize, ChunkRefused> {
  if plain.len() <= ZSTD_STREAM_BLOCK_BYTES {
    return framed_at_level(context, frame, plain, STORAGE_ZSTD_LEVEL);
  }
  let engine = |code| ChunkRefused::Engine(zstd_safe::get_error_name(code));
  let ctx = ensure_cctx(context, STORAGE_ZSTD_LEVEL)?;
  ctx.reset(ResetDirective::SessionOnly).map_err(engine)?;
  ctx
    .set_pledged_src_size(Some(to_u64(plain.len())))
    .map_err(engine)?;
  frame.clear();
  frame
    .try_reserve_exact(zstd_safe::compress_bound(plain.len()))
    .map_err(|_| ChunkRefused::NoState)?;
  let chunks_total = plain.len().div_ceil(ZSTD_STREAM_BLOCK_BYTES);
  for (idx, piece) in plain.chunks(ZSTD_STREAM_BLOCK_BYTES).enumerate() {
    let last = idx.saturating_add(1) == chunks_total;
    stream_zstd_piece(ctx, frame, piece, last, plain.len())?;
  }
  Ok(frame.len())
}

/// Initializes `context` at `level` on first use and returns a mutable borrow.
fn ensure_cctx<'a>(
  context: &'a mut Option<CCtx<'static>>,
  level: i32,
) -> Result<&'a mut CCtx<'static>, ChunkRefused> {
  if context.is_none() {
    let mut made = CCtx::try_create().ok_or(ChunkRefused::NoState)?;
    made
      .set_parameter(CParameter::CompressionLevel(level))
      .map_err(|code| ChunkRefused::Engine(zstd_safe::get_error_name(code)))?;
    *context = Some(made);
  }
  context.as_mut().ok_or(ChunkRefused::NoState)
}

/// Feeds one contiguous `piece` through `ctx.compress_stream2` into `frame`, finalizing when
/// `last` is true.
fn stream_zstd_piece(
  ctx: &mut CCtx<'static>,
  frame: &mut Vec<u8>,
  piece: &[u8],
  last: bool,
  total_plain_len: usize,
) -> Result<(), ChunkRefused> {
  let engine = |code| ChunkRefused::Engine(zstd_safe::get_error_name(code));
  let directive = if last {
    zstd_safe::zstd_sys::ZSTD_EndDirective::ZSTD_e_end
  } else {
    zstd_safe::zstd_sys::ZSTD_EndDirective::ZSTD_e_continue
  };
  let mut input = InBuffer::around(piece);
  loop {
    let at = frame.len();
    let mut output = OutBuffer::around_pos(frame, at);
    let remaining = ctx
      .compress_stream2(&mut output, &mut input, directive)
      .map_err(engine)?;
    let consumed = input.pos() == piece.len();
    if consumed && (!last || remaining == 0) {
      return Ok(());
    }
    if frame.len() == frame.capacity() {
      frame
        .try_reserve(zstd_safe::compress_bound(total_plain_len).max(1))
        .map_err(|_| ChunkRefused::NoState)?;
    }
  }
}

/// `plain` as one zstd frame at [`ZSTD_LEVEL`] naming its size, made in `frame` with the thread's context (made here at
/// its first use): the frame's length.
fn framed(
  context: &mut Option<CCtx<'static>>,
  frame: &mut Vec<u8>,
  plain: &[u8],
) -> Result<usize, ChunkRefused> {
  framed_at_level(context, frame, plain, ZSTD_LEVEL)
}

/// `plain` as one zstd frame at `level` naming its size, made in `frame` with `context` (created on
/// first use): the frame's length.
fn framed_at_level(
  context: &mut Option<CCtx<'static>>,
  frame: &mut Vec<u8>,
  plain: &[u8],
  level: i32,
) -> Result<usize, ChunkRefused> {
  let context = ensure_cctx(context, level)?;
  frame.clear();
  frame
    .try_reserve_exact(zstd_safe::compress_bound(plain.len()))
    .map_err(|_| ChunkRefused::NoState)?;
  // `compress2` writes from the buffer's start and sets its length; a one-shot frame names its content's size, as
  // python-zstandard's `ZstdCompressor.compress` writes it.
  context
    .compress2(frame, plain)
    .map_err(|code| ChunkRefused::Engine(zstd_safe::get_error_name(code)))
}

/// Counts one chunk of `stored` bytes a stream sent as the store keeps it, made by no pass here (main's ruling (b)): so a
/// stream that compresses nothing still shows what it sent, and its counts are not read as lost.
pub fn count_kept(stored: u64) {
  COUNTS.with(|counts| {
    let mut now = counts.get();
    now.kept.chunks = now.kept.chunks.saturating_add(1);
    now.kept.stored_bytes = now.kept.stored_bytes.saturating_add(stored);
    counts.set(now);
  });
}

/// This thread's counts since its last call, begun again at zero (the server counts them on its shard).
pub fn take_counts() -> ChunkCounts {
  COUNTS.with(|counts| counts.replace(ChunkCounts::default()))
}

/// Read-only total byte capacity currently retained in this thread's revlog-chunk TLS scratch
/// buffers (`STATE.frame`, `STORAGE_STATE.frame`, and `DECODE_STATE.scratch`) without releasing
/// them.
pub fn held_scratch_bytes() -> u64 {
  let comp = STATE
    .try_with(|state| {
      state
        .try_borrow()
        .map_or(0, |state| to_u64(state.frame.capacity()))
    })
    .unwrap_or(0);
  let storage_comp = STORAGE_STATE
    .try_with(|state| {
      state
        .try_borrow()
        .map_or(0, |state| to_u64(state.frame.capacity()))
    })
    .unwrap_or(0);
  let decomp = DECODE_STATE
    .try_with(|state| {
      state
        .try_borrow()
        .map_or(0, |state| to_u64(state.scratch.capacity()))
    })
    .unwrap_or(0);
  comp.saturating_add(storage_comp).saturating_add(decomp)
}

/// Drops this thread's zstd compression/decompression contexts and buffers (a shard gone idle):
/// the bytes the buffers held.
pub fn let_go() -> u64 {
  let comp = STATE
    .try_with(|state| {
      state.try_borrow_mut().map_or(0, |mut state| {
        state.context = None;
        to_u64(core::mem::take(&mut state.frame).capacity())
      })
    })
    .unwrap_or(0);
  let storage_comp = STORAGE_STATE
    .try_with(|state| {
      state.try_borrow_mut().map_or(0, |mut state| {
        state.context = None;
        to_u64(core::mem::take(&mut state.frame).capacity())
      })
    })
    .unwrap_or(0);
  let decomp = DECODE_STATE
    .try_with(|state| {
      state.try_borrow_mut().map_or(0, |mut state| {
        state.zstd = crate::compression::ZstdDecoder::new();
        to_u64(core::mem::take(&mut state.scratch).capacity())
      })
    })
    .unwrap_or(0);
  comp.saturating_add(storage_comp).saturating_add(decomp)
}

#[cfg(test)]
mod tests {
  use super::{
    DECODE_STATE, DecodeRefused, Pass, chunk, decode_counted, decode_window_bytes, decode_within,
    decode_within_typed, let_go,
  };

  fn decode_scratch_capacity() -> usize {
    DECODE_STATE.with(|state| state.borrow().scratch.capacity())
  }

  fn decode_zstd_reuses() -> u64 {
    DECODE_STATE.with(|state| state.borrow().zstd.reuses())
  }

  /// W12-A2 TLS decode scratch shrink & forged-FCS guard. Do: decode two small zstd chunks, then
  /// decode a large blob (`4 x window_bytes`), then attempt a forged-FCS 64 MiB zstd bomb frame
  /// under a tight limit. Expect: TLS bare `ZstdDecoder` reuses across chunks (`reuses >= 1`),
  /// exact decoded bytes for every valid chunk, scratch capacity shrunk back to `<= window_bytes`
  /// after the large blob, and the forged-FCS frame refused with `PastAdmission` without leaving
  /// oversized scratch behind.
  #[test]
  fn revlog_chunk_tls_scratch_shrinks_after_large_blob() {
    let _ = let_go();
    let window = decode_window_bytes();
    let small_plain = vec![b'a'; 1024];
    let mut small_stored = Vec::new();
    chunk(&small_plain, Pass::Send, &mut small_stored).unwrap();
    assert_eq!(
      decode_within(&small_stored, 1 << 20).as_deref(),
      Some(small_plain.as_slice())
    );
    assert_eq!(decode_counted(&small_stored, 1 << 20).unwrap(), small_plain);
    assert!(
      decode_zstd_reuses() >= 1,
      "TLS bare ZstdDecoder must be reused across chunks"
    );

    let big_len = window.saturating_mul(4).saturating_add(4096);
    let big_plain: Vec<u8> = (0..big_len)
      .map(|i| u8::try_from((i.wrapping_mul(31)) & 0xff).unwrap_or(0))
      .collect();
    let mut big_stored = Vec::new();
    chunk(&big_plain, Pass::Send, &mut big_stored).unwrap();
    let decoded = decode_within(&big_stored, (big_len as u64).saturating_mul(2)).unwrap();
    assert_eq!(decoded, big_plain);
    assert!(
      decode_scratch_capacity() <= window,
      "TLS scratch cap {} exceeded window_bytes {window} after large blob",
      decode_scratch_capacity()
    );

    // Forged Frame_Content_Size = 64 MiB with 1 KiB window descriptor and 1-byte raw last block.
    let mut forged = Vec::with_capacity(14);
    forged.extend_from_slice(&0xFD2F_B528_u32.to_le_bytes());
    forged.push(0x80); // FCS_Flag = 2 (4-byte FCS), Single_Segment = 0
    forged.push(0x00); // windowLog = 10 (1 KiB)
    forged.extend_from_slice(&(64_u32 << 20).to_le_bytes());
    forged.extend_from_slice(&[0x09, 0x00, 0x00, b'A']); // 1-byte last raw block
    let err = decode_within_typed(&forged, 4096).unwrap_err();
    assert!(
      matches!(
        err,
        DecodeRefused::PastAdmission(_) | DecodeRefused::Corrupt
      ),
      "forged FCS frame must be refused, got {err:?}"
    );
    assert!(
      decode_scratch_capacity() <= window,
      "forged FCS frame left TLS scratch cap {} > {window}",
      decode_scratch_capacity()
    );
    let _ = let_go();
  }

  /// P2-8a RED->GREEN: `chunk_storage` must release oversized `STORAGE_STATE.frame` back to
  /// capacity `0` (not `shrink_to(cap)`) whenever a large delta grows it past `decode_window_bytes`.
  #[test]
  fn p2_8_chunk_storage_releases_oversized_frame_to_zero() {
    let _ = let_go();
    let window = decode_window_bytes();
    let big_len = window.saturating_mul(4).saturating_add(4096);
    let big_plain: Vec<u8> = (0..big_len)
      .map(|i| u8::try_from((i.wrapping_mul(17)) & 0xff).unwrap_or(0))
      .collect();
    let mut out = Vec::new();
    super::chunk_storage(&big_plain, &mut out).unwrap();
    let cap = super::STORAGE_STATE.with(|s| s.borrow().frame.capacity());
    assert_eq!(
      cap, 0,
      "chunk_storage must drop oversized frame allocation (capacity == 0), got {cap}"
    );
    let _ = let_go();
  }

  /// R2 Hg-P3-4 RED->GREEN: `stored` (`chunk` / `chunk_len`) must release oversized `STATE.frame`
  /// back to capacity `0` whenever a large blob grows it past `decode_window_bytes`, matching
  /// `chunk_storage`.
  #[test]
  fn r2_stored_trims_oversized_frame_scratch_to_zero() {
    let _ = let_go();
    let window = decode_window_bytes();
    let big_len = window.saturating_mul(4).saturating_add(4096);
    let big_plain: Vec<u8> = (0..big_len)
      .map(|i| u8::try_from((i.wrapping_mul(19)) & 0xff).unwrap_or(0))
      .collect();
    let mut out = Vec::new();
    chunk(&big_plain, Pass::Send, &mut out).unwrap();
    let cap = super::STATE.with(|s| s.borrow().frame.capacity());
    assert_eq!(
      cap, 0,
      "revlog_chunk::stored must drop oversized STATE.frame allocation (capacity == 0), got {cap}"
    );
    let _ = let_go();
  }
}
