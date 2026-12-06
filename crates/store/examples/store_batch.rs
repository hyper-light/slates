//! Multi-segment `FORMAT = 4` store batch benchmark driver (S4 / A-904).
//!
//! Drives [`Store::land`] (`--mode per-segment`) vs [`Store::land_buffered`] + [`Store::sync`]
//! (`--mode buffered`) over a real granted [`Store`] directory, verifies reopen recovery, row
//! equality, payload readback, and [`Store::scrub`], and prints one structured JSON receipt line
//! on stdout matching `clamber_bench.py --suite store`.
//!
//! Command:
//! `cargo run --release -p slates-store --example store_batch -- --dir <DIR> --segments <N> --bytes <SIZE> [--mode per-segment|buffered]`

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use slates_land::store_root::{StoreGrant, StoreRoot};
use slates_store::log::{FORMAT, Header, Located, SectionKind, Tool};
use slates_store::staging::{Identity, Staging};
use slates_store::store::{Contents, PIECE_BYTES, Sizing, Store};

/// Shape: engine disk allowance for the benchmark store (1 GiB).
const ENGINE_DISK: u64 = 1 << 30;
/// Shape: engine extent size matching existing `slates-store` benchmarks and tests (128 KiB).
const ENGINE_EXTENT_BYTES: u64 = 128 << 10;
/// Shape: engine trunk fanout matching existing `slates-store` benchmarks and tests.
const ENGINE_FANOUT: usize = 8;
/// Format: keyed sections per benchmark segment (`SectionKind::Record` + `SectionKind::Payload`).
const KEYED_SECTIONS_PER_SEGMENT: usize = 2;
/// Shape: repository identifier used for the benchmark batch's grant and changesets.
const REPO_ID: u64 = 1;
/// Shape: splitmix64 Weyl sequence increment for deterministic non-sparse payload bytes.
const MIX_GAMMA: u64 = 0x9E37_79B9_7F4A_7C15;
/// Shape: splitmix64 avalanche multiplier 1 (Steele, Lea & Flood, OOPSLA 2014).
const MIX_MUL_A: u64 = 0xBF58_476D_1CE4_E5B9;
/// Shape: splitmix64 avalanche multiplier 2 (Steele, Lea & Flood, OOPSLA 2014).
const MIX_MUL_B: u64 = 0x94D0_49BB_1331_11EB;
/// Format: splitmix64 shift widths (30, 27, 31 bits).
const MIX_SHIFT_A: u32 = 30;
/// Format: splitmix64 shift width 2.
const MIX_SHIFT_B: u32 = 27;
/// Format: splitmix64 shift width 3.
const MIX_SHIFT_C: u32 = 31;

/// Commit mode selected by `--mode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mode {
  /// One `F_FULLFSYNC`/`fdatasync` per segment (`Store::land`).
  PerSegment,
  /// Buffered appends (`Store::land_buffered`) followed by one `Store::sync()` barrier.
  Buffered,
}

impl Mode {
  fn as_str(self) -> &'static str {
    match self {
      Self::PerSegment => "per-segment",
      Self::Buffered => "buffered",
    }
  }
}

/// Validated CLI arguments parsed once at the boundary.
struct Args {
  dir: PathBuf,
  segments: usize,
  seg_bytes: usize,
  engine_memory: usize,
  mode: Mode,
}

/// Summary metrics captured from the write + sync phase before reopening the store.
struct BatchRun {
  records: Vec<(Located, Identity)>,
  durable_end: u64,
  sync_barriers: u64,
  preamble_sync_barriers: u64,
  landing_sync_barriers: u64,
  buffered_landings_synced: u64,
  write_sync_s: f64,
}

/// Parses one flag-value pair from `iter`, returning an error when missing.
fn next_flag_value(flag: &str, iter: &mut impl Iterator<Item = String>) -> Result<String, String> {
  iter
    .next()
    .ok_or_else(|| format!("missing value for {flag}"))
}

