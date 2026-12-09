//! Parallel `BulkPool` revlog-chunk decoding (`W12-A2b`) and single-stream RFC 1950 zlib
//! compression for Mercurial `getbundle` HTTP responses (Wave-13 Card 6; §4.17.3; R2, R3, R4, R8, R9).
//!
//! **Why single-stream RFC 1950 zlib instead of multi-frame RFC 8878 zstd:**
//! Empirical testing against live stock Mercurial 7.2.4 (`mercurial/utils/compression.py`,
//! `_ZstdCompressedStreamReader`) proved stock `hg` decodes `application/mercurial-0.2` `zstd`
//! streams via `zstandard.ZstdDecompressor().decompressobj()`, which is strictly single-frame and
//! sets `self._eof = True` on frame 2, silently truncating concatenated multi-frame zstd responses.
//! By contrast, independent byte-aligned RFC 1951 raw-DEFLATE `FlushCompress::Sync` slices joined
//! with O(1) RFC 1950 §9 `adler32_combine` and a final empty `BFINAL = 1` stored block form ONE
//! standard RFC 1950 zlib stream natively decoded by stock `hg 7.2.4` (`0.1` and `0.2`) and
//! `slates_hg::compression::inflate`, running across all `BulkPool` helpers with zero `unsafe`.
//!
//! **Invariants:**
//! - **R2 (zero `Arc`/`Mutex`/locks, zero `unsafe`):** Every `BulkPool` worker receives owned
//!   disjoint byte slices and returns owned results via `crate::bulk_pool::run_batch_with_state`.
//! - **R4 (exact admission & hostile-input safety):** Parallel chunk decoding partitions
//!   `batch.max_total_bytes` so the sum of decoded output across all helpers can never exceed the
//!   caller's admitted ceiling, preserves per-chunk `DecodeRefused` / forged-FCS guards intact, and
//!   retains original stored bytes whenever any item defers or hits retryable `PastAdmission`.
//! - **R8 (one unified path):** When `crate::bulk_pool::worker_count() == 0` or a batch is below
//!   one inline revlog window, both decoders and compressors fall cleanly through the inline path
//!   producing identical results.

use core::cell::Cell;

use slates_hg::compression::EncodeRefusal;
use slates_hg::render::StepCopy;
use slates_hg::serve::getbundle::{
  DecodeChunkSpec, DecodedBatchStats, DecodedChunkBatch, DecodedChunksSlice, DecodedOutcome,
  PendingDecodeBatch, SliceDecoder, decode_chunks_batch, decode_chunks_slice_with,
};
use slates_hg::serve::http::{
  ZLIB_FINAL_BLOCK, ZlibSliceCompressor, adler32_combine, compress_zlib_sync_slice,
  zlib_stream_header,
};
use slates_http::reply::Status;

use super::Failed;

/// Counter: revlog chunks decoded across `BulkPool` helper threads on Mercurial `getbundle`
/// responses (non-vacuity). Format: a counter name in the status report.
pub(crate) const HG_GETBUNDLE_PARALLEL_CHUNKS: &str = "vcs_http.hg_getbundle_parallel_chunks";

/// Counter: paced `getbundle` compression selections decided via boot-calibrated `EngineStats`
/// instead of sacrificing a live stream to an unmeasured single-core zstd probe (non-vacuity).
/// Format: a counter name in the status report.
pub(crate) const HG_ZSTD_SINGLE_CORE_PROBE_AVOIDED: &str =
  "vcs_http.hg_zstd_single_core_probe_avoided";

/// Counter: independent RFC 1951 raw-DEFLATE sync slices compressed in parallel across `BulkPool`
/// into a single RFC 1950 zlib stream (non-vacuity). Format: a counter name in the status report.
pub(crate) const HG_PARALLEL_ZLIB_FRAMES: &str = "vcs_http.hg_parallel_zlib_frames";

