//! Mercurial's HTTP version 1 served (A-650 part 1; §4.17.3 "The wire surface"; 7.2's `wireprotoserver.py`
//! `handlewsgirequest`, `_callhttp`, `_httpresponsetype` and `httpv1protocolhandler` \[C\]): a request's command and
//! arguments read through A-569's codecs ([`crate::http`]), the command answered as the session answers it (its
//! dispatch over the HTTP transport, [`session`]), and the answer framed as 7.2 frames it over HTTP.
//!
//! **A request.** Its command is the query's last `cmd` field; its arguments are read by 7.2's spec for the command
//! from the query and either the body's front (`X-HgArgs-Post`) or the numbered `X-HgArg-<N>` headers. One naming no
//! command of 7.2's table is answered as 7.2 answers a wire request it cannot serve ("requested wire protocol command
//! is not available over HTTP"); a request that is no wire request at all (hgweb's pages) is its caller's to route.
//!
//! **An answer** (`_callhttp`). A string is `application/mercurial-0.1`, as it is. An error is `application/hg-error`,
//! its words the body, ended by a line end as 7.2 forwards an abort (`exc.message + b'\n'`), or 7.2's own words where
//! 7.2 has them. A stream (`getbundle`'s) is `application/mercurial-0.2` to a client that reads `0.2` and names an
//! engine this crate writes: a byte giving the engine's name's length, the name, then the stream as that engine
//! compresses it; to any other client, `application/mercurial-0.1` compressed by zlib, which every client inflates
//! (`_httpresponsetype`). The abort part 7.2 answers a refused bundle2 request with goes uncompressed to a `0.2`
//! client, as 7.2 sends it. Every answer here is a `200`: hgweb's statuses (401, 403, 404, 405) are decided by the
//! caller from the request's head, before this module is asked.
//!
//! **Compression is the caller's** ([`Compressor`]): the engine among those the client reads, in the client's order,
//! and the level within the engine's range, which §4.17.3 learns from the connection's delivery rate and the
//! repository's own compression speed and ratio. An engine the client does not read is refused, never sent. Every
//! byte of an answer is charged to the request's admission before it is made, a compressed stream's at its engine's
//! documented bound ([`compression::bound`]).
//!
//! **A push** (A-680 part 2b; 7.2's `wireprotov1server.unbundle` and `_callhttp`). [`unbundle_request`] reads
//! `unbundle`'s `heads` argument by its spec and takes the body after any arguments there as the bundle; the caller
//! lands the push (`crate::push`'s steps over the repository it holds) and [`pushed`] frames what it came to as 7.2
//! frames each answer of `unbundle`: a bundle2 reply (accepted, or holding its error part) in
//! `application/mercurial-0.1` as it is, with no engine whatever the client reads (`streamreslegacy`); a refusal before
//! the bundle2 was processed as `pusherr` in `0.1` (`0`, a line end, the words, a line end); a bundle1 in 7.2's
//! `bundle2required` words, out of band.
//!
//! **A `pushkey`** (A-758, [`super::keys`]) is landed as a push of one advisory `pushkey` part through the same caller:
//! [`pushkey_request`] reads its four arguments and writes that push, or answers a namespace no key is moved in at once,
//! and [`pushkeyed`] frames what the push came to as the command's string in `application/mercurial-0.1` (`1` or `0`,
//! then any words for the client). A `batch` holding a `pushkey` call is answered by its caller a call at a time
//! ([`batch_request`], [`session::Batch`]), the call's push landed between its neighbours, and only over `POST`, as
//! 7.2 checks a batched call's `push` permission.
//!
//! **Stricter than 7.2, on purpose.** A named argument the request lacks, or post arguments that are not a length
//! within the body, is answered out of band, where 7.2's `KeyError` and `int()` end in a `500`; so is a `heads` item
//! that is not hexadecimal, where 7.2's `bin` fails.
//!
//! **Differs from 7.2, on purpose.** Over HTTP 7.2 captures what its server prints while it takes a push (`adding
//! changesets`, `added 1 changesets with 1 changes to 1 files`; `exchange.unbundle`'s `captureoutput` for a `remote:http`
//! URL) into `output` parts of the reply, which its client prints after `remote:`. They are its progress words, not the
//! push's answer: no part a client acts on, so a reply here carries none of them, as a push over SSH here prints none.

use super::Refusal;
use super::getbundle::{Answering, Store};
use super::keys;
use super::session::{
  self, Answer, BUNDLE2_REQUIRED, Batch, Refused, Transport, dispatch, spec_of,
};
use crate::compression::{self, Engine};
use crate::http::{self, MEDIA_TYPE_ERROR, MEDIA_TYPE_V1, MEDIA_TYPE_V2, ProtocolCaps, Request};
use crate::push::Outcome;
use crate::push::check::{self, HeadsArgument, HeadsArgumentRefusal};
use crate::push::reply::Reply;
use crate::read::to_u64;
use crate::{Admission, PastAdmission};

/// Format: the protocol capability a client that reads `application/mercurial-0.2` sends (`X-HgProto`).
const READS_V2: &[u8] = b"0.2";

/// Format: the line end that ends an error's words, as 7.2 forwards an abort over HTTP (`exc.message + b'\n'`).
const LINE_END: u8 = b'\n';

/// Format: the bytes before an `application/mercurial-0.2` body's engine name: the one byte giving its length
/// (`genversion2`).
const V2_LENGTH_BYTE: u64 = 1;

/// Format: the commands 7.2's table marks `push` (`wireprotov1server`'s `permission=b'push'`); every other command it
/// holds is `pull`.
const PUSH_COMMANDS: [&[u8]; 2] = [b"pushkey", b"unbundle"];

/// Format: the command a push's bundle is sent with, and the argument its spec names (`unbundle`, `heads`).
pub const UNBUNDLE: &[u8] = b"unbundle";
/// Format: see [`UNBUNDLE`].
const HEADS: &[u8] = b"heads";

/// Format: the command a batch is sent as, and the argument its spec names (`batch`, `cmds`).
pub const BATCH: &[u8] = b"batch";
/// Format: see [`BATCH`].
const CMDS: &[u8] = b"cmds";

/// Format: the bytes `pusherr` frames its words with (`0` and a line end before them, a line end after).
const PUSH_ERROR_FRAMING: u64 = 3;

/// Derived: boot-calibration sample length (`64 KiB`, half of RFC 8878's 128 KiB max zstd block
/// and 2x RFC 1950's 32 KiB zlib window) so one-time codec calibration takes `< 0.2 ms` while
/// exercising realistic match finding and Huffman/FSE entropy tables (R3).
pub const CALIBRATION_SAMPLE_BYTES: usize = 1 << 16;

/// Format: RFC 1950 §2.2 zlib `CMF` byte for DEFLATE (`CM = 8`) with 32 KiB window (`CINFO = 7`).
const ZLIB_CMF_DEFLATE_32K: u8 = 0x78;

/// Format: RFC 1950 §2.2 `FCHECK` modulus (`(CMF * 256 + FLG) % 31 == 0`).
const ZLIB_FCHECK_MOD: u16 = 31;

/// Format: RFC 1950 §2.2 bit shift placing the 2-bit `FLEVEL` field in bits 6..=7 of `FLG`.
const ZLIB_FLEVEL_SHIFT: u8 = 6;

/// Format: RFC 1951 §3.2.4 final empty stored DEFLATE block (`BFINAL = 1`, `BTYPE = 00`,
/// `LEN = 0x0000`, `NLEN = 0xFFFF`), terminating a parallel `FlushCompress::Sync` zlib stream.
pub const ZLIB_FINAL_BLOCK: [u8; 5] = [0x01, 0x00, 0x00, 0xFF, 0xFF];

/// Format: RFC 1950 §9 largest prime smaller than 65536 used as Adler-32 modulus.
const ADLER32_MOD: u32 = 65_521;

/// Format: RFC 1950 §9 maximum input bytes summed before modular reduction without overflowing `u32`.
const ADLER32_NMAX: usize = 5_552;