/// Parses a strictly positive `usize` CLI argument.
fn parse_positive_usize(flag: &str, raw: &str) -> Result<usize, String> {
  let value: usize = raw
    .parse()
    .map_err(|_| format!("invalid integer for {flag}: {raw}"))?;
  if value == 0 {
    return Err(format!("{flag} must be >= 1"));
  }
  Ok(value)
}

/// Parses `--mode` value into [`Mode`].
fn parse_mode(raw: &str) -> Result<Mode, String> {
  match raw {
    "per-segment" => Ok(Mode::PerSegment),
    "buffered" => Ok(Mode::Buffered),
    other => Err(format!(
      "unknown --mode {other:?} (expected 'per-segment' or 'buffered')"
    )),
  }
}

/// Derived: one full trunk fanout of extents (`ENGINE_EXTENT_BYTES * ENGINE_FANOUT` = 1 MiB) and
/// the two-level trunk fanout fraction of the disk grant
/// (`ENGINE_DISK / (ENGINE_FANOUT * ENGINE_FANOUT)` = 16 MiB).
fn engine_memory_bounds() -> Result<(usize, usize), String> {
  let extent = usize::try_from(ENGINE_EXTENT_BYTES)
    .map_err(|_| "ENGINE_EXTENT_BYTES past usize".to_owned())?;
  let min_mem = extent
    .checked_mul(ENGINE_FANOUT)
    .ok_or_else(|| "min engine memory overflow".to_owned())?;
  let fanout_sq = u64::try_from(
    ENGINE_FANOUT
      .checked_mul(ENGINE_FANOUT)
      .ok_or_else(|| "fanout^2 overflow".to_owned())?,
  )
  .map_err(|_| "fanout^2 past u64".to_owned())?;
  let max_mem = ENGINE_DISK
    .checked_div(fanout_sq)
    .and_then(|bytes| usize::try_from(bytes).ok())
    .ok_or_else(|| "max engine memory overflow".to_owned())?;
  Ok((min_mem, max_mem))
}

/// Derived: computes the engine RAM loan from the batch's `(segments, seg_bytes)` geometry:
/// `segments * (record + keyed sections + multi-piece B digests)` accounted twice (once for the
/// `PendingBuffered` queue and once for the `ShardDb` memtable), floored at `min_mem` and refused
/// above `max_mem`.
fn derive_engine_memory(
  segments: usize,
  seg_bytes: usize,
  (min_mem, max_mem): (usize, usize),
) -> Result<usize, String> {
  let pieces = seg_bytes.div_ceil(PIECE_BYTES);
  let block_digests = if seg_bytes > PIECE_BYTES { pieces } else { 0 };
  let per_segment = size_of::<(Located, Identity)>()
    .checked_add(
      KEYED_SECTIONS_PER_SEGMENT
        .saturating_add(block_digests)
        .checked_mul(size_of::<Identity>())
        .ok_or_else(|| "per-segment metadata size overflows usize".to_owned())?,
    )
    .ok_or_else(|| "per-segment metadata size overflows usize".to_owned())?;
  let one_copy = segments
    .checked_mul(per_segment)
    .ok_or_else(|| "batch metadata size overflows usize".to_owned())?;
  let batch_meta = one_copy
    .checked_add(one_copy)
    .ok_or_else(|| "batch metadata size overflows usize".to_owned())?;
  if batch_meta > max_mem {
    return Err(format!(
      "--segments {segments} metadata budget ({batch_meta} B) exceeds max engine memory {max_mem}"
    ));
  }
  Ok(batch_meta.max(min_mem))
}