/// Derived: target compressed revlog chunk batch size in `slates_mem::large::floor()` slabs when
/// `BulkPool` helpers are active (`4 x 1 MiB = 4 MiB` on 16 KiB pages, ~15k chunks -> ~300 KiB
/// compressed / ~1.5 ms work per helper across 13 workers while keeping decoded RAM <= ~12 MiB; R3).
const PARALLEL_GETBUNDLE_BATCH_SLABS: u64 = 4;

/// Derived: minimum compressed chunk batch size in `slates_mem::large::floor()` slabs when
/// `BulkPool` has 0 helpers (`2` slabs, matching `STREAM_CHUNK_BATCH_SLABS`; R3, R8).
const INLINE_GETBUNDLE_BATCH_SLABS: u64 = 2;

/// Derived: RFC 1950 32 KiB sliding window multiplier (`4 x 32 KiB = 128 KiB`) per parallel
/// raw-DEFLATE sync slice so each worker builds a full 32 KiB history window with negligible
/// ratio loss (R3).
const ZLIB_WINDOW_MULTIPLIER: usize = 4;

/// Format: RFC 1950 §2.2 maximum DEFLATE sliding window (32 KiB).
const RFC1950_ZLIB_WINDOW_BYTES: usize = 1 << 15;

/// Derived: minimum plain bytes per parallel raw-DEFLATE sync slice (`4 x 32 KiB = 128 KiB`; R3).
const MIN_PARALLEL_ZLIB_SLICE_BYTES: usize = RFC1950_ZLIB_WINDOW_BYTES * ZLIB_WINDOW_MULTIPLIER;

/// Derived: minimum compressed bytes per parallel chunk-decode slice (half of Mercurial's 128 KiB
/// inline revlog window = 64 KiB, avoiding channel dispatch overhead on tiny incremental pulls; R3).
const MIN_PARALLEL_DECODE_SLICE_BYTES: u64 = slates_hg::revlog_chunk::MAX_INLINE_DATA / 2;

std::thread_local! {
  /// Thread-local non-vacuity count of revlog chunks decoded across parallel `BulkPool` slices.
  static PARALLEL_DECODED_CHUNKS: Cell<u64> = const { Cell::new(0) };
  /// Thread-local non-vacuity count of single-core zstd cold probes avoided on paced links.
  static SINGLE_CORE_PROBE_AVOIDED: Cell<u64> = const { Cell::new(0) };
  /// Thread-local non-vacuity count of parallel RFC 1950 zlib sync slices compressed on `BulkPool`.
  static PARALLEL_ZLIB_FRAMES: Cell<u64> = const { Cell::new(0) };
}

/// Non-vacuity counter: total revlog chunks decoded across `BulkPool` on this thread.
#[cfg(test)]
pub(crate) fn parallel_decoded_chunks() -> u64 {
  PARALLEL_DECODED_CHUNKS.with(Cell::get)
}

/// Non-vacuity counter: total single-core zstd cold probes avoided on this thread.
#[cfg(test)]
pub(crate) fn single_core_probe_avoided() -> u64 {
  SINGLE_CORE_PROBE_AVOIDED.with(Cell::get)
}

/// Non-vacuity counter: total parallel RFC 1950 zlib slices compressed on this thread.
#[cfg(test)]
pub(crate) fn parallel_zlib_frames() -> u64 {
  PARALLEL_ZLIB_FRAMES.with(Cell::get)
}

/// Records `chunks` parallel-decoded revlog chunks on this thread and shard telemetry.
fn record_parallel_decoded_chunks(chunks: u64) {
  if chunks == 0 {
    return;
  }
  PARALLEL_DECODED_CHUNKS.with(|c| c.set(c.get().saturating_add(chunks)));
  let _ = crate::state::with_state(|state| state.count(HG_GETBUNDLE_PARALLEL_CHUNKS, chunks));
}