/// Format: RFC 1951 §3.2.4 worst-case `Z_SYNC_FLUSH` empty stored block overhead (1 bit-alignment
/// + BFINAL/BTYPE header byte plus 4-byte `LEN`/`NLEN` trailer `00 00 FF FF`).
const ZLIB_SYNC_FLUSH_BYTES: u64 = 5;

/// Format: byte length of [`ZLIB_FINAL_BLOCK`] (RFC 1951 §3.2.4 final empty stored DEFLATE block).
const ZLIB_FINAL_BLOCK_BYTES: u64 = 5;

/// Format: RFC 1950 §2.2 4-byte big-endian Adler-32 trailer length.
const ZLIB_ADLER32_BYTES: u64 = 4;

/// Format: exact extra upper-bound bytes beyond `compression::bound(Engine::Zlib, plain_len)` for
/// a single-slice sync-flushed RFC 1950 stream (`5` sync flush + `5` [`ZLIB_FINAL_BLOCK`] + `4`
/// Adler-32 trailer = `14` bytes).
const ZLIB_SYNC_EXTRA_BYTES: u64 =
  ZLIB_SYNC_FLUSH_BYTES + ZLIB_FINAL_BLOCK_BYTES + ZLIB_ADLER32_BYTES;

/// Measured boot-time codec speed and compression ratio on a deterministic VCS-like corpus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EngineCalibration {
  /// Single-core nanoseconds spent compressing [`Self::in_bytes`].
  pub encode_ns: u64,
  /// Uncompressed input bytes calibrated.
  pub in_bytes: u64,
  /// Compressed wire bytes produced.
  pub out_bytes: u64,
}

/// Builds a deterministic structured VCS-like [`CALIBRATION_SAMPLE_BYTES`] buffer (mixing source
/// diff lines and manifest entries with realistic ~0.31 Mercurial changegroup compressibility)
/// for one-time boot codec calibration (R3, R8).
fn build_calibration_corpus() -> Vec<u8> {
  /// Format: varied repository source, diff, and manifest lines matching Mercurial changegroup mix.
  const LINES: [&[u8]; 8] = [
    b"def read_delta_chunk(revlog, rev, cache):\n",
    b"    offset = revlog.start(rev)\n",
    b"    length = revlog.length(rev)\n",
    b"    return decompress_chunk(revlog.data[offset:offset + length], cache)\n",
    b"@@ -142,7 +142,11 @@ impl Walk {\n",
    b"+  let chunk = decode_stored_chunk(&mut self.decoder, raw, room)?;\n",
    b"mercurial/revlog.py\x00",
    b"crates/hg/src/serve/getbundle.rs\x00",
  ];
  /// Format: index of the first manifest line in `LINES` that takes a 40-hex node suffix.
  const FIRST_MANIFEST_LINE: usize = 6;
  /// Format: 16 lowercase hexadecimal digits for deterministic 40-hex node generation.
  const HEX: &[u8; 16] = b"0123456789abcdef";
  /// Format: SplitMix64 golden-ratio Weyl increment for deterministic non-degenerate variation.
  const MIX_STEP: u64 = 0x9E37_79B9_7F4A_7C15;
  /// Format: SplitMix64 first avalanche multiplier.
  const MIX_MUL: u64 = 0xBF58_476D_1CE4_E5B9;
  /// Format: SplitMix64 right-shift width for mixing high bits into low nibbles.
  const MIX_SHIFT: u32 = 30;
  /// Format: length of a Mercurial SHA-1 hex node string (40 ASCII hex characters).
  const HEX_NODE_LEN: usize = 40;
  /// Format: bits per hexadecimal nibble.
  const NIBBLE_BITS: u32 = 4;
  /// Format: hexadecimal nibbles extracted per 64-bit mixed word.
  const NIBBLES_PER_WORD: usize = 16;
  /// Format: nibble mask for hex digit indexing.
  const NIBBLE: u64 = 0x0F;
  /// Format: number of hex variation digits appended to source lines to avoid trivial RLE collapse.
  const SOURCE_VARIATION_HEX: usize = 4;
  let mut buf = Vec::with_capacity(CALIBRATION_SAMPLE_BYTES);
  let mut state = MIX_STEP;
  let mut line_no = 0_usize;
  while buf.len() < CALIBRATION_SAMPLE_BYTES {
    let slot = line_no.checked_rem(LINES.len()).unwrap_or(0);
    if let Some(line) = LINES.get(slot) {
      buf.extend_from_slice(line);
    }
    let hex_len = if slot >= FIRST_MANIFEST_LINE {
      HEX_NODE_LEN
    } else {
      SOURCE_VARIATION_HEX
    };
    let mut mixed = 0_u64;
    for digit_idx in 0..hex_len {
      if digit_idx % NIBBLES_PER_WORD == 0 {
        state = state.wrapping_add(MIX_STEP);
        mixed = (state ^ (state >> MIX_SHIFT)).wrapping_mul(MIX_MUL);
      }
      if let Some(&digit) = HEX.get(usize::try_from(mixed & NIBBLE).unwrap_or(0)) {
        buf.push(digit);
      }
      mixed >>= NIBBLE_BITS;
    }
    buf.push(LINE_END);
    if buf.len() > CALIBRATION_SAMPLE_BYTES {
      buf.truncate(CALIBRATION_SAMPLE_BYTES);
    }
    line_no = line_no.saturating_add(1);
  }
  buf
}

/// Builds the deterministic structured VCS-like [`CALIBRATION_SAMPLE_BYTES`] buffer once so
/// daemon boot calibration reuses it across all calibrated engines and staging-copy probes (R3).
pub fn calibration_corpus() -> Vec<u8> {
  build_calibration_corpus()
}

/// Measures single-core compression throughput and ratio for `engine` at `level` on a pre-built
/// `corpus` using `now_ns` without retaining `KEPT_ZLIB_COMPRESS` TLS state (R3 boot calibration).
pub fn calibrate_engine_with_corpus(
  engine: Engine,
  level: i32,
  corpus: &[u8],
  now_ns: fn() -> u64,
) -> Option<EngineCalibration> {
  let in_bytes = to_u64(corpus.len());
  if engine == Engine::Uncompressed {
    return Some(EngineCalibration {
      encode_ns: 0,
      in_bytes,
      out_bytes: in_bytes,
    });
  }
  let mut out = Vec::with_capacity(usize::try_from(compression::bound(engine, in_bytes)).ok()?);
  // One warm pass initializes codec tables; the timed pass measures steady-state encode speed.
  compression::compress_uncached(engine, level, corpus, &mut out).ok()?;
  out.clear();
  let started = now_ns();
  compression::compress_uncached(engine, level, corpus, &mut out).ok()?;
  let elapsed = now_ns().saturating_sub(started).max(1);
  Some(EngineCalibration {
    encode_ns: elapsed,
    in_bytes,
    out_bytes: to_u64(out.len()),
  })
}

/// Measures single-core compression throughput and ratio for `engine` at `level` on a deterministic
/// [`CALIBRATION_SAMPLE_BYTES`] corpus using `now_ns` (R3 boot calibration; `< 0.2 ms`).
pub fn calibrate_engine(
  engine: Engine,
  level: i32,
  now_ns: fn() -> u64,
) -> Option<EngineCalibration> {
  let corpus = build_calibration_corpus();
  calibrate_engine_with_corpus(engine, level, &corpus, now_ns)
}

/// Encodes the 2-byte RFC 1950 zlib stream header for DEFLATE compression `level` (`0..=9`).
pub fn zlib_stream_header(level: i32) -> Result<[u8; 2], compression::EncodeRefusal> {
  /// Format: RFC 1950 §2.2 `FLEVEL = 1` upper DEFLATE level (`levels 2..=5`).
  const ZLIB_FAST_LEVEL_MAX: i32 = 5;
  /// Format: RFC 1950 §2.2 `FLEVEL = 2` default DEFLATE level (`level 6`).
  const ZLIB_DEFAULT_LEVEL: i32 = 6;
  /// Format: RFC 1950 §2.2 `FLEVEL = 3` slow/maximum DEFLATE level code.
  const ZLIB_FLEVEL_MAX: u8 = 3;
  if !Engine::Zlib.levels().contains(&level) {
    return Err(compression::EncodeRefusal::Level {
      engine: Engine::Zlib,
      level,
    });
  }
  let flevel: u8 = if level <= 1 {
    0
  } else if level <= ZLIB_FAST_LEVEL_MAX {
    1
  } else if level == ZLIB_DEFAULT_LEVEL {
    2
  } else {
    ZLIB_FLEVEL_MAX
  };
  let base = u16::from(ZLIB_CMF_DEFLATE_32K) << 8 | u16::from(flevel << ZLIB_FLEVEL_SHIFT);
  let rem = base % ZLIB_FCHECK_MOD;
  let fcheck = if rem == 0 {
    0
  } else {
    u8::try_from(ZLIB_FCHECK_MOD.saturating_sub(rem)).unwrap_or(0)
  };
  Ok([ZLIB_CMF_DEFLATE_32K, (flevel << ZLIB_FLEVEL_SHIFT) | fcheck])
}