/// Validates parsed CLI bounds against the derived memory ceiling and [`ENGINE_DISK`] so hostile or
/// oversized arguments fail cleanly before any buffer reservation.
fn validate_args(
  dir: PathBuf,
  segments: usize,
  seg_bytes: usize,
  mode: Mode,
) -> Result<Args, String> {
  let (min_mem, max_mem) = engine_memory_bounds()?;
  if seg_bytes > max_mem {
    return Err(format!(
      "--bytes {seg_bytes} exceeds max engine memory budget {max_mem}"
    ));
  }
  let record_vec_bytes = segments
    .checked_mul(size_of::<(Located, Identity)>())
    .ok_or_else(|| format!("--segments {segments} overflows record table size"))?;
  if record_vec_bytes > max_mem {
    return Err(format!(
      "--segments {segments} record index ({record_vec_bytes} B) exceeds max engine memory budget {max_mem}"
    ));
  }
  let engine_memory = derive_engine_memory(segments, seg_bytes, (min_mem, max_mem))?;
  let seg_u64 = u64::try_from(segments).map_err(|_| "--segments past u64".to_owned())?;
  let bytes_u64 = u64::try_from(seg_bytes).map_err(|_| "--bytes past u64".to_owned())?;
  let total_bytes = seg_u64
    .checked_mul(bytes_u64)
    .ok_or_else(|| "total payload size (--segments * --bytes) overflows u64".to_owned())?;
  if total_bytes > ENGINE_DISK {
    return Err(format!(
      "total payload size {total_bytes} B exceeds engine disk allowance {ENGINE_DISK} B"
    ));
  }
  Ok(Args {
    dir,
    segments,
    seg_bytes,
    engine_memory,
    mode,
  })
}

/// Parses and validates CLI arguments into [`Args`].
fn parse_args(args: impl Iterator<Item = String>) -> Result<Args, String> {
  let mut dir: Option<PathBuf> = None;
  let mut segments: Option<usize> = None;
  let mut seg_bytes: Option<usize> = None;
  let mut mode = Mode::PerSegment;
  let mut iter = args;
  while let Some(flag) = iter.next() {
    match flag.as_str() {
      "--dir" => dir = Some(PathBuf::from(next_flag_value("--dir", &mut iter)?)),
      "--segments" => {
        let raw = next_flag_value("--segments", &mut iter)?;
        segments = Some(parse_positive_usize("--segments", &raw)?);
      }
      "--bytes" => {
        let raw = next_flag_value("--bytes", &mut iter)?;
        seg_bytes = Some(parse_positive_usize("--bytes", &raw)?);
      }
      "--mode" => mode = parse_mode(&next_flag_value("--mode", &mut iter)?)?,
      other => return Err(format!("unknown argument: {other}")),
    }
  }
  validate_args(
    dir.ok_or_else(|| "missing required --dir <PATH>".to_owned())?,
    segments.ok_or_else(|| "missing required --segments <N>".to_owned())?,
    seg_bytes.ok_or_else(|| "missing required --bytes <SIZE>".to_owned())?,
    mode,
  )
}

/// Advances one deterministic splitmix64 word.
fn splitmix64(state: &mut u64) -> u64 {
  *state = state.wrapping_add(MIX_GAMMA);
  let mut mixed = *state;
  mixed = (mixed ^ (mixed >> MIX_SHIFT_A)).wrapping_mul(MIX_MUL_A);
  mixed = (mixed ^ (mixed >> MIX_SHIFT_B)).wrapping_mul(MIX_MUL_B);
  mixed ^ (mixed >> MIX_SHIFT_C)
}

/// Fills `buf` with deterministic, non-sparse, incompressible bytes uniquely keyed to `sequence`.
fn fill_segment_payload(sequence: u64, buf: &mut [u8]) {
  let mut state = sequence.wrapping_mul(MIX_MUL_A) ^ MIX_GAMMA;
  for chunk in buf.chunks_mut(size_of::<u64>()) {
    let word = splitmix64(&mut state).to_le_bytes();
    if let Some(src) = word.get(..chunk.len()) {
      chunk.copy_from_slice(src);
    }
  }
}

/// Opens the store at `dir` under its standing grant with [`Sizing`] derived from the batch geometry.
fn open_bench_store(dir: &Path, engine_memory: usize) -> Result<Store, String> {
  let target = StoreRoot::identify(dir).map_err(|error| format!("identify store dir: {error}"))?;
  let grant = StoreGrant {
    repository: REPO_ID,
    target,
    issued_ns: 0,
  };
  let root = StoreRoot::open(dir, &grant).map_err(|error| format!("open store root: {error}"))?;
  Store::open(
    root,
    Sizing {
      memory: engine_memory,
      disk: ENGINE_DISK,
      extent_bytes: ENGINE_EXTENT_BYTES,
      fanout: ENGINE_FANOUT,
    },
  )
  .map_err(|error| format!("open store: {error}"))
}