/// Records one avoided single-core zstd cold probe on this thread and shard telemetry.
pub(crate) fn record_single_core_probe_avoided() {
  SINGLE_CORE_PROBE_AVOIDED.with(|c| c.set(c.get().saturating_add(1)));
  let _ = crate::state::with_state(|state| state.count(HG_ZSTD_SINGLE_CORE_PROBE_AVOIDED, 1));
}

/// Records `frames` parallel RFC 1950 zlib slices compressed on this thread and shard telemetry.
fn record_parallel_zlib_frames(frames: u64) {
  if frames == 0 {
    return;
  }
  PARALLEL_ZLIB_FRAMES.with(|c| c.set(c.get().saturating_add(frames)));
  let _ = crate::state::with_state(|state| state.count(HG_PARALLEL_ZLIB_FRAMES, frames));
}

/// Derived: compressed revlog chunk batch cap for Mercurial `getbundle` pipelining (`4` slabs when
/// `BulkPool` helpers are active so all helpers stay saturated and `StoreOwner` coalesces multi-MiB
/// spans; `2` slabs inline when `workers == 0`; R3, R8).
pub(crate) fn getbundle_chunk_batch_bytes() -> u64 {
  let slabs = if crate::bulk_pool::worker_count() > 0 {
    PARALLEL_GETBUNDLE_BATCH_SLABS
  } else {
    INLINE_GETBUNDLE_BATCH_SLABS
  };
  u64::try_from(slates_mem::large::floor())
    .unwrap_or(u64::MAX)
    .saturating_mul(slabs)
    .max(1)
}

/// Derived: target plain buffer window accumulated before running one parallel RFC 1950 zlib wave
/// (`MIN_PARALLEL_ZLIB_SLICE_BYTES x max(1, workers)`, capped by half of `turn_room` so staging
/// stays tightly bounded and TCP writes stream smoothly; R3, R8).
pub(crate) fn parallel_zlib_turn_target(turn_room: u64, workers: usize) -> usize {
  let cap = usize::try_from(turn_room / 2)
    .unwrap_or(usize::MAX)
    .max(MIN_PARALLEL_ZLIB_SLICE_BYTES);
  MIN_PARALLEL_ZLIB_SLICE_BYTES
    .saturating_mul(workers.max(1))
    .min(cap)
}

/// Owned byte-weighted sub-batch dispatched to one `BulkPool` helper for revlog chunk decoding.
struct DecodeWorkItem {
  data: Vec<u8>,
  specs: Vec<DecodeChunkSpec>,
  max_total_bytes: u64,
  step_copy: StepCopy,
}

/// Counts live specs and total live stored bytes in `specs`.
fn count_live_specs(specs: &[DecodeChunkSpec]) -> (usize, usize) {
  let mut live_chunks = 0_usize;
  let mut live_bytes = 0_usize;
  for spec in specs {
    let len = usize::try_from(spec.end.saturating_sub(spec.start)).unwrap_or(0);
    if len > 0 || spec.is_chunk {
      live_chunks = live_chunks.saturating_add(1);
      live_bytes = live_bytes.saturating_add(len);
    }
  }
  (live_chunks, live_bytes)
}

/// Decides how many parallel sub-slices to split `batch` into (`1` selects the direct inline path).
fn choose_decode_slices(
  workers: usize,
  live_chunks: usize,
  live_bytes: usize,
  max_total_bytes: u64,
) -> usize {
  let min_slice = usize::try_from(MIN_PARALLEL_DECODE_SLICE_BYTES).unwrap_or(usize::MAX);
  if workers <= 1 || live_chunks < 2 || live_bytes < min_slice {
    return 1;
  }
  let by_bytes = live_bytes.checked_div(min_slice).unwrap_or(1).max(1);
  let target = workers.min(live_chunks).min(by_bytes);
  let min_slice_cap = max_total_bytes
    .checked_div(u64::try_from(target).unwrap_or(u64::MAX).max(1))
    .unwrap_or(0);
  if min_slice_cap == 0 || max_total_bytes < u64::try_from(live_bytes).unwrap_or(u64::MAX) {
    return 1;
  }
  target
}