/// Upper bound on bytes emitted by [`compress_zlib_sync_slice`] for `plain_len` plain bytes.
pub fn parallel_zlib_bound(plain_len: u64) -> u64 {
  compression::bound(Engine::Zlib, plain_len).saturating_add(ZLIB_SYNC_EXTRA_BYTES)
}

/// Computes the RFC 1950 §9 Adler-32 checksum of `data` (zero `unsafe`).
pub fn adler32(data: &[u8]) -> u32 {
  let mut s1: u32 = 1;
  let mut s2: u32 = 0;
  for chunk in data.chunks(ADLER32_NMAX) {
    for &byte in chunk {
      s1 = s1.wrapping_add(u32::from(byte));
      s2 = s2.wrapping_add(s1);
    }
    s1 %= ADLER32_MOD;
    s2 %= ADLER32_MOD;
  }
  (s2 << 16) | s1
}

/// Combines Adler-32 checksums of two adjacent byte sequences `(adler1, adler2)` where the second
/// sequence has length `len2` bytes (RFC 1950 §9 modular combine, O(1)).
pub fn adler32_combine(adler1: u32, adler2: u32, len2: usize) -> u32 {
  /// Format: low 16-bit mask isolating Adler-32 `s1`.
  const LOW16: u32 = 0xFFFF;
  let mod_usize = usize::try_from(ADLER32_MOD).unwrap_or(1);
  let mod_u64 = u64::from(ADLER32_MOD);
  let rem = u32::try_from(len2.checked_rem(mod_usize).unwrap_or(0)).unwrap_or(0);
  let mut sum1 = adler1 & LOW16;
  let mut sum2 = u64::from(rem)
    .saturating_mul(u64::from(sum1))
    .checked_rem(mod_u64)
    .unwrap_or(0);
  sum1 = sum1
    .wrapping_add(adler2 & LOW16)
    .wrapping_add(ADLER32_MOD.saturating_sub(1));
  let high1 = (adler1 >> 16) & LOW16;
  let high2 = (adler2 >> 16) & LOW16;
  sum2 = sum2
    .wrapping_add(u64::from(high1))
    .wrapping_add(u64::from(high2))
    .wrapping_add(u64::from(ADLER32_MOD.saturating_sub(rem)));
  while sum1 >= ADLER32_MOD {
    sum1 = sum1.saturating_sub(ADLER32_MOD);
  }
  while sum2 >= mod_u64 {
    sum2 = sum2.saturating_sub(mod_u64);
  }
  let s2 = u32::try_from(sum2).unwrap_or(0);
  (s2 << 16) | sum1
}

/// Reusable per-worker raw-DEFLATE state (`Send + Default`) for parallel single-stream RFC 1950
/// zlib compression across `BulkPool` helpers.
#[derive(Default)]
pub struct ZlibSliceCompressor {
  encoder: Option<(i32, flate2::Compress)>,
}

impl ZlibSliceCompressor {
  /// Borrows or creates a reset raw-DEFLATE (`zlib_header = false`) compressor at `level`.
  fn acquire(&mut self, level: i32) -> Result<&mut flate2::Compress, compression::EncodeRefusal> {
    if !Engine::Zlib.levels().contains(&level) {
      return Err(compression::EncodeRefusal::Level {
        engine: Engine::Zlib,
        level,
      });
    }
    let level_u32 = u32::try_from(level).map_err(|_| compression::EncodeRefusal::Level {
      engine: Engine::Zlib,
      level,
    })?;
    let reuse = self.encoder.as_ref().is_some_and(|(cur, _)| *cur == level);
    if !reuse {
      self.encoder = Some((
        level,
        flate2::Compress::new(flate2::Compression::new(level_u32), false),
      ));
    }
    let (_, enc) = self
      .encoder
      .as_mut()
      .ok_or(compression::EncodeRefusal::Engine {
        engine: Engine::Zlib,
        reason: "zlib slice compressor missing",
      })?;
    enc.reset();
    Ok(enc)
  }
}

/// Grows `out` fallibly when full so `flate2::Compress::compress_vec` always receives `avail_out > 0`.
fn reserve_sync_output(out: &mut Vec<u8>) -> Result<(), compression::EncodeRefusal> {
  if out.len() < out.capacity() {
    return Ok(());
  }
  out
    .try_reserve(1)
    .map_err(|_| compression::EncodeRefusal::OutOfMemory {
      engine: Engine::Zlib,
      asked: to_u64(out.capacity()),
    })
}

/// Feeds all of `plain` into `enc` with `FlushCompress::None` before the deterministic sync drain.
fn feed_zlib_sync_input(
  enc: &mut flate2::Compress,
  plain: &[u8],
  out: &mut Vec<u8>,
) -> Result<(), compression::EncodeRefusal> {
  let mut read = 0_usize;
  while read < plain.len() {
    reserve_sync_output(out)?;
    let rest = plain.get(read..).unwrap_or_default();
    let before_in = enc.total_in();
    let before_out = out.len();
    let _status = enc
      .compress_vec(rest, out, flate2::FlushCompress::None)
      .map_err(|_| compression::EncodeRefusal::Engine {
        engine: Engine::Zlib,
        reason: "raw deflate sync slice refused",
      })?;
    let step = usize::try_from(enc.total_in().saturating_sub(before_in)).unwrap_or(0);
    read = read.saturating_add(step);
    if step == 0 && out.len() == before_out && out.len() < out.capacity() {
      return Err(compression::EncodeRefusal::Engine {
        engine: Engine::Zlib,
        reason: "raw deflate sync slice made no progress",
      });
    }
  }
  Ok(())
}

/// Drains `enc` deterministically with `FlushCompress::Sync` on empty input until `avail_out > 0`
/// remains after `compress_vec` returns `Status::Ok` (RFC 1951 byte-aligned sync boundary without
/// matching payload bytes against a suffix heuristic).
fn drain_zlib_sync(
  enc: &mut flate2::Compress,
  out: &mut Vec<u8>,
) -> Result<(), compression::EncodeRefusal> {
  loop {
    reserve_sync_output(out)?;
    let status = enc
      .compress_vec(&[], out, flate2::FlushCompress::Sync)
      .map_err(|_| compression::EncodeRefusal::Engine {
        engine: Engine::Zlib,
        reason: "raw deflate sync drain refused",
      })?;
    if out.len() < out.capacity() {
      if matches!(status, flate2::Status::Ok | flate2::Status::BufError) {
        return Ok(());
      }
      return Err(compression::EncodeRefusal::Engine {
        engine: Engine::Zlib,
        reason: "raw deflate sync drain ended stream unexpectedly",
      });
    }
  }
}