/// Runs the open + multi-segment append + sync phase according to `args.mode`.
fn run_batch(dir: &Path, args: &Args) -> Result<BatchRun, String> {
  let write_sync_start = Instant::now();
  let mut store = open_bench_store(dir, args.engine_memory)?;
  let grant_id = store.grant().id;
  let staging = Staging::new(0);
  let mut payload = Vec::new();
  payload
    .try_reserve_exact(args.seg_bytes)
    .map_err(|_| format!("cannot reserve payload buffer of {} bytes", args.seg_bytes))?;
  payload.resize(args.seg_bytes, 0);
  let mut records = Vec::new();
  records
    .try_reserve_exact(args.segments)
    .map_err(|_| format!("cannot reserve record table for {} segments", args.segments))?;

  for idx in 0..args.segments {
    let sequence =
      u64::try_from(idx.saturating_add(1)).map_err(|_| "segment index exceeded u64".to_owned())?;
    fill_segment_payload(sequence, &mut payload);
    let payload_id = *blake3::hash(&payload).as_bytes();
    let rec_meta = sequence.to_le_bytes();
    let header = Header {
      tool: Tool::Mercurial,
      repository: u128::from(REPO_ID),
      sequence,
      judged_over: sequence.saturating_sub(1),
      grant: grant_id,
      work: sequence,
      time_ns: sequence,
      sections: 0,
    };
    let sections = [
      (SectionKind::Record, Contents::Bytes(&rec_meta)),
      (SectionKind::Payload, Contents::Bytes(&payload)),
    ];
    let located = match args.mode {
      Mode::PerSegment => store.land(header, &sections, &staging),
      Mode::Buffered => store.land_buffered(header, &sections, &staging),
    }
    .map_err(|error| format!("land segment {sequence}: {error}"))?;
    records.push((located, payload_id));
  }

  if args.mode == Mode::Buffered {
    store
      .sync()
      .map_err(|error| format!("store sync failed: {error}"))?;
  }

  let write_sync_s = write_sync_start.elapsed().as_secs_f64();
  Ok(BatchRun {
    records,
    durable_end: store.durable_end(),
    sync_barriers: store.log_sync_barriers(),
    preamble_sync_barriers: store.preamble_sync_barriers(),
    landing_sync_barriers: store.log().sync_barriers(),
    buffered_landings_synced: store.buffered_landings_synced(),
    write_sync_s,
  })
}

/// Verifies one [`PIECE_BYTES`] window at `offset` against `expected` on `store`.
fn verify_piece_at(
  store: &mut Store,
  staging: &Staging,
  (sequence, expected_id): (u64, &Identity),
  expected: &[u8],
  offset: usize,
) -> Result<(), String> {
  let len_u64 = u64::try_from(expected.len()).map_err(|_| "seg_bytes past u64".to_owned())?;
  let offset_u64 = u64::try_from(offset).map_err(|_| "piece offset past u64".to_owned())?;
  let piece = store
    .piece(staging, expected_id, len_u64, offset_u64)
    .map_err(|error| format!("readback piece {sequence}@{offset}: {error}"))?
    .ok_or_else(|| format!("missing payload piece {sequence}@{offset}"))?;
  let end = offset.saturating_add(PIECE_BYTES).min(expected.len());
  let expected_slice = expected
    .get(offset..end)
    .ok_or_else(|| "sample piece out of bounds".to_owned())?;
  if piece.as_ref() != expected_slice {
    return Err(format!("payload mismatch on segment {sequence}@{offset}"));
  }
  Ok(())
}