/// Builds one owned [`DecodeWorkItem`] from `specs[range]` with offsets rebased tightly into a
/// fresh contiguous `Vec<u8>` (zero dead-byte copy, zero shared references).
fn build_decode_work_item(
  source: &[u8],
  specs: &[DecodeChunkSpec],
  slice_cap: u64,
  step_copy: StepCopy,
) -> Option<DecodeWorkItem> {
  let total_bytes: usize = specs.iter().fold(0_usize, |acc, spec| {
    acc.saturating_add(usize::try_from(spec.end.saturating_sub(spec.start)).unwrap_or(0))
  });
  let mut data = Vec::new();
  data.try_reserve_exact(total_bytes).ok()?;
  let mut rebased = Vec::new();
  rebased.try_reserve_exact(specs.len()).ok()?;
  for &spec in specs {
    if spec.start == spec.end && !spec.is_chunk {
      rebased.push(DecodeChunkSpec {
        start: 0,
        end: 0,
        is_chunk: false,
        most: 0,
      });
      continue;
    }
    let start_in = usize::try_from(spec.start).ok()?;
    let end_in = usize::try_from(spec.end).ok()?;
    let Some(bytes) = source.get(start_in..end_in) else {
      // Preserve out-of-bounds spec so worker reports exact `DecodeRefused::Corrupt`.
      rebased.push(DecodeChunkSpec {
        start: u32::MAX,
        end: u32::MAX,
        is_chunk: spec.is_chunk,
        most: spec.most,
      });
      continue;
    };
    let out_start = u32::try_from(data.len()).ok()?;
    data.extend_from_slice(bytes);
    let out_end = u32::try_from(data.len()).ok()?;
    rebased.push(DecodeChunkSpec {
      start: out_start,
      end: out_end,
      is_chunk: spec.is_chunk,
      most: spec.most,
    });
  }
  Some(DecodeWorkItem {
    data,
    specs: rebased,
    max_total_bytes: slice_cap,
    step_copy,
  })
}

/// Partitions `batch.specs` into `slices` contiguous byte-weighted [`DecodeWorkItem`]s whose
/// cumulative `max_total_bytes` budgets never exceed `batch.max_total_bytes.min(u32::MAX)`.
fn partition_decode_batch(
  batch: &PendingDecodeBatch,
  slices: usize,
  live_bytes: usize,
) -> Option<Vec<DecodeWorkItem>> {
  let total_cap = batch.max_total_bytes.min(u64::from(u32::MAX));
  let target_bytes = live_bytes.checked_div(slices).unwrap_or(live_bytes).max(1);
  let mut items = Vec::with_capacity(slices);
  let mut start = 0_usize;
  let mut remaining_cap = total_cap;
  let mut remaining_bytes = live_bytes.max(1);
  while start < batch.specs.len() {
    let slices_left = slices.saturating_sub(items.len()).max(1);
    let (end, slice_bytes) = next_weighted_cut(&batch.specs, start, slices_left, target_bytes);
    let slice_cap = if slices_left == 1 || end >= batch.specs.len() {
      remaining_cap
    } else {
      let scaled = u128::from(remaining_cap)
        .saturating_mul(u128::try_from(slice_bytes.max(1)).unwrap_or(1))
        .checked_div(u128::try_from(remaining_bytes.max(1)).unwrap_or(1))
        .unwrap_or(0);
      u64::try_from(scaled)
        .unwrap_or(remaining_cap)
        .min(remaining_cap)
    };
    remaining_cap = remaining_cap.saturating_sub(slice_cap);
    remaining_bytes = remaining_bytes.saturating_sub(slice_bytes).max(1);
    let sub = batch.specs.get(start..end)?;
    items.push(build_decode_work_item(
      &batch.data,
      sub,
      slice_cap,
      batch.step_copy,
    )?);
    start = end;
  }
  Some(items)
}