/// Compresses `plain` as one independent byte-aligned raw RFC 1951 DEFLATE slice (`FlushCompress::Sync`,
/// ending with `00 00 FF FF`, `BFINAL = 0`) and computes `adler32(plain)` in the same worker turn.
/// Concatenating slices between [`zlib_stream_header`] and [`ZLIB_FINAL_BLOCK`] + combined Adler-32
/// produces a single valid RFC 1950 zlib stream decoded natively by stock Mercurial `0.1` and `0.2`.
pub fn compress_zlib_sync_slice(
  scratch: &mut ZlibSliceCompressor,
  level: i32,
  plain: &[u8],
) -> Result<(Vec<u8>, u32), compression::EncodeRefusal> {
  if plain.is_empty() {
    return Ok((Vec::new(), 1));
  }
  let enc = scratch.acquire(level)?;
  let cap = usize::try_from(parallel_zlib_bound(to_u64(plain.len()))).unwrap_or(usize::MAX);
  let mut out = Vec::new();
  out
    .try_reserve(cap)
    .map_err(|_| compression::EncodeRefusal::OutOfMemory {
      engine: Engine::Zlib,
      asked: to_u64(cap),
    })?;
  feed_zlib_sync_input(enc, plain, &mut out)?;
  drain_zlib_sync(enc, &mut out)?;
  Ok((out, adler32(plain)))
}

/// What a command asks of its caller's principal, as 7.2's table states it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Permission {
  /// A read: every command but the two that push.
  Pull,
  /// A push: `pushkey` and `unbundle`.
  Push,
}

/// The permission `command` needs, `None` for a name 7.2's table lacks: a request naming such a command, or none, is
/// no wire request, and 7.2 hands it to hgweb.
pub fn permission(command: &[u8]) -> Option<Permission> {
  spec_of(command).map(|_| {
    if PUSH_COMMANDS.contains(&command) {
      Permission::Push
    } else {
      Permission::Pull
    }
  })
}

/// The command a request's query names, decoded: its last `cmd` field, as hgweb reads it; `None` where it names none.
/// The query's decoded fields are charged to `admission`, and freed.
pub fn command(query: &[u8], admission: &mut Admission) -> Result<Option<Vec<u8>>, http::Refusal> {
  let mut buffer = Vec::new();
  let request = Request {
    query,
    headers: &[],
    body: &[],
  };
  let fields = http::fields(&request, admission, &mut buffer)?;
  Ok(fields.command().map(<[u8]>::to_vec))
}

/// A stream answer's media type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Media {
  /// `application/mercurial-0.1`: zlib, the one engine every client inflates.
  V1,
  /// `application/mercurial-0.2`: the engine its header names.
  V2,
}

/// A stream answer's compression: its engine and the level it compresses at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Compression {
  /// The engine.
  pub engine: Engine,
  /// The level, within the engine's [`Engine::levels`].
  pub level: i32,
}

/// What chooses a stream answer's compression (§4.17.3 "Learned tunables", the response compression's row).
pub trait Compressor {
  /// The compression for a stream of `length` bytes answered in `media`, its engine one of `engines` (the client's
  /// order: those it names that this crate writes, or zlib alone for `application/mercurial-0.1`).
  fn choose(&mut self, media: Media, engines: &[Engine], length: u64) -> Compression;
}

/// An HTTP answer: its media type and body, and the refusal an error or an abort reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Answered {
  /// The media type: the reply's `Content-Type`.
  pub media_type: &'static [u8],
  /// The body.
  pub body: Vec<u8>,
  /// Why the request was refused, where the answer is an error or an abort.
  pub refused: Option<Refused>,
}

/// Answers `request` from `store` (the module doc): `capabilities` advertising `header_line` as `httpheader`, a stream
/// compressed as `compressor` chooses, everything held charged to `admission`.
pub fn answer(
  store: &impl Store,
  request: &Request<'_>,
  header_line: u64,
  compressor: &mut impl Compressor,
  admission: &mut Admission,
) -> Answered {
  match begin(store, request, header_line, compressor, admission) {
    Begun::Answered(answered) => answered,
    Begun::Streamed(mut streamed) => {
      let mut body = Vec::new();
      loop {
        match streamed.step(store, admission, &mut body) {
          // A step that asks the changeset store between steps cannot be answered whole (`Store::stored_now`).
          Ok(true) if crate::render::StoreWants::wants(&*streamed).is_some() => {
            return error(Refused::Serve(super::Refusal::Store {
              what: "a file revision read from the changeset store between steps",
            }));
          }
          Ok(true) => {}
          Ok(false) => {
            return Answered {
              media_type: streamed.media_type(),
              body,
              refused: None,
            };
          }
          Err(refused) => return error(refused),
        }
      }
    }
  }
}

/// What [`begin`] began: an answer made whole, or a `getbundle`'s, made a slice at a time.
pub enum Begun {
  /// An answer made whole.
  Answered(Answered),
  /// A `getbundle`'s answer, streamed.
  Streamed(Box<Streamed>),
}

/// A `getbundle`'s answer over HTTP made a slice at a time (A-745; §4.17.1 "A fetch's answer"): its media type known
/// when it begins, its body made by [`Streamed::step`], each step lent the served view anew and a room of its own, the
/// stream compressed as it is made ([`compression::StreamCompressor`]).
pub struct Streamed {
  /// The media type.
  media_type: &'static [u8],
  /// The body's `0.2` header, until the first step writes it.
  head: Option<Vec<u8>>,
  /// The stream's compressor, initialized lazily on the first [`Streamed::step`] call so external
  /// parallel drivers (`ParallelZlibStream` via [`Streamed::step_plain`]) never allocate an unused
  /// ~256 KiB inline `StreamCompressor::Zlib`.
  compressor: Option<compression::StreamCompressor>,
  /// Its engine, whose bound is charged before each slice is compressed.
  engine: Engine,
  /// Compression level selected for [`Self::engine`].
  level: i32,
  /// Pure compressor CPU nanoseconds accumulated since the last [`Streamed::take_compress_ns`].
  compress_ns: u64,
  /// Cumulative uncompressed bytes fed into the compressor so the caller's learned estimator can
  /// measure both compression ratio and throughput (bytes/ns).
  plain_bytes: u64,
  /// A slice made and not yet compressed, its bound refused: compressed first by the next step, within its room.
  pending: Option<(Vec<u8>, bool)>,
  /// Reusable buffer for uncompressed answer slices so `Streamed::step` does not allocate per turn.
  scratch: Vec<u8>,
  /// Mathematically exact HTTP response body byte length when known before the first byte
  /// (uncompressed `stream_out` or `stream2` over a sized repository), enabling exact
  /// `Content-Length` without chunked encoding (LR-3).
  exact_wire_len: Option<u64>,
  /// The answer.
  answering: session::Producing,
}

std::thread_local! {
  /// Non-vacuity counter: uncompressed [`Streamed::step`] calls written directly into `out`
  /// without an intermediate `self.scratch` copy or double room charge.
  static UNCOMPRESSED_DIRECT_WRITES: core::cell::Cell<u64> = const { core::cell::Cell::new(0) };
}

/// Non-vacuity counter: total `Engine::Uncompressed` direct writes executed by [`Streamed::step`]
/// on this thread.
pub fn uncompressed_direct_writes() -> u64 {
  UNCOMPRESSED_DIRECT_WRITES.with(core::cell::Cell::get)
}

impl crate::render::StoreWants for Streamed {
  fn wants(&self) -> Option<&crate::render::Want> {
    self.answering.wants()
  }

  fn give_rows(&mut self, rows: Vec<Vec<Option<crate::render::StoredRevision>>>) {
    self.answering.give_rows(rows);
  }

  fn give_chunks(&mut self, chunks: Vec<Vec<u8>>) {
    self.answering.give_chunks(chunks);
  }

  fn give_chunks_flat(&mut self, chunks: crate::render::FlatChunks) {
    self.answering.give_chunks_flat(chunks);
  }

  fn give_texts(&mut self, texts: Vec<Vec<u8>>) {
    self.answering.give_texts(texts);
  }

  fn texts_past(&mut self) {
    self.answering.texts_past();
  }

  fn reads_tags(&self) -> bool {
    self.answering.reads_tags()
  }

  fn reads_logs(&self) -> bool {
    self.answering.reads_logs()
  }
}

impl Streamed {
  /// Its stream clone's steps and reads by stage since the last take ([`session::Producing::take_stream_tally`]).
  pub fn take_stream_tally(&mut self) -> Option<crate::render::StageTally> {
    self.answering.take_stream_tally()
  }

  /// Peeks the next contiguous batch of stored chunk places needed after the currently buffered
  /// chunk batch is consumed, bounded to `room` bytes (and `u32::MAX`), without mutating state.
  pub fn peek_next_chunks(&self, room: u64) -> Option<Vec<crate::render::StoredPlace>> {
    self.answering.peek_next_chunks(room)
  }