/// Verifies first-piece (and, for multi-piece segments `> PIECE_BYTES`, final-block) payload
/// readback on `store` for the segment at index `idx`.
fn verify_sample_payload(
  store: &mut Store,
  staging: &Staging,
  run: &BatchRun,
  seg_bytes: usize,
  idx: usize,
) -> Result<(), String> {
  let Some((located, expected_id)) = run.records.get(idx) else {
    return Err(format!("missing recorded segment at index {idx}"));
  };
  let mut expected = Vec::new();
  expected
    .try_reserve_exact(seg_bytes)
    .map_err(|_| format!("cannot reserve verify buffer of {seg_bytes} bytes"))?;
  expected.resize(seg_bytes, 0);
  fill_segment_payload(located.header.sequence, &mut expected);
  verify_piece_at(
    store,
    staging,
    (located.header.sequence, expected_id),
    &expected,
    0,
  )?;
  if seg_bytes > PIECE_BYTES {
    let tail_offset = seg_bytes
      .saturating_sub(1)
      .checked_div(PIECE_BYTES)
      .unwrap_or(0)
      .saturating_mul(PIECE_BYTES);
    verify_piece_at(
      store,
      staging,
      (located.header.sequence, expected_id),
      &expected,
      tail_offset,
    )?;
  }
  Ok(())
}

/// Reopens the store fresh from disk (performing zero writes to `changesets`) and verifies every
/// changeset row, sampled payloads, durable end offset, and full 12-table `Store::scrub`.
fn verify_reopen(dir: &Path, args: &Args, run: &BatchRun) -> Result<(), String> {
  let mut reopened = open_bench_store(dir, args.engine_memory)?;
  if reopened.durable_end() != run.durable_end {
    return Err(format!(
      "reopened durable_end {} != expected {}",
      reopened.durable_end(),
      run.durable_end
    ));
  }
  let rows = reopened
    .changesets(u128::from(REPO_ID), 1, args.segments.saturating_add(1))
    .map_err(|error| format!("reopen changesets: {error}"))?;
  if rows.len() != run.records.len() {
    return Err(format!(
      "reopen record count {} != expected {}",
      rows.len(),
      run.records.len()
    ));
  }
  for (row, (located, _)) in rows.iter().zip(&run.records) {
    let matches = row.sequence == located.header.sequence
      && row.offset == located.offset
      && row.len == located.len
      && row.identity == located.identity;
    if !matches {
      return Err(format!("reopen mismatch at sequence {}", row.sequence));
    }
  }
  let staging = Staging::new(0);
  let last = args.segments.saturating_sub(1);
  let mid = last / 2;
  for idx in [0, mid, last] {
    verify_sample_payload(&mut reopened, &staging, run, args.seg_bytes, idx)?;
  }
  reopened
    .scrub()
    .map_err(|error| format!("reopen scrub failed: {error}"))
}

/// Runs the full benchmark and emits the single-line JSON receipt on stdout.
fn run() -> Result<(), String> {
  let total_start = Instant::now();
  let args = parse_args(std::env::args().skip(1))?;
  let dir = args
    .dir
    .canonicalize()
    .map_err(|error| format!("canonicalize --dir {}: {error}", args.dir.display()))?;
  let batch = run_batch(&dir, &args)?;
  verify_reopen(&dir, &args, &batch)?;
  let wall_s = total_start.elapsed().as_secs_f64();
  let mut stdout = std::io::stdout();
  writeln!(
    stdout,
    "{{\"mode\":\"{}\",\"log_format\":{FORMAT},\"segments\":{},\"seg_bytes\":{},\"records\":{},\"sync_barriers\":{},\"preamble_sync_barriers\":{},\"landing_sync_barriers\":{},\"buffered_landings_synced\":{},\"durable_end\":{},\"write_sync_s\":{:.6},\"wall_s\":{:.6},\"reopen_verified\":true}}",
    args.mode.as_str(),
    args.segments,
    args.seg_bytes,
    batch.records.len(),
    batch.sync_barriers,
    batch.preamble_sync_barriers,
    batch.landing_sync_barriers,
    batch.buffered_landings_synced,
    batch.durable_end,
    batch.write_sync_s,
    wall_s,
  )
  .map_err(|error| format!("write receipt: {error}"))
}

fn main() -> ExitCode {
  match run() {
    Ok(()) => ExitCode::SUCCESS,
    Err(message) => {
      let _ = writeln!(std::io::stderr(), "store_batch: {message}");
      ExitCode::FAILURE
    }
  }
}