/// Advances from `start` until cumulative stored bytes reach `target_bytes` (or takes the rest on
/// the final slice), always making at least 1 spec of progress.
fn next_weighted_cut(
  specs: &[DecodeChunkSpec],
  start: usize,
  slices_left: usize,
  target_bytes: usize,
) -> (usize, usize) {
  if slices_left <= 1 {
    let bytes = specs
      .get(start..)
      .unwrap_or_default()
      .iter()
      .fold(0_usize, |acc, s| {
        acc.saturating_add(usize::try_from(s.end.saturating_sub(s.start)).unwrap_or(0))
      });
    return (specs.len(), bytes);
  }
  let mut end = start;
  let mut bytes = 0_usize;
  let max_end = specs.len().saturating_sub(slices_left.saturating_sub(1));
  while end < max_end {
    let Some(spec) = specs.get(end) else {
      break;
    };
    let len = usize::try_from(spec.end.saturating_sub(spec.start)).unwrap_or(0);
    bytes = bytes.saturating_add(len);
    end = end.saturating_add(1);
    if bytes >= target_bytes {
      break;
    }
  }
  if end == start {
    end = start.saturating_add(1).min(specs.len());
  }
  (end, bytes)
}

/// Merges ordered parallel [`DecodedChunksSlice`] outputs into one [`DecodedChunkBatch`], shifting
/// every `Ready` range by its exact concatenated offset and preserving `original_data` if any item
/// deferred or hit retryable `PastAdmission`.
fn merge_decoded_slices(
  tag: slates_hg::serve::getbundle::DecodeBatchTag,
  slices: Vec<DecodedChunksSlice>,
  expected_specs: usize,
  original_data: Vec<u8>,
) -> DecodedChunkBatch {
  let total_plain: usize = slices
    .iter()
    .fold(0_usize, |acc, s| acc.saturating_add(s.data.len()));
  let mut merged_data = Vec::new();
  let reserved = merged_data.try_reserve_exact(total_plain).is_ok();
  let mut merged_results = Vec::with_capacity(expected_specs);
  let mut stats = DecodedBatchStats::default();
  let mut keep_stored = false;
  for slice in slices {
    stats.merge(slice.stats);
    let base_offset = u32::try_from(merged_data.len()).ok();
    let can_append = reserved
      && base_offset
        .and_then(|base| u32::try_from(slice.data.len()).ok()?.checked_add(base))
        .is_some();
    if can_append {
      let base = base_offset.unwrap_or(0);
      merged_data.extend_from_slice(&slice.data);
      append_shifted_outcomes(&mut merged_results, slice.results, base, &mut keep_stored);
    } else {
      keep_stored = true;
      for outcome in slice.results {
        match outcome {
          DecodedOutcome::Ready(_) | DecodedOutcome::Deferred => {
            merged_results.push(DecodedOutcome::Deferred);
          }
          DecodedOutcome::Refused(err) => merged_results.push(DecodedOutcome::Refused(err)),
        }
      }
    }
  }
  DecodedChunkBatch::from_parts(
    tag,
    merged_data,
    merged_results,
    stats,
    keep_stored.then_some(original_data),
  )
}

/// Appends `outcomes` into `dst`, shifting `Ready` byte ranges by `base` and setting `keep_stored`
/// when any outcome is `Deferred` or retryable `PastAdmission`.
fn append_shifted_outcomes(
  dst: &mut Vec<DecodedOutcome>,
  outcomes: Vec<DecodedOutcome>,
  base: u32,
  keep_stored: &mut bool,
) {
  for outcome in outcomes {
    match outcome {
      DecodedOutcome::Ready(range) => {
        if let (Some(start), Some(end)) =
          (range.start.checked_add(base), range.end.checked_add(base))
        {
          dst.push(DecodedOutcome::Ready(start..end));
        } else {
          *keep_stored = true;
          dst.push(DecodedOutcome::Deferred);
        }
      }
      DecodedOutcome::Deferred => {
        *keep_stored = true;
        dst.push(DecodedOutcome::Deferred);
      }
      DecodedOutcome::Refused(err) => {
        if matches!(
          err,
          slates_hg::revlog_chunk::DecodeRefused::PastAdmission(_)
        ) {
          *keep_stored = true;
        }
        dst.push(DecodedOutcome::Refused(err));
      }
    }
  }
}