  /// Configures cooperative gathering continuation and pipelined chunk-batch sizing for live
  /// async shard turns ([`crate::render::Streaming::set_stream_pacing`]).
  pub fn set_stream_pacing(
    &mut self,
    cooperative_yield: Option<(fn() -> bool, u64)>,
    chunk_batch_cap: Option<u64>,
  ) {
    self
      .answering
      .set_stream_pacing(cooperative_yield, chunk_batch_cap);
  }

  /// Mathematically exact HTTP response body byte length when known upfront for an uncompressed
  /// stream (`stream_out` or `stream2` over a sized repository), or `None` when compressed or
  /// dynamic so `Content-Length` can never mismatch emitted bytes (LR-3).
  pub fn exact_wire_len(&self) -> Option<u64> {
    if self.engine != Engine::Uncompressed {
      return None;
    }
    self.exact_wire_len
  }

  /// Estimated total HTTP response body bytes once a stream clone's count stage completes
  /// (`Counted::Served`), including any `application/mercurial-0.2` engine header
  /// (`1 + engine.wire_name().len()`) and outer compression bound, used to pre-size
  /// `BulkRecorder` cleanly within shard admission ceilings.
  pub fn stream_byte_hint(&self) -> Option<u64> {
    let payload = self.answering.stream_byte_hint()?;
    let v2_head = if self.media_type == MEDIA_TYPE_V2 {
      V2_LENGTH_BYTE.saturating_add(to_u64(self.engine.wire_name().len()))
    } else {
      0
    };
    Some(v2_head.saturating_add(compression::bound(self.engine, payload)))
  }

  /// Whether this streamed answer emits a changegroup (`getbundle` with `cg=1`).
  pub fn is_changegroup(&self) -> bool {
    self.answering.is_changegroup()
  }

  /// Extracts one ready stored chunk batch from a changegroup walk (`W12-A2b` `BulkPool` seam).
  pub fn take_decode_batch(
    &mut self,
    budget: super::getbundle::DecodeBudget,
    step_copy: crate::render::StepCopy,
  ) -> Option<super::getbundle::PendingDecodeBatch> {
    self.answering.take_decode_batch(budget, step_copy)
  }

  /// Installs a [`super::getbundle::DecodedChunkBatch`] produced on the `decode_chunks_batch` seam.
  pub fn give_decoded_batch(&mut self, batch: super::getbundle::DecodedChunkBatch) {
    self.answering.give_decoded_batch(batch);
  }

  /// The answer's media type: the reply's `Content-Type`.
  pub fn media_type(&self) -> &'static [u8] {
    self.media_type
  }

  /// The compression engine chosen for this streamed answer.
  pub fn engine(&self) -> Engine {
    self.engine
  }

  /// The compression level chosen for this streamed answer.
  pub fn compression_level(&self) -> i32 {
    self.level
  }

  /// Takes and zeroes the pure compressor CPU nanoseconds accumulated since the last call.
  pub fn take_compress_ns(&mut self) -> u64 {
    core::mem::take(&mut self.compress_ns)
  }

  /// Takes the `application/mercurial-0.2` wire header (if not yet emitted) so external parallel
  /// compression drivers can emit it uncompressed before compressed stream bytes.
  pub fn take_wire_head(&mut self) -> Option<Vec<u8>> {
    self.head.take()
  }

  /// Advances the underlying bundle/revlog producer by one step directly into `out` as plain
  /// uncompressed bytes (used when the caller runs parallel `BulkPool` RFC 1950 compression).
  pub fn step_plain(
    &mut self,
    store: &impl Store,
    room: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<bool, Refused> {
    let before = out.len();
    let more = self
      .answering
      .step(store, room, out)
      .map_err(Refused::Serve)?;
    let written = to_u64(out.len().saturating_sub(before));
    self.plain_bytes = self.plain_bytes.saturating_add(written);
    Ok(more)
  }

  /// Cumulative uncompressed bytes handed to the compressor across all steps so far.
  pub fn plain_bytes(&self) -> u64 {
    self.plain_bytes
  }

  /// Appends the body's next slice to `out`, what it makes charged to `room`: whether more follow. Refused, the body
  /// cannot be finished, and its owner ends the reply unfinished.
  pub fn step(
    &mut self,
    store: &impl Store,
    room: &mut Admission,
    out: &mut Vec<u8>,
  ) -> Result<bool, Refused> {
    if let Some(head) = self.head.take() {
      out.extend_from_slice(&head);
    }
    if self.engine == Engine::Uncompressed && self.pending.is_none() {
      let before_out = out.len();
      let more = self
        .answering
        .step(store, room, out)
        .map_err(Refused::Serve)?;
      let written = to_u64(out.len().saturating_sub(before_out));
      self.plain_bytes = self.plain_bytes.saturating_add(written);
      if written > 0 {
        UNCOMPRESSED_DIRECT_WRITES.with(|count| count.set(count.get().saturating_add(1)));
      }
      return Ok(more);
    }
    let (mut plain, more) = match self.pending.take() {
      Some(pending) => pending,
      None => {
        let mut plain = core::mem::take(&mut self.scratch);
        plain.clear();
        let stepped = self
          .answering
          .step(store, room, &mut plain)
          .map_err(Refused::Serve);
        let more = match stepped {
          Ok(more) => more,
          Err(err) => {
            self.scratch = plain;
            return Err(err);
          }
        };
        (plain, more)
      }
    };
    if let Err(past) = room.charge(compression::bound(self.engine, to_u64(plain.len()))) {
      self.pending = Some((plain, more));
      return Err(Refused::from(past));
    }
    self.plain_bytes = self.plain_bytes.saturating_add(to_u64(plain.len()));
    let comp_start = crate::revlog_chunk::now_ns();
    let compressor = match &mut self.compressor {
      Some(compressor) => compressor,
      None => {
        let created = compression::StreamCompressor::new(self.engine, self.level)
          .map_err(Refused::Compression)?;
        self.compressor.insert(created)
      }
    };
    let put = compressor.put(&plain, out).map_err(Refused::Compression);
    plain.clear();
    self.scratch = plain;
    put?;
    if !more {
      compressor.finish(out).map_err(Refused::Compression)?;
    }
    self.compress_ns = self
      .compress_ns
      .saturating_add(crate::revlog_chunk::now_ns().saturating_sub(comp_start));
    Ok(more)
  }
}

/// Answers `request` from `store` as [`answer`] does, but a `getbundle` whose answer begins is handed back to be made a
/// slice at a time ([`Streamed`], A-745); everything held charged to `admission`.
pub fn begin(
  store: &impl Store,
  request: &Request<'_>,
  header_line: u64,
  compressor: &mut impl Compressor,
  admission: &mut Admission,
) -> Begun {
  let mut buffer = Vec::new();
  let fields = match http::fields(request, admission, &mut buffer) {
    Ok(fields) => fields,
    Err(refusal) => return Begun::Answered(error(Refused::Http(refusal))),
  };
  let named = fields
    .command()
    .and_then(|command| spec_of(command).map(|spec| (command, spec)));
  let Some((command, spec)) = named else {
    return Begun::Answered(not_available());
  };
  let arguments = match fields.arguments(spec, admission) {
    Ok(arguments) => arguments,
    Err(refusal) => return Begun::Answered(error(Refused::Http(refusal))),
  };
  let transport = Transport::Http { header_line };
  if command == b"stream_out"
    && let Some((index, _)) = store.revlogs()
  {
    // 7.2's `streamreslegacy`: the revlogs as they are, in `application/mercurial-0.1`, never compressed.
    return Begun::Streamed(Box::new(Streamed {
      media_type: MEDIA_TYPE_V1,
      head: None,
      compressor: None,
      engine: Engine::Uncompressed,
      level: 0,
      compress_ns: 0,
      exact_wire_len: crate::render::exact_v1_wire_len(index),
      plain_bytes: 0,
      pending: None,
      scratch: Vec::new(),
      answering: session::Producing::Revlogs(Box::default()),
    }));
  }
  if command == b"lookup"
    && let Some(key) = arguments.get(spec, b"key")
  {
    // A name that reaches the tags reads the heads' `.hgtags` from the changeset store first (A-767 C1, main's ruling
    // (A)), between steps; its answer is 7.2's string answer, `application/mercurial-0.1` uncompressed.
    match session::lookup_begun(store, key, transport, admission) {
      Ok(Some(looking)) => {
        return Begun::Streamed(Box::new(Streamed {
          media_type: MEDIA_TYPE_V1,
          head: None,
          compressor: None,
          engine: Engine::Uncompressed,
          level: 0,
          compress_ns: 0,
          exact_wire_len: None,
          plain_bytes: 0,
          pending: None,
          scratch: Vec::new(),
          answering: looking,
        }));
      }
      Ok(None) => {}
      Err(refusal) => return Begun::Answered(error(Refused::Serve(refusal))),
    }
  }
  if command == b"getbundle" {
    let asked = session::getbundle_asked(&arguments);
    let (answered, refused) = match Answering::begin(store, &asked, admission) {
      Ok(answering) => {
        let prefer_uncompressed = answering.is_stream2();
        let answering = session::Producing::Bundle(Box::new(answering));
        return match streaming(
          answering,
          prefer_uncompressed,
          request,
          compressor,
          admission,
        ) {
          Ok(streamed) => Begun::Streamed(Box::new(streamed)),
          Err(refused) => Begun::Answered(error(refused)),
        };
      }
      Err(refusal) => session::getbundle_refused(refusal, transport),
    };
    return Begun::Answered(answered_of(
      (answered, refused),
      request,
      compressor,
      admission,
    ));
  }
  let answered = dispatch(store, transport, command, spec, &arguments, admission);
  Begun::Answered(answered_of(answered, request, compressor, admission))
}

/// A `getbundle`'s answer begun: its media and compression chosen as [`streamed`] chooses them for a stream whose
/// length is not known (or uncompressed when `prefer_uncompressed` holds, e.g. `STREAM2` stream clones whose
/// revlog payloads are sent raw as in Mercurial 7.2), and its `0.2` header made.
fn streaming(
  mut answering: session::Producing,
  prefer_uncompressed: bool,
  request: &Request<'_>,
  compressor: &mut impl Compressor,
  admission: &mut Admission,
) -> Result<Streamed, Refused> {
  let caps = http::protocol_caps(request, admission)?;
  let unknown = u64::MAX;
  let (media, choice) = if caps.has(READS_V2) {
    let engines = readable(&caps, admission)?;
    if engines.is_empty() {
      let choice = if prefer_uncompressed {
        Compression {
          engine: Engine::Zlib,
          level: 0,
        }
      } else {
        compressor.choose(Media::V1, &[Engine::Zlib], unknown)
      };
      (Media::V1, choice)
    } else if prefer_uncompressed && engines.contains(&Engine::Uncompressed) {
      (
        Media::V2,
        Compression {
          engine: Engine::Uncompressed,
          level: 0,
        },
      )
    } else {
      let choice = compressor.choose(Media::V2, &engines, unknown);
      if !engines.contains(&choice.engine) {
        return Err(Refused::EngineNotRead {
          engine: choice.engine,
        });
      }
      (Media::V2, choice)
    }
  } else {
    let choice = if prefer_uncompressed {
      Compression {
        engine: Engine::Zlib,
        level: 0,
      }
    } else {
      compressor.choose(Media::V1, &[Engine::Zlib], unknown)
    };
    (Media::V1, choice)
  };
  if media == Media::V1 && choice.engine != Engine::Zlib {
    return Err(Refused::EngineNotRead {
      engine: choice.engine,
    });
  }
  let mut head = Vec::new();
  let media_type = match media {
    Media::V1 => MEDIA_TYPE_V1,
    Media::V2 => {
      http::encode_v2_header(choice.engine.wire_name(), &mut head).map_err(|_| {
        Refused::EngineNotRead {
          engine: choice.engine,
        }
      })?;
      MEDIA_TYPE_V2
    }
  };
  if !choice.engine.levels().contains(&choice.level) {
    return Err(Refused::Compression(compression::EncodeRefusal::Level {
      engine: choice.engine,
      level: choice.level,
    }));
  }
  if let session::Producing::Bundle(bundle) = &mut answering {
    bundle.set_compression_engine(choice.engine);
  }
  let exact_wire_len = if choice.engine == Engine::Uncompressed {
    answering
      .exact_wire_len()
      .and_then(|len| u64::try_from(head.len()).ok()?.checked_add(len))
  } else {
    None
  };
  Ok(Streamed {
    media_type,
    head: Some(head),
    compressor: None,
    engine: choice.engine,
    level: choice.level,
    compress_ns: 0,
    exact_wire_len,
    plain_bytes: 0,
    pending: None,
    scratch: Vec::new(),
    answering,
  })
}

/// A session's answer and its refusal as an HTTP answer: a stream compressed as `compressor` chooses.
fn answered_of(
  (answered, refused): (Answer, Option<Refused>),
  request: &Request<'_>,
  compressor: &mut impl Compressor,
  admission: &mut Admission,
) -> Answered {
  match answered {
    Answer::Bytes(body) => Answered {
      media_type: MEDIA_TYPE_V1,
      body,
      refused,
    },
    Answer::Legacy(body) => Answered {
      media_type: MEDIA_TYPE_V1,
      body,
      refused,
    },
    Answer::OutOfBand(words) => Answered {
      media_type: MEDIA_TYPE_ERROR,
      body: ended(words),
      refused,
    },
    Answer::Stream {
      stream,
      prefer_uncompressed,
    } => match streamed(&stream, prefer_uncompressed, request, compressor, admission) {
      Ok((media_type, body)) => Answered {
        media_type,
        body,
        refused,
      },
      Err(refused) => error(refused),
    },
  }
}

/// What an HTTP `unbundle` brings (the module doc's push): its `heads` argument, read by `unbundle`'s spec from the query
/// and the `X-HgArg` headers or the body's front, and its bundle, the body after any arguments there; or, out of band,
/// the answer to arguments that cannot be read. Everything read is charged to `admission`.
pub fn unbundle_request<'r>(
  request: &Request<'r>,
  admission: &mut Admission,
) -> Result<(HeadsArgument, &'r [u8]), Answered> {
  let mut buffer = Vec::new();
  let fields = http::fields(request, admission, &mut buffer)
    .map_err(|refusal| error(Refused::Http(refusal)))?;
  let spec = spec_of(UNBUNDLE).ok_or_else(not_available)?;
  let arguments = fields
    .arguments(spec, admission)
    .map_err(|refusal| error(Refused::Http(refusal)))?;
  let value = arguments
    .get(spec, HEADS)
    .ok_or_else(|| error(Refused::MissingArgument { name: HEADS }))?;
  let heads = check::heads_argument(value, admission).map_err(|refusal| {
    error(match refusal {
      HeadsArgumentRefusal::NotHex { at } => Refused::Serve(Refusal::NodeList { at }),
      HeadsArgumentRefusal::PastAdmission(past) => Refused::from(past),
    })
  })?;
  let bundle = http::payload(request).map_err(|refusal| error(Refused::Http(refusal)))?;
  Ok((heads, bundle))
}

/// What an HTTP `pushkey` brings (the module doc's `pushkey`): the push it is landed as, its arguments read by the
/// command's spec as `unbundle`'s are; or the answer made at once, to arguments that cannot be read or to a namespace
/// no key is moved in. Everything read and written is charged to `admission`.
pub fn pushkey_request(
  request: &Request<'_>,
  admission: &mut Admission,
) -> Result<Vec<u8>, Answered> {
  let mut buffer = Vec::new();
  let fields = http::fields(request, admission, &mut buffer)
    .map_err(|refusal| error(Refused::Http(refusal)))?;
  let spec = spec_of(keys::COMMAND).ok_or_else(not_available)?;
  let arguments = fields
    .arguments(spec, admission)
    .map_err(|refusal| error(Refused::Http(refusal)))?;
  let asked = keys::request(&arguments, spec).map_err(error)?;
  let refusal = match keys::bundle(&asked, admission) {
    Ok(bundle) => return Ok(bundle),
    Err(refusal) => refusal,
  };
  Err(match keys::refused(refusal, &asked, admission) {
    Ok(body) => Answered {
      media_type: MEDIA_TYPE_V1,
      body,
      refused: Some(Refused::Pushkey(refusal)),
    },
    Err(past) => error(Refused::from(past)),
  })
}