/// Decodes one [`PendingDecodeBatch`] across all `BulkPool` helpers using per-worker reusable
/// [`SliceDecoder`]s (`W12-A2b`, R2, R4, R8), falling cleanly through inline [`decode_chunks_batch`]
/// when `workers == 0` or the batch is below one inline window.
pub(crate) async fn decode_batch_parallel(batch: PendingDecodeBatch) -> DecodedChunkBatch {
  decode_batch_with_workers(batch, crate::bulk_pool::worker_count()).await
}

/// Decodes `batch` targeting `workers` parallel slices (used by [`decode_batch_parallel`] and
/// deterministic parity tests comparing `workers = 0` vs `workers > 1`).
pub(crate) async fn decode_batch_with_workers(
  batch: PendingDecodeBatch,
  workers: usize,
) -> DecodedChunkBatch {
  let (live_chunks, live_bytes) = count_live_specs(&batch.specs);
  let slices = choose_decode_slices(workers, live_chunks, live_bytes, batch.max_total_bytes);
  if slices <= 1 {
    return decode_chunks_batch(batch);
  }
  let tag = batch.tag();
  let expected_specs = batch.specs.len();
  let Some(work_items) = partition_decode_batch(&batch, slices, live_bytes) else {
    return decode_chunks_batch(batch);
  };
  let original_data = batch.data;
  let outputs =
    crate::bulk_pool::run_batch_with_state::<DecodeWorkItem, DecodedChunksSlice, SliceDecoder, _>(
      work_items,
      |decoder, item| {
        decode_chunks_slice_with(
          decoder,
          &item.data,
          &item.specs,
          item.max_total_bytes,
          item.step_copy,
        )
      },
    )
    .await;
  let merged = merge_decoded_slices(tag, outputs, expected_specs, original_data);
  record_parallel_decoded_chunks(merged.stats.chunks);
  merged
}

/// Owned slice dispatched to one `BulkPool` helper for parallel single-stream RFC 1950 zlib.
struct ZlibWorkItem {
  level: i32,
  plain: Vec<u8>,
}

/// Result returned by one `BulkPool` helper for a parallel RFC 1951 raw-DEFLATE sync slice.
type ZlibWorkResult = Result<(Vec<u8>, u32, usize), EncodeRefusal>;

/// Stateful single-stream parallel RFC 1950 zlib encoder owned by `HgExchange` across turns when
/// `Engine::Zlib` (`level > 0`) is selected on a paced link (zero `Arc`, zero `unsafe`).
pub(crate) struct ParallelZlibStream {
  level: i32,
  header_sent: bool,
  adler: u32,
  plain_buf: Vec<u8>,
  inline_scratch: ZlibSliceCompressor,
}

impl ParallelZlibStream {
  /// Begins a single-stream parallel RFC 1950 zlib encoder at `level` (`1..=9`).
  pub(crate) fn new(level: i32) -> Self {
    Self {
      level,
      header_sent: false,
      adler: 1,
      plain_buf: Vec::new(),
      inline_scratch: ZlibSliceCompressor::default(),
    }
  }

  /// Mutable staging buffer for accumulating plain bytes before a parallel compression wave.
  pub(crate) fn plain_buf_mut(&mut self) -> &mut Vec<u8> {
    &mut self.plain_buf
  }