/// The answer to a `pushkey` over HTTP that the push driver came to `outcome` on (the module doc's `pushkey`): the
/// command's string in `application/mercurial-0.1`, charged to `admission` first.
pub fn pushkeyed(outcome: &Outcome, admission: &mut Admission) -> Answered {
  match keys::answer(outcome, admission) {
    Ok(body) => Answered {
      media_type: MEDIA_TYPE_V1,
      body,
      refused: None,
    },
    Err(past) => error(Refused::from(past)),
  }
}

/// What an HTTP `batch` brings (the module doc's `pushkey`): its calls, read by `batch`'s spec as any request's
/// arguments are, for its caller to answer a call at a time ([`session::Batch`]), landing a `pushkey` call's push between
/// them; or the answer to arguments that cannot be read. Everything read is charged to `admission`.
pub fn batch_request(request: &Request<'_>, admission: &mut Admission) -> Result<Batch, Answered> {
  let mut buffer = Vec::new();
  let fields = http::fields(request, admission, &mut buffer)
    .map_err(|refusal| error(Refused::Http(refusal)))?;
  let spec = spec_of(BATCH).ok_or_else(not_available)?;
  let arguments = fields
    .arguments(spec, admission)
    .map_err(|refusal| error(Refused::Http(refusal)))?;
  let cmds = arguments.get(spec, CMDS).unwrap_or_default();
  Batch::begin(cmds, admission).map_err(error)
}

/// A batch's answer over HTTP: a string in `application/mercurial-0.1`, as any command's string is; a refusal of the
/// batch, out of band.
pub fn batched(answer: Result<Vec<u8>, Refused>) -> Answered {
  match answer {
    Ok(body) => Answered {
      media_type: MEDIA_TYPE_V1,
      body,
      refused: None,
    },
    Err(refused) => error(refused),
  }
}

/// The answer to a push over HTTP (the module doc's push): a reply in `application/mercurial-0.1` as it is, its length
/// charged to `admission` before it is written; a refusal before the bundle2 was processed as `pusherr`; a bundle1 in
/// 7.2's `bundle2required` words. A refused push reports [`Refused::Push`]; its words are in its answer.
pub fn pushed(outcome: &Outcome, admission: &mut Admission) -> Answered {
  match outcome {
    Outcome::Accepted(reply) => replied(reply, None, admission),
    Outcome::Refused(reply) => replied(reply, Some(Refused::Push), admission),
    Outcome::Unprocessed(words) => push_error(words, admission),
    Outcome::Bundle1 => Answered {
      media_type: MEDIA_TYPE_ERROR,
      body: BUNDLE2_REQUIRED.to_vec(),
      refused: Some(Refused::Serve(Refusal::NoBundle2)),
    },
  }
}

/// A push's reply in `0.1`, as it is, charged first; `refused` reports a reply holding an error part.
fn replied(reply: &Reply, refused: Option<Refused>, admission: &mut Admission) -> Answered {
  let unencodable = || {
    error(Refused::Serve(Refusal::Unencodable {
      what: "a push's reply",
    }))
  };
  let Ok(length) = reply.encoded_len() else {
    return unencodable();
  };
  if let Err(past) = admission.charge(length) {
    return error(Refused::from(past));
  }
  let mut body = Vec::new();
  match reply.encode(&mut body) {
    Ok(()) => Answered {
      media_type: MEDIA_TYPE_V1,
      body,
      refused,
    },
    Err(_) => unencodable(),
  }
}

/// 7.2's `pusherr` in `0.1` for `words`, charged first.
fn push_error(words: &[u8], admission: &mut Admission) -> Answered {
  if let Err(past) = admission.charge(to_u64(words.len()).saturating_add(PUSH_ERROR_FRAMING)) {
    return error(Refused::from(past));
  }
  let mut body = Vec::new();
  http::encode_push_error(words, &mut body);
  Answered {
    media_type: MEDIA_TYPE_V1,
    body,
    refused: Some(Refused::Push),
  }
}

/// The error answer for `refused`: its words, ended by a line end.
fn error(refused: Refused) -> Answered {
  Answered {
    media_type: MEDIA_TYPE_ERROR,
    body: ended(session::message(&refused)),
    refused: Some(refused),
  }
}

/// The answer to a request naming no command 7.2's table holds: 7.2's words, as 7.2 writes them.
fn not_available() -> Answered {
  let refused = Refused::NotAvailable;
  Answered {
    media_type: MEDIA_TYPE_ERROR,
    body: session::message(&refused),
    refused: Some(refused),
  }
}

/// `words` ended by a line end, unless they end with one.
fn ended(mut words: Vec<u8>) -> Vec<u8> {
  if words.last() != Some(&LINE_END) {
    words.push(LINE_END);
  }
  words
}

/// A stream's media type and body (the module doc): `0.2` in the chosen engine to a client that reads it and names one
/// this crate writes (uncompressed where 7.2 prefers that), else `0.1` in zlib.
fn streamed(
  stream: &[u8],
  prefer_uncompressed: bool,
  request: &Request<'_>,
  compressor: &mut impl Compressor,
  admission: &mut Admission,
) -> Result<(&'static [u8], Vec<u8>), Refused> {
  let caps = http::protocol_caps(request, admission)?;
  let length = to_u64(stream.len());
  if caps.has(READS_V2) {
    let engines = readable(&caps, admission)?;
    if prefer_uncompressed && engines.contains(&Engine::Uncompressed) {
      let plain = Compression {
        engine: Engine::Uncompressed,
        level: 0,
      };
      return framed(stream, Media::V2, plain, admission);
    }
    if !engines.is_empty() {
      let choice = compressor.choose(Media::V2, &engines, length);
      return chosen(stream, Media::V2, choice, &engines, admission);
    }
  }
  let zlib = [Engine::Zlib];
  let choice = compressor.choose(Media::V1, &zlib, length);
  chosen(stream, Media::V1, choice, &zlib, admission)
}

/// The engines a `0.2` client reads that this crate writes, in its order (`clientcompressionsupport`), charged.
fn readable(caps: &ProtocolCaps, admission: &mut Admission) -> Result<Vec<Engine>, PastAdmission> {
  admission.charge_items::<Engine>(caps.engines().count())?;
  Ok(caps.engines().filter_map(Engine::for_wire_name).collect())
}

/// The stream framed in `choice`, refused where its engine is not one of `engines`.
fn chosen(
  stream: &[u8],
  media: Media,
  choice: Compression,
  engines: &[Engine],
  admission: &mut Admission,
) -> Result<(&'static [u8], Vec<u8>), Refused> {
  if !engines.contains(&choice.engine) {
    return Err(Refused::EngineNotRead {
      engine: choice.engine,
    });
  }
  framed(stream, media, choice, admission)
}

/// The stream compressed in `choice` behind `media`'s header, its bound charged first.
fn framed(
  stream: &[u8],
  media: Media,
  choice: Compression,
  admission: &mut Admission,
) -> Result<(&'static [u8], Vec<u8>), Refused> {
  let name = choice.engine.wire_name();
  let header = match media {
    Media::V1 => 0,
    Media::V2 => V2_LENGTH_BYTE.saturating_add(to_u64(name.len())),
  };
  admission
    .charge(header.saturating_add(compression::bound(choice.engine, to_u64(stream.len()))))?;
  let mut body = Vec::new();
  let media_type = match media {
    Media::V1 => MEDIA_TYPE_V1,
    Media::V2 => {
      http::encode_v2_header(name, &mut body).map_err(|_| Refused::EngineNotRead {
        engine: choice.engine,
      })?;
      MEDIA_TYPE_V2
    }
  };
  compression::compress(choice.engine, choice.level, stream, &mut body)
    .map_err(Refused::Compression)?;
  Ok((media_type, body))
}