  /// Compresses accumulated `plain_buf` into `out` across `BulkPool` (or inline when `workers == 0`
  /// or small), appending the final empty `BFINAL = 1` block and combined Adler-32 when `done`.
  /// Returns `(compress_wall_ns, plain_bytes_compressed, wire_bytes_written)`.
  pub(crate) async fn flush_plain(
    &mut self,
    done: bool,
    out: &mut Vec<u8>,
  ) -> Result<(u64, u64, u64), Failed> {
    let started = slates_rt::futures::now_ns();
    let before_out = out.len();
    if !self.header_sent {
      let header =
        zlib_stream_header(self.level).map_err(|_| Failed(Status::INTERNAL_SERVER_ERROR))?;
      out.extend_from_slice(&header);
      self.header_sent = true;
    }
    let plain = core::mem::take(&mut self.plain_buf);
    let plain_len = u64::try_from(plain.len()).unwrap_or(u64::MAX);
    if !plain.is_empty() {
      self.compress_plain_into(&plain, out).await?;
    }
    let mut recycled = plain;
    recycled.clear();
    self.plain_buf = recycled;
    if done {
      out.extend_from_slice(&ZLIB_FINAL_BLOCK);
      out.extend_from_slice(&self.adler.to_be_bytes());
    }
    let elapsed = slates_rt::futures::now_ns().saturating_sub(started);
    let wire_delta = u64::try_from(out.len().saturating_sub(before_out)).unwrap_or(u64::MAX);
    Ok((elapsed, plain_len, wire_delta))
  }

  /// Compresses non-empty `plain` into `out` as one or more byte-aligned raw-DEFLATE sync slices
  /// and folds every slice's Adler-32 into `self.adler`.
  async fn compress_plain_into(&mut self, plain: &[u8], out: &mut Vec<u8>) -> Result<(), Failed> {
    let workers = crate::bulk_pool::worker_count();
    let slices = choose_zlib_slices(workers, plain.len());
    if slices <= 1 {
      let (compressed, slice_adler) =
        compress_zlib_sync_slice(&mut self.inline_scratch, self.level, plain)
          .map_err(|_| Failed(Status::INTERNAL_SERVER_ERROR))?;
      out.extend_from_slice(&compressed);
      self.adler = adler32_combine(self.adler, slice_adler, plain.len());
      return Ok(());
    }
    let chunk_size = plain.len().div_ceil(slices).max(1);
    let mut work = Vec::with_capacity(slices);
    for piece in plain.chunks(chunk_size) {
      work.push(ZlibWorkItem {
        level: self.level,
        plain: piece.to_vec(),
      });
    }
    let dispatched = u64::try_from(work.len()).unwrap_or(u64::MAX);
    let outputs = crate::bulk_pool::run_batch_with_state::<
      ZlibWorkItem,
      ZlibWorkResult,
      ZlibSliceCompressor,
      _,
    >(work, |scratch, item| {
      let len = item.plain.len();
      let (compressed, slice_adler) = compress_zlib_sync_slice(scratch, item.level, &item.plain)?;
      Ok((compressed, slice_adler, len))
    })
    .await;
    for result in outputs {
      let (compressed, slice_adler, slice_len) =
        result.map_err(|_| Failed(Status::INTERNAL_SERVER_ERROR))?;
      out.extend_from_slice(&compressed);
      self.adler = adler32_combine(self.adler, slice_adler, slice_len);
    }
    record_parallel_zlib_frames(dispatched);
    Ok(())
  }
}

/// Decides how many parallel raw-DEFLATE sync slices to split `plain_len` bytes across (`1` when
/// `workers <= 1` or smaller than `2 x MIN_PARALLEL_ZLIB_SLICE_BYTES`).
fn choose_zlib_slices(workers: usize, plain_len: usize) -> usize {
  if workers <= 1 || plain_len < MIN_PARALLEL_ZLIB_SLICE_BYTES.saturating_mul(2) {
    return 1;
  }
  let by_size = plain_len
    .checked_div(MIN_PARALLEL_ZLIB_SLICE_BYTES)
    .unwrap_or(1)
    .max(1);
  workers.min(by_size)
}