#[cfg(test)]
#[path = "http_tests.rs"]
mod tests;

#[cfg(test)]
mod parallel_zlib_tests {
  use super::*;

  /// W13-6 parallel RFC 1950 zlib parity test.
  /// Do: split a 512 KiB VCS-like buffer into 4 slices, compress each slice independently with
  /// `compress_zlib_sync_slice`, stitch behind `zlib_stream_header(1)` with `adler32_combine`
  /// and `ZLIB_FINAL_BLOCK`, then inflate via `compression::inflate(Engine::Zlib, ...)`.
  /// Expect: inflated bytes equal the input byte for byte and combined Adler-32 equals whole `adler32`.
  #[test]
  fn parallel_single_stream_zlib_matches_inflate_across_multi_slices() {
    let base = build_calibration_corpus();
    let mut input = Vec::with_capacity(base.len() * 8);
    for round in 0_u8..8 {
      for &b in &base {
        input.push(b.wrapping_add(round));
      }
    }
    let mut wire = Vec::new();
    wire.extend_from_slice(&zlib_stream_header(1).expect("level 1 header"));
    let mut combined = 1_u32;
    let mut scratch = ZlibSliceCompressor::default();
    let chunk_size = input.len() / 4;
    for slice in input.chunks(chunk_size) {
      let (comp, part_adler) =
        compress_zlib_sync_slice(&mut scratch, 1, slice).expect("sync slice compresses");
      wire.extend_from_slice(&comp);
      combined = adler32_combine(combined, part_adler, slice.len());
    }
    wire.extend_from_slice(&ZLIB_FINAL_BLOCK);
    wire.extend_from_slice(&combined.to_be_bytes());

    assert_eq!(combined, adler32(&input));
    let mut inflated = Vec::new();
    let mut room = Admission::new(u64::try_from(input.len()).unwrap() * 2);
    compression::inflate(Engine::Zlib, &wire, &mut room, &mut inflated)
      .expect("single-stream RFC 1950 zlib inflates cleanly");
    assert_eq!(inflated, input);
  }

  /// W13-6 boot calibration test (R3).
  /// Do: calibrate `Uncompressed`, `Zstd` level 1, and `Zlib` level 1 with a monotonic clock.
  /// Expect: `Uncompressed` records zero encode time and 1:1 size, while `Zstd` and `Zlib`
  /// record positive encode time and compressed output strictly smaller than input.
  #[test]
  fn calibrate_engine_measures_realistic_ratio_and_nonzero_speed() {
    fn mono_ns() -> u64 {
      static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
      let origin = START.get_or_init(std::time::Instant::now);
      u64::try_from(origin.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    let raw = calibrate_engine(Engine::Uncompressed, 0, mono_ns).expect("uncompressed cal");
    assert_eq!(raw.encode_ns, 0);
    assert_eq!(raw.in_bytes, raw.out_bytes);
    assert_eq!(raw.in_bytes, to_u64(CALIBRATION_SAMPLE_BYTES));

    for engine in [Engine::Zstd, Engine::Zlib] {
      let cal = calibrate_engine(engine, 1, mono_ns).expect("codec cal");
      assert_eq!(cal.in_bytes, to_u64(CALIBRATION_SAMPLE_BYTES));
      assert!(cal.encode_ns > 0);
      assert!(
        cal.out_bytes < cal.in_bytes,
        "expected {engine:?} to compress corpus: {} >= {}",
        cal.out_bytes,
        cal.in_bytes
      );
    }
  }

  /// R1 Blocker #5 (`KEPT_ZLIB_DECOMPRESS` / `KEPT_ZLIB_COMPRESS` TLS leak on off-shard threads).
  /// Do: on fresh worker threads with clean TLS, (a) decode a zlib revlog chunk through
  /// `SliceDecoder` (`decode_chunks_slice_with`) and (b) run `calibrate_engine(Engine::Zlib, 1, ...)`.
  /// Expect: both TLS pools remain at 0 entries after completion.
  #[test]
  fn r1_b5_slice_decoder_and_calibration_leave_zlib_tls_empty() {
    let dec_kept = std::thread::spawn(|| {
      let plain = b"zlib revlog chunk payload for off-shard slice decoder\n".repeat(16);
      let mut stored = Vec::new();
      compression::compress(Engine::Zlib, 1, &plain, &mut stored).expect("compress zlib");
      let spec = super::super::getbundle::DecodeChunkSpec {
        start: 0,
        end: u32::try_from(stored.len()).unwrap(),
        is_chunk: true,
        most: u64::try_from(plain.len()).unwrap() * 2,
      };
      let mut decoder = super::super::getbundle::SliceDecoder::default();
      let step = crate::render::StepCopy::unlearned(64 * 1024, 64);
      let out = super::super::getbundle::decode_chunks_slice_with(
        &mut decoder,
        &stored,
        &[spec],
        u64::try_from(plain.len()).unwrap() * 2,
        step,
      );
      assert_eq!(out.data, plain);
      drop(decoder);
      compression::kept_zlib_decompress_count()
    })
    .join()
    .expect("decoder thread");
    assert_eq!(
      dec_kept, 0,
      "SliceDecoder must not leak flate2::Decompress into KEPT_ZLIB_DECOMPRESS TLS"
    );

    let comp_kept = std::thread::spawn(|| {
      fn mono_ns() -> u64 {
        static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        let origin = START.get_or_init(std::time::Instant::now);
        u64::try_from(origin.elapsed().as_nanos()).unwrap_or(u64::MAX)
      }
      let _ = calibrate_engine(Engine::Zlib, 1, mono_ns).expect("zlib calibration");
      compression::kept_zlib_compress_count()
    })
    .join()
    .expect("calibration thread");
    assert_eq!(
      comp_kept, 0,
      "boot calibration must bypass KEPT_ZLIB_COMPRESS TLS"
    );
  }

  /// R1 P3 (`streamed()` must check `engines.contains(&Engine::Uncompressed)` before emitting v2
  /// `none`, and `compress_zlib_sync_slice` must drain deterministically even when plain input
  /// literally ends in `00 00 FF FF`).
  #[test]
  fn r1_p3_streamed_advertised_engines_and_literal_sync_marker() {
    struct FixedZlib;
    impl Compressor for FixedZlib {
      fn choose(&mut self, _media: Media, engines: &[Engine], _length: u64) -> Compression {
        assert!(engines.contains(&Engine::Zlib));
        Compression {
          engine: Engine::Zlib,
          level: 1,
        }
      }
    }

    let request = Request {
      query: b"cmd=getbundle",
      headers: &[(b"X-HgProto-1", b"0.1 0.2 comp=zlib")],
      body: &[],
    };
    let mut room = Admission::new(1 << 20);
    let (media, body) = streamed(
      b"abort-or-stream-body",
      true,
      &request,
      &mut FixedZlib,
      &mut room,
    )
    .expect("streamed with zlib-only client");
    assert_eq!(media, MEDIA_TYPE_V2);
    assert!(
      body.starts_with(b"\x04zlib"),
      "must not send unadvertised none engine to zlib-only client; got prefix {:?}",
      &body[..body.len().min(8)]
    );

    // Literal trailing 00 00 FF FF in plain data must never truncate FlushCompress::Sync drain.
    for level in [0_i32, 1_i32] {
      let mut plain = vec![0xA5_u8; 4096];
      plain.extend_from_slice(&[0x00, 0x00, 0xFF, 0xFF]);
      let mut scratch = ZlibSliceCompressor::default();
      let (comp, part_adler) =
        compress_zlib_sync_slice(&mut scratch, level, &plain).expect("sync slice");
      let mut wire = Vec::new();
      wire.extend_from_slice(&zlib_stream_header(level).expect("header"));
      wire.extend_from_slice(&comp);
      wire.extend_from_slice(&ZLIB_FINAL_BLOCK);
      wire.extend_from_slice(&part_adler.to_be_bytes());
      let mut inflated = Vec::new();
      let mut inflate_room = Admission::new(1 << 20);
      compression::inflate(Engine::Zlib, &wire, &mut inflate_room, &mut inflated)
        .expect("inflate literal sync-marker payload");
      assert_eq!(inflated, plain);
    }
  }
}
