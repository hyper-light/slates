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
//! - **R3 & R4 (exact `ShardBudget` admission & hostile-input safety):** Every parallel decode and
//!   parallel zlib staging/output buffer is reserved against the live `ShardBudget` via an RAII
//!   [`ParallelBudgetGuard`] BEFORE allocating and released unconditionally in `Drop` (including
//!   errors and `ClientGone` cancellation). Parallel chunk decoding partitions
//!   `batch.max_total_bytes` so the sum of decoded output across all helpers can never exceed the
//!   caller's admitted ceiling, preserves per-chunk `DecodeRefused` / forged-FCS / out-of-bounds
//!   guards identically to serial decoding, keeps decoded slices zero-copy via
//!   [`DecodedChunkBatch::from_slices`], and drops `original_data` immediately when no item defers.
//! - **R8 (one unified path):** When `crate::bulk_pool::worker_count() == 0` or a batch is below
//!   one inline revlog window, both decoders and compressors fall cleanly through the inline path
//!   producing identical results.

use core::cell::Cell;

use slates_hg::compression::EncodeRefusal;
use slates_hg::render::StepCopy;
use slates_hg::revlog_chunk::DecodeRefused;
use slates_hg::serve::getbundle::{
  DecodeChunkSpec, DecodedBatchStats, DecodedChunkBatch, DecodedChunksSlice, DecodedOutcome,
  PendingDecodeBatch, SliceDecoder, decode_chunks_batch, decode_chunks_slice_with,
};
use slates_hg::serve::http::{
  ZLIB_FINAL_BLOCK, ZlibSliceCompressor, adler32_combine, compress_zlib_sync_slice,
  parallel_zlib_bound, zlib_stream_header,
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

/// Derived: minimum compressed chunk batch size in `slates_mem::large::floor()` slabs when
/// `BulkPool` has 0 helpers (`2` slabs, matching `STREAM_CHUNK_BATCH_SLABS`; R3, R8).
const INLINE_GETBUNDLE_BATCH_SLABS: u64 = 2;

/// Derived: inline revlog windows targeted per active `BulkPool` helper when sizing a compressed
/// `getbundle` chunk batch (`2` windows = 256 KiB compressed/helper, matching `INBOX_SLOTS = 2`
/// double buffering so every helper receives a multi-chunk slice while total batch stays bounded;
/// R3).
const INLINE_WINDOWS_PER_HELPER: u64 = 2;

/// Format: RFC 1950 §2.2 maximum DEFLATE sliding window (32 KiB). Also bounds the largest single
/// raw-DEFLATE slice compressed synchronously on a shard thread before offloading to `BulkPool`
/// (keeps worst-case Shard-0 inline zlib well below `STEP_QUANTUM_CEILING_NS`; R3, R9).
const RFC1950_ZLIB_WINDOW_BYTES: usize = 1 << 15;

/// Derived: minimum compressed bytes per parallel chunk-decode slice (half of Mercurial's 128 KiB
/// inline revlog window = 64 KiB, avoiding channel dispatch overhead on tiny incremental pulls; R3).
const MIN_PARALLEL_DECODE_SLICE_BYTES: u64 = slates_hg::revlog_chunk::MAX_INLINE_DATA / 2;

/// Derived: minimum per-worker decoded output cap (`2 x MAX_INLINE_DATA` = 256 KiB) so high-worker
/// hosts under tight `turn_room` clamp slice count instead of handing workers sub-chunk caps that
/// defer every large revision and cause O(N^2) re-dispatch (R3, R4).
const MIN_DECODE_SLICE_CAP_BYTES: u64 = slates_hg::revlog_chunk::MAX_INLINE_DATA * 2;

/// Derived: concurrent buffer factor for one parallel RFC 1950 zlib turn (`plain + work +
/// compressed + out = 4` concurrent copies/buffers in the worst case), so clamping `target` to
/// `turn_room / ZLIB_PIPELINE_BUFFER_FACTOR` guarantees peak turn RAM never exceeds `turn_room`
/// (R3, R4).
const ZLIB_PIPELINE_BUFFER_FACTOR: u64 = 4;

/// Shape: minimum slice count required for multi-worker parallel fan-out (`2` slices).
const MIN_PARALLEL_SLICES: usize = 2;

/// Format: RFC 1950 §2.2 zlib stream header length (`CMF + FLG = 2` bytes).
const ZLIB_HEADER_BYTES: usize = 2;

/// Format: RFC 1950 §2.2 trailing big-endian Adler-32 checksum length (`4` bytes).
const ZLIB_ADLER32_BYTES: usize = 4;

/// Derived: concurrent compressed output buffers live simultaneously during
/// [`run_zlib_work_on_pool`] (`ready` worker outputs + destination `out` buffer = `2`; R3, R4).
const ZLIB_OUTPUT_CONCURRENT_COPIES: u64 = 2;

/// Shape: low bit width reserved for the thread-local [`crate::state`] incarnation generation
/// inside a packed `(shard, generation)` owner token (upper `16` bits hold
/// `ShardState::shard: u16`; R3).
const OWNER_GEN_BITS: u32 = 48;

/// Format: bit mask isolating the 48-bit generation field inside a packed `(shard, generation)`
/// owner token.
const OWNER_GEN_MASK: u64 = (1_u64 << OWNER_GEN_BITS) - 1;

/// Derived: minimum plain bytes per parallel raw-DEFLATE sync slice (Mercurial's 128 KiB inline
/// revlog window `MAX_INLINE_DATA` = 4 x RFC 1950 32 KiB sliding window, so each helper fills its
/// full DEFLATE history window with negligible ratio loss; R3).
fn min_parallel_zlib_slice_bytes() -> usize {
  usize::try_from(slates_hg::revlog_chunk::MAX_INLINE_DATA).unwrap_or(RFC1950_ZLIB_WINDOW_BYTES)
}

/// Derived: minimum plain bytes required for multi-worker parallel RFC 1950 zlib fan-out
/// (`2 x min_parallel_zlib_slice_bytes()` = `256 KiB`; R3).
pub(crate) fn parallel_zlib_min_wave_bytes() -> usize {
  min_parallel_zlib_slice_bytes().saturating_mul(MIN_PARALLEL_SLICES)
}

std::thread_local! {
  /// Thread-local non-vacuity count of revlog chunks decoded across parallel `BulkPool` slices.
  static PARALLEL_DECODED_CHUNKS: Cell<u64> = const { Cell::new(0) };
  /// Thread-local non-vacuity count of `BulkPool` decode batch dispatches.
  static PARALLEL_DECODE_DISPATCHES: Cell<u64> = const { Cell::new(0) };
  /// Thread-local non-vacuity count of single-core zstd cold probes avoided on paced links.
  static SINGLE_CORE_PROBE_AVOIDED: Cell<u64> = const { Cell::new(0) };
  /// Thread-local non-vacuity count of parallel RFC 1950 zlib sync slices compressed on `BulkPool`.
  static PARALLEL_ZLIB_FRAMES: Cell<u64> = const { Cell::new(0) };
  /// Thread-local non-vacuity count of Shard-0 `split_plain_into_work` multi-slice memcpy splits.
  #[cfg(test)]
  static SPLIT_PLAIN_COPIES: Cell<u64> = const { Cell::new(0) };
  /// Deferred `ShardBudget` releases `(owner_token, bytes)` queued when a live
  /// [`DecodedChunkBatch`] or [`ParallelBudgetGuard`] drops inside an active `RefCell<ShardState>`
  /// borrow (e.g. `ServedViews::lend_held`), bound to the active `(shard, generation)` incarnation
  /// so stale bytes across `state::take()` / `state::install()` can never corrupt a replacement
  /// shard (R2, R4).
  static DEFERRED_BUDGET_RELEASE: Cell<(u64, u64)> = const { Cell::new((0, 0)) };
}

/// Non-vacuity counter: total revlog chunks decoded across `BulkPool` on this thread.
#[cfg(test)]
pub(crate) fn parallel_decoded_chunks() -> u64 {
  PARALLEL_DECODED_CHUNKS.with(Cell::get)
}

/// Non-vacuity counter: total `BulkPool` decode batch dispatches on this thread.
#[cfg(test)]
pub(crate) fn parallel_decode_dispatches() -> u64 {
  PARALLEL_DECODE_DISPATCHES.with(Cell::get)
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

/// Non-vacuity counter: total Shard-0 `split_plain_into_work` multi-slice copies on this thread.
#[cfg(test)]
pub(crate) fn split_plain_copies() -> u64 {
  SPLIT_PLAIN_COPIES.with(Cell::get)
}

/// Records `chunks` parallel-decoded revlog chunks on this thread and shard telemetry.
fn record_parallel_decoded_chunks(chunks: u64) {
  PARALLEL_DECODE_DISPATCHES.with(|c| c.set(c.get().saturating_add(1)));
  if chunks == 0 {
    return;
  }
  PARALLEL_DECODED_CHUNKS.with(|c| c.set(c.get().saturating_add(chunks)));
  let _ =
    crate::state::with_state_counted(|state| state.count(HG_GETBUNDLE_PARALLEL_CHUNKS, chunks));
}

/// Records one avoided single-core zstd cold probe on this thread and shard telemetry.
pub(crate) fn record_single_core_probe_avoided() {
  SINGLE_CORE_PROBE_AVOIDED.with(|c| c.set(c.get().saturating_add(1)));
  let _ =
    crate::state::with_state_counted(|state| state.count(HG_ZSTD_SINGLE_CORE_PROBE_AVOIDED, 1));
}

/// Records `frames` parallel RFC 1950 zlib slices compressed on this thread and shard telemetry.
fn record_parallel_zlib_frames(frames: u64) {
  if frames == 0 {
    return;
  }
  PARALLEL_ZLIB_FRAMES.with(|c| c.set(c.get().saturating_add(frames)));
  let _ = crate::state::with_state_counted(|state| state.count(HG_PARALLEL_ZLIB_FRAMES, frames));
}

/// Normalizes `generation` into a non-zero 48-bit field (`0` is reserved for unowned tokens).
fn normalize_generation_bits(generation: u64) -> u64 {
  let low = generation & OWNER_GEN_MASK;
  if low == 0 { 1 } else { low }
}

/// Packs `(shard, generation)` into a non-zero `u64` owner token (`0` represents no owner).
fn pack_owner(shard: u16, generation: u64) -> u64 {
  (u64::from(shard) << OWNER_GEN_BITS) | normalize_generation_bits(generation)
}

/// Extracts the 48-bit generation field from a packed `(shard, generation)` owner token.
fn owner_generation_bits(token: u64) -> u64 {
  token & OWNER_GEN_MASK
}

/// Returns the active packed `(shard, generation)` owner token for `state`, or `None` when no
/// incarnation is active or TLS is tearing down.
fn current_owner_token(state: &crate::state::ShardState) -> Option<u64> {
  let generation = crate::state::current_generation()?;
  Some(pack_owner(state.shard, generation))
}

/// Clears `DEFERRED_BUDGET_RELEASE` safely without panicking during TLS teardown.
fn clear_deferred_budget_release() {
  let _ = DEFERRED_BUDGET_RELEASE.try_with(|c| c.set((0, 0)));
}

/// Takes any deferred bytes belonging strictly to `expected_owner`, discarding stale entries from
/// dead shards or prior state incarnations (never panics during TLS teardown).
fn take_deferred_budget_for(expected_owner: u64) -> u64 {
  DEFERRED_BUDGET_RELEASE
    .try_with(|c| {
      let (token, pending) = c.replace((0, 0));
      if token == expected_owner { pending } else { 0 }
    })
    .unwrap_or(0)
}

/// Queues `bytes` for `owner` when `ShardState` is currently borrowed on this thread, clearing
/// stale entries whenever the state incarnation mismatches (never panics during TLS teardown).
fn defer_budget_release(owner: u64, bytes: u64) {
  if owner == 0 || bytes == 0 {
    return;
  }
  let Some(active_gen) = crate::state::current_generation() else {
    clear_deferred_budget_release();
    return;
  };
  let active_bits = normalize_generation_bits(active_gen);
  if owner_generation_bits(owner) != active_bits {
    let _ = DEFERRED_BUDGET_RELEASE.try_with(|c| {
      let (prev_token, _) = c.get();
      if owner_generation_bits(prev_token) != active_bits {
        c.set((0, 0));
      }
    });
    return;
  }
  let _ = DEFERRED_BUDGET_RELEASE.try_with(|c| {
    let (prev_token, prev_bytes) = c.get();
    if prev_token == owner {
      c.set((owner, prev_bytes.saturating_add(bytes)));
    } else if owner_generation_bits(prev_token) != active_bits || prev_bytes == 0 {
      c.set((owner, bytes));
    }
  });
}

/// Releases `bytes` charged to `owner` back to the live `ShardBudget`, deferring into
/// `DEFERRED_BUDGET_RELEASE` on `StateAccess::Borrowed` and acting as a clean no-op shutdown path
/// (clearing stale deferred releases) on `Absent` / `Fenced` / `Retention` or owner mismatch.
fn release_budget_for_owner(owner: u64, bytes: u64) {
  if owner == 0 || bytes == 0 {
    return;
  }
  match crate::state::try_with_state(|state| {
    let Some(current) = current_owner_token(state) else {
      clear_deferred_budget_release();
      return;
    };
    let pending = take_deferred_budget_for(current);
    let direct = if owner == current { bytes } else { 0 };
    let total = direct.saturating_add(pending);
    if total > 0 {
      state
        .store
        .budget
        .release(slates_mem::budget::Reservation { bytes: total });
    }
  }) {
    Ok(()) => {}
    Err(crate::state::StateAccess::Borrowed) => {
      defer_budget_release(owner, bytes);
    }
    Err(
      crate::state::StateAccess::Absent
      | crate::state::StateAccess::Fenced
      | crate::state::StateAccess::Retention(_),
    ) => {
      clear_deferred_budget_release();
    }
  }
}

/// Releases `bytes` owned by `owner` back to the shard's `ShardBudget` when a live
/// [`DecodedChunkBatch`] drops, deferring into `DEFERRED_BUDGET_RELEASE` if `ShardState` is
/// borrowed and treating fenced/absent/cross-incarnation drops as clean no-ops (R2, R4).
fn release_decoded_batch_budget(owner: u64, bytes: u64) {
  release_budget_for_owner(owner, bytes);
}

/// Flushes any `ShardBudget` releases deferred while `ShardState` was borrowed inside `lend_held`,
/// discarding stale entries across `state::take()` / `state::install()` and never panicking on
/// fenced/absent/retention shards.
pub(crate) fn drain_deferred_budget_releases() {
  let pending = DEFERRED_BUDGET_RELEASE
    .try_with(Cell::get)
    .map_or(0, |(_, bytes)| bytes);
  if pending == 0 {
    return;
  }
  match crate::state::try_with_state(|state| {
    let Some(current) = current_owner_token(state) else {
      clear_deferred_budget_release();
      return;
    };
    let to_release = take_deferred_budget_for(current);
    if to_release > 0 {
      state
        .store
        .budget
        .release(slates_mem::budget::Reservation { bytes: to_release });
    }
  }) {
    Ok(()) | Err(crate::state::StateAccess::Borrowed) => {}
    Err(
      crate::state::StateAccess::Absent
      | crate::state::StateAccess::Fenced
      | crate::state::StateAccess::Retention(_),
    ) => {
      clear_deferred_budget_release();
    }
  }
}

/// `!Send + !Sync` RAII reservation charging transient parallel decode / zlib staging and output
/// memory against the live `ShardBudget` before allocation, bound to the owning `(shard,
/// generation)` incarnation and releasing cleanly in `Drop` without panicking on borrowed,
/// fenced, absent, or replaced shards (matches `BulkRecorder` / `BulkLease` discipline; R2, R4).
#[derive(Debug, Default)]
pub(crate) struct ParallelBudgetGuard {
  bytes: u64,
  owner: Option<(u16, u64)>,
  _not_send: core::marker::PhantomData<*const ()>,
}

impl ParallelBudgetGuard {
  /// Charges `bytes` against `ShardBudget` when on a shard thread (`Ok(0)` only on
  /// `StateAccess::Absent` in off-shard unit tests; refuses on `Borrowed`/`Fenced`/`Retention` or
  /// budget exhaustion so uncharged memory never slips through).
  pub(crate) fn reserve(bytes: u64) -> Result<Self, ()> {
    if bytes == 0 {
      return Ok(Self::default());
    }
    match crate::state::try_with_state(|state| {
      let Some(generation) = crate::state::current_generation() else {
        clear_deferred_budget_release();
        return Err(());
      };
      let current = pack_owner(state.shard, generation);
      let pending = take_deferred_budget_for(current);
      if pending > 0 {
        state
          .store
          .budget
          .release(slates_mem::budget::Reservation { bytes: pending });
      }
      state
        .store
        .grow(bytes)
        .map(|_| (state.shard, generation))
        .map_err(|_| ())
    }) {
      Ok(Ok((shard, generation))) => Ok(Self {
        bytes,
        owner: Some((shard, generation)),
        _not_send: core::marker::PhantomData,
      }),
      Ok(Err(()))
      | Err(
        crate::state::StateAccess::Borrowed
        | crate::state::StateAccess::Fenced
        | crate::state::StateAccess::Retention(_),
      ) => Err(()),
      Err(crate::state::StateAccess::Absent) => {
        clear_deferred_budget_release();
        Ok(Self::default())
      }
    }
  }

  /// Incrementally charges `delta` additional bytes against `ShardBudget`.
  pub(crate) fn grow(&mut self, delta: u64) -> Result<(), ()> {
    if delta == 0 {
      return Ok(());
    }
    let mut extra = Self::reserve(delta)?;
    self.absorb(&mut extra);
    Ok(())
  }

  /// Bytes currently charged in this guard (`0` off-shard).
  pub(crate) fn held(&self) -> u64 {
    self.bytes
  }

  /// Transfers all held bytes from `other` into `self` without touching `ShardBudget` when both
  /// share the same `(shard, generation)` incarnation.
  fn absorb(&mut self, other: &mut Self) {
    let moved = core::mem::take(&mut other.bytes);
    let other_owner = other.owner.take();
    if moved == 0 {
      return;
    }
    match (self.owner, other_owner) {
      (None, Some(owner)) => {
        self.owner = Some(owner);
        self.bytes = self.bytes.saturating_add(moved);
      }
      (Some(mine), Some(theirs)) if mine == theirs => {
        self.bytes = self.bytes.saturating_add(moved);
      }
      (Some(mine), Some(theirs)) => {
        let old_bytes = core::mem::replace(&mut self.bytes, moved);
        self.owner = Some(theirs);
        release_budget_for_owner(pack_owner(mine.0, mine.1), old_bytes);
      }
      (_, None) => {}
    }
  }

  /// Releases up to `amount` held bytes back to `ShardBudget` (deferring safely if borrowed).
  fn release_bytes(&mut self, amount: u64) {
    let to_release = amount.min(self.bytes);
    if to_release == 0 {
      return;
    }
    self.bytes = self.bytes.saturating_sub(to_release);
    let owner = if self.bytes == 0 {
      self.owner.take()
    } else {
      self.owner
    };
    if let Some((shard, generation)) = owner {
      release_budget_for_owner(pack_owner(shard, generation), to_release);
    }
  }

  /// Releases any excess above `keep` and detaches the remaining `(owner_token, <= keep)` bytes so
  /// ownership transfers cleanly to a [`DecodedChunkBatch`] drop hook.
  fn into_detached_keep(mut self, keep: u64) -> Option<(u64, u64)> {
    let excess = self.bytes.saturating_sub(keep);
    if excess > 0 {
      self.release_bytes(excess);
    }
    let kept = core::mem::take(&mut self.bytes);
    let (shard, generation) = self.owner.take()?;
    (kept > 0).then_some((pack_owner(shard, generation), kept))
  }

  /// Releases all held bytes back to `ShardBudget` (deferring safely if borrowed, clean no-op on
  /// fenced/absent/replaced shards).
  fn release_all(&mut self) {
    let to_release = core::mem::take(&mut self.bytes);
    let owner = self.owner.take();
    if to_release == 0 {
      return;
    }
    if let Some((shard, generation)) = owner {
      release_budget_for_owner(pack_owner(shard, generation), to_release);
    }
  }
}

impl Drop for ParallelBudgetGuard {
  fn drop(&mut self) {
    self.release_all();
  }
}

/// Derived: compressed revlog chunk batch cap for Mercurial `getbundle` pipelining. Scales with
/// active `BulkPool` workers (`workers * 2 * MAX_INLINE_DATA`, rounded up to
/// `slates_mem::large::floor()` slabs) and falls back to `INLINE_GETBUNDLE_BATCH_SLABS` slabs when
/// `workers == 0` (R3, R8).
pub(crate) fn getbundle_chunk_batch_bytes() -> u64 {
  let floor = u64::try_from(slates_mem::large::floor())
    .unwrap_or(u64::MAX)
    .max(1);
  let inline_cap = floor.saturating_mul(INLINE_GETBUNDLE_BATCH_SLABS).max(1);
  let workers = u64::try_from(crate::bulk_pool::worker_count()).unwrap_or(0);
  if workers == 0 {
    return inline_cap;
  }
  let target = slates_hg::revlog_chunk::MAX_INLINE_DATA
    .saturating_mul(INLINE_WINDOWS_PER_HELPER)
    .saturating_mul(workers);
  let slabs = target.div_ceil(floor).max(INLINE_GETBUNDLE_BATCH_SLABS);
  floor.saturating_mul(slabs).max(inline_cap)
}

/// Derived: target plain buffer window accumulated before running one parallel RFC 1950 zlib wave
/// (`min_parallel_zlib_slice_bytes() x max(1, workers)`), clamped strictly within
/// `turn_room / ZLIB_PIPELINE_BUFFER_FACTOR` (with a 1-byte floor) so staging, worker, compressed,
/// and output buffers stay inside `turn_room` and small rooms fall cleanly through single-slice
/// compression (R3, R4, R8).
pub(crate) fn parallel_zlib_turn_target(turn_room: u64, workers: usize) -> usize {
  let cap = usize::try_from(turn_room / ZLIB_PIPELINE_BUFFER_FACTOR)
    .unwrap_or(usize::MAX)
    .max(1);
  min_parallel_zlib_slice_bytes()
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

/// Returns the in-bounds stored byte length of `spec` inside `source` (`0` for out-of-bounds or
/// inverted ranges so malformed specs never inflate `ShardBudget` reservations or allocations).
fn spec_in_bounds_len(source: &[u8], spec: &DecodeChunkSpec) -> usize {
  let (Ok(start), Ok(end)) = (usize::try_from(spec.start), usize::try_from(spec.end)) else {
    return 0;
  };
  source.get(start..end).map_or(0, <[u8]>::len)
}

/// Counts live specs (including malformed OOB/inverted specs so workers still report
/// [`DecodeRefused::Corrupt`]) and total in-bounds live stored bytes in `specs`.
fn count_live_specs(source: &[u8], specs: &[DecodeChunkSpec]) -> (usize, usize) {
  let mut live_chunks = 0_usize;
  let mut live_bytes = 0_usize;
  for spec in specs {
    if spec.start == 0 && spec.end == 0 && !spec.is_chunk {
      continue;
    }
    live_chunks = live_chunks.saturating_add(1);
    live_bytes = live_bytes.saturating_add(spec_in_bounds_len(source, spec));
  }
  (live_chunks, live_bytes)
}

/// Decides how many parallel sub-slices to split `batch` into (`1` selects single-item offload or
/// direct inline decoding). Clamps slice count so every helper receives at least
/// [`MIN_DECODE_SLICE_CAP_BYTES`] of output budget, avoiding zero-progress deferral thrashing.
fn choose_decode_slices(
  workers: usize,
  live_chunks: usize,
  live_bytes: usize,
  max_total_bytes: u64,
) -> usize {
  let min_slice = usize::try_from(MIN_PARALLEL_DECODE_SLICE_BYTES).unwrap_or(usize::MAX);
  if workers <= 1 || live_chunks < MIN_PARALLEL_SLICES || live_bytes < min_slice {
    return 1;
  }
  if max_total_bytes < u64::try_from(live_bytes).unwrap_or(u64::MAX) {
    return 1;
  }
  let by_bytes = live_bytes.checked_div(min_slice).unwrap_or(1).max(1);
  let by_budget = usize::try_from(max_total_bytes / MIN_DECODE_SLICE_CAP_BYTES)
    .unwrap_or(usize::MAX)
    .max(1);
  workers.min(live_chunks).min(by_bytes).min(by_budget).max(1)
}

/// Builds one owned [`DecodeWorkItem`] from `specs` with offsets rebased tightly into a fresh
/// contiguous `Vec<u8>` (zero dead-byte copy, zero shared references). Preserves out-of-bounds and
/// inverted specs as inverted sentinels (`u32::MAX..0`) so workers report exact
/// [`DecodeRefused::Corrupt`] identically to serial decoding.
fn build_decode_work_item(
  source: &[u8],
  specs: &[DecodeChunkSpec],
  slice_cap: u64,
  step_copy: StepCopy,
) -> Option<DecodeWorkItem> {
  let total_bytes: usize = specs.iter().fold(0_usize, |acc, spec| {
    acc.saturating_add(spec_in_bounds_len(source, spec))
  });
  let mut data = Vec::new();
  data.try_reserve_exact(total_bytes).ok()?;
  let mut rebased = Vec::new();
  rebased.try_reserve_exact(specs.len()).ok()?;
  for &spec in specs {
    if spec.start == 0 && spec.end == 0 && !spec.is_chunk {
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
      // Inverted sentinel (`start > end`) forces `slice_spec_stored -> None -> Corrupt` for any
      // `data.len()` and both `is_chunk: false` and `is_chunk: true`.
      rebased.push(DecodeChunkSpec {
        start: u32::MAX,
        end: 0,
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
  let mut items = Vec::new();
  items.try_reserve_exact(slices).ok()?;
  let mut start = 0_usize;
  let mut remaining_cap = total_cap;
  let mut remaining_bytes = live_bytes.max(1);
  while start < batch.specs.len() {
    let slices_left = slices.saturating_sub(items.len()).max(1);
    let (end, slice_bytes) =
      next_weighted_cut(&batch.data, &batch.specs, start, slices_left, target_bytes);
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

/// Advances from `start` until cumulative in-bounds stored bytes reach `target_bytes` (or takes
/// the rest on the final slice), always making at least 1 spec of progress.
fn next_weighted_cut(
  source: &[u8],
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
        acc.saturating_add(spec_in_bounds_len(source, s))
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
    let len = spec_in_bounds_len(source, spec);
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

/// Returns whether any outcome across `slices` requires preserving `original_data` for fallback
/// inline retry (`Deferred` or retryable `DecodeRefused::PastAdmission`).
fn slices_need_stored_data(slices: &[DecodedChunksSlice]) -> bool {
  slices.iter().any(|slice| {
    slice.results.iter().any(|outcome| {
      matches!(
        outcome,
        DecodedOutcome::Deferred | DecodedOutcome::Refused(DecodeRefused::PastAdmission(_))
      )
    })
  })
}

/// Returns an all-`Deferred` [`DecodedChunkBatch`] preserving `batch.data` intact when
/// `ShardBudget` or fallible allocation refuses parallel scratch memory.
fn defer_whole_batch(batch: PendingDecodeBatch) -> DecodedChunkBatch {
  let tag = batch.tag();
  let mut results = Vec::new();
  if results.try_reserve_exact(batch.specs.len()).is_ok() {
    results.resize_with(batch.specs.len(), || DecodedOutcome::Deferred);
  }
  DecodedChunkBatch::from_parts(
    tag,
    Vec::new(),
    results,
    DecodedBatchStats::default(),
    Some(batch.data),
  )
}

/// Settles `budget` down to `merged`'s live decoded plain bytes and attaches a drop-time release
/// hook so live decoded `Vec<u8>`s remain charged in `ShardBudget` across turns and awaits until
/// consumed or dropped (R4, R2).
fn attach_decoded_budget(
  merged: DecodedChunkBatch,
  budget: ParallelBudgetGuard,
) -> DecodedChunkBatch {
  let live = u64::try_from(merged.plain_bytes_len()).unwrap_or(u64::MAX);
  match budget.into_detached_keep(live) {
    Some((owner, keep)) => merged.with_release(owner, keep, release_decoded_batch_budget),
    None => merged,
  }
}

/// Offloads a single large revlog batch (`live_bytes > step_copy.bytes`, `slices == 1`) onto one
/// `BulkPool` helper without copying `batch.data`, preserving `original_data` only if deferred
/// and keeping live decoded plain bytes charged to `ShardBudget` until dropped.
async fn offload_single_decode_batch(batch: PendingDecodeBatch) -> DecodedChunkBatch {
  let tag = batch.tag();
  let reserve_bytes = batch.max_total_bytes.min(u64::from(u32::MAX));
  let Ok(budget) = ParallelBudgetGuard::reserve(reserve_bytes) else {
    return defer_whole_batch(batch);
  };
  let item = DecodeWorkItem {
    data: batch.data,
    specs: batch.specs,
    max_total_bytes: reserve_bytes,
    step_copy: batch.step_copy,
  };
  let outputs = crate::bulk_pool::run_batch_with_state::<
    DecodeWorkItem,
    (DecodedChunksSlice, Vec<u8>),
    SliceDecoder,
    _,
  >(vec![item], |decoder, work| {
    let slice = decode_chunks_slice_with(
      decoder,
      &work.data,
      &work.specs,
      work.max_total_bytes,
      work.step_copy,
    );
    (slice, work.data)
  })
  .await;
  let mut slices = Vec::new();
  let mut original_data = Vec::new();
  for (slice, data) in outputs {
    slices.push(slice);
    original_data = data;
  }
  let keep_stored = slices_need_stored_data(&slices);
  if !keep_stored {
    drop(original_data);
    original_data = Vec::new();
  }
  let merged = DecodedChunkBatch::from_slices(tag, slices, keep_stored.then_some(original_data));
  record_parallel_decoded_chunks(merged.stats.chunks);
  attach_decoded_budget(merged, budget)
}

/// Decodes one [`PendingDecodeBatch`] across all `BulkPool` helpers using per-worker reusable
/// [`SliceDecoder`]s (`W12-A2b`, R2, R4, R8), offloading single large chunks (`> step_copy.bytes`)
/// to 1 helper when workers are available and falling cleanly through inline
/// [`decode_chunks_batch`] when `workers == 0` or the batch is small.
pub(crate) async fn decode_batch_parallel(batch: PendingDecodeBatch) -> DecodedChunkBatch {
  decode_batch_with_workers(batch, crate::bulk_pool::worker_count()).await
}

/// Decodes `batch` targeting `workers` parallel slices (used by [`decode_batch_parallel`] and
/// deterministic parity tests comparing `workers = 0` vs `workers > 1`), keeping live decoded
/// buffers charged against `ShardBudget` until the returned [`DecodedChunkBatch`] drops.
pub(crate) async fn decode_batch_with_workers(
  batch: PendingDecodeBatch,
  workers: usize,
) -> DecodedChunkBatch {
  let (live_chunks, live_bytes) = count_live_specs(&batch.data, &batch.specs);
  let slices = choose_decode_slices(workers, live_chunks, live_bytes, batch.max_total_bytes);
  let live_bytes_u64 = u64::try_from(live_bytes).unwrap_or(u64::MAX);
  let output_cap = batch.max_total_bytes.min(u64::from(u32::MAX));
  if slices <= 1 {
    if workers >= 1 && live_chunks >= 1 && live_bytes_u64 > batch.step_copy.bytes {
      return offload_single_decode_batch(batch).await;
    }
    let Ok(budget) = ParallelBudgetGuard::reserve(output_cap) else {
      return defer_whole_batch(batch);
    };
    return attach_decoded_budget(decode_chunks_batch(batch), budget);
  }
  let reserve_bytes = live_bytes_u64.saturating_add(output_cap);
  let Ok(budget) = ParallelBudgetGuard::reserve(reserve_bytes) else {
    return defer_whole_batch(batch);
  };
  let tag = batch.tag();
  let Some(work_items) = partition_decode_batch(&batch, slices, live_bytes) else {
    return defer_whole_batch(batch);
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
  let keep_stored = slices_need_stored_data(&outputs);
  let stored = if keep_stored {
    Some(original_data)
  } else {
    drop(original_data);
    None
  };
  let merged = DecodedChunkBatch::from_slices(tag, outputs, stored);
  record_parallel_decoded_chunks(merged.stats.chunks);
  attach_decoded_budget(merged, budget)
}

/// Owned slice dispatched to one `BulkPool` helper for parallel single-stream RFC 1950 zlib.
struct ZlibWorkItem {
  level: i32,
  plain: Vec<u8>,
}

/// Result returned by one `BulkPool` helper for a parallel RFC 1951 raw-DEFLATE sync slice.
type ZlibWorkResult = Result<(Vec<u8>, u32, usize), EncodeRefusal>;

/// Measured outcome of one [`ParallelZlibStream::flush_plain`] wave.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ZlibFlushReport {
  /// Wall-clock nanoseconds spent compressing this wave.
  pub(crate) elapsed_ns: u64,
  /// Uncompressed input bytes compressed.
  pub(crate) plain_bytes: u64,
  /// Compressed wire bytes appended to `out`.
  pub(crate) wire_bytes: u64,
  /// `true` strictly when `>= 2` slices compressed in parallel across `BulkPool` (false for inline
  /// or single-slice offload so single-core timings never poison parallel `Engine::Zlib` stats).
  pub(crate) used_parallel: bool,
}

/// How a [`ZlibFlushReport`] wave should update `CompressionLearner`'s live `Engine::Zlib` stats.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ZlibWaveLearn {
  /// Skip learning (empty wave, or short `< 256 KiB` single-slice stream / EOF tail on a
  /// wide-room multi-worker host).
  Skip,
  /// Update both `encode_ns` and compression ratio (`report.used_parallel`, or `workers <= 1`, or
  /// permanently tight `request_room` where parallel fan-out is structurally unavailable).
  Full,
  /// Update empirical compression ratio only (preserving the shard's parallel `encode_ns` rate)
  /// when a multi-worker wide-`request_room` shard ran single-slice because transient
  /// `effective_turn_room()` dipped below `1 MiB` (e.g. a concurrent-clone spike or tight
  /// `fetch_turn` room), so incompressible streams still learn ratio `~1.0` without poisoning
  /// shard-wide `CompressionLearner` with single-core CPU timings (R4, R8, Blocker #6, P3-1).
  RatioOnly,
}

/// Classifies how a [`ZlibFlushReport`] wave should update `CompressionLearner`'s `Engine::Zlib`
/// stats given host `workers`, the current turn's `turn_target`, and the permanent
/// `request_target` derived from `self.request_room`.
pub(crate) fn classify_zlib_wave_learn(
  report: ZlibFlushReport,
  workers: usize,
  turn_target: usize,
  request_target: usize,
) -> ZlibWaveLearn {
  if report.plain_bytes == 0 {
    return ZlibWaveLearn::Skip;
  }
  let min_wave = parallel_zlib_min_wave_bytes();
  if report.used_parallel || workers < MIN_PARALLEL_SLICES || request_target < min_wave {
    return ZlibWaveLearn::Full;
  }
  if turn_target < min_wave {
    return ZlibWaveLearn::RatioOnly;
  }
  ZlibWaveLearn::Skip
}

/// Derived: pre-reserved staging headroom before entering `stores.lend_held` in `step_plain_turn`
/// (`remaining_to_target`, floored at `min(min_parallel_zlib_slice_bytes(), target)` and clamped
/// within `room`), so drained `ShardBudget` refuses `503` before `lend_held` allocates uncharged
/// staging bytes (R3, R4).
pub(crate) fn staging_pre_reserve(plain_len: usize, target: usize, room: u64) -> u64 {
  let target_u64 = u64::try_from(target).unwrap_or(u64::MAX);
  let remaining = u64::try_from(target.saturating_sub(plain_len)).unwrap_or(u64::MAX);
  let floor = u64::try_from(min_parallel_zlib_slice_bytes())
    .unwrap_or(u64::MAX)
    .min(target_u64);
  remaining.max(floor).min(room).max(1)
}

/// Exact worst-case simultaneous compressed output reservation (`2 x sum(parallel_zlib_bound)` for
/// live worker `ready` buffers plus destination `out` buffer, plus stream header and trailer).
fn zlib_work_output_reserve(work: &[ZlibWorkItem], need_header: bool, done: bool) -> u64 {
  let per_slice_sum = work.iter().fold(0_u64, |acc, item| {
    let len = u64::try_from(item.plain.len()).unwrap_or(u64::MAX);
    acc.saturating_add(parallel_zlib_bound(len))
  });
  let copies = per_slice_sum.saturating_mul(ZLIB_OUTPUT_CONCURRENT_COPIES);
  let header_bytes = usize::from(need_header).saturating_mul(ZLIB_HEADER_BYTES);
  let trailer_bytes =
    usize::from(done).saturating_mul(ZLIB_FINAL_BLOCK.len().saturating_add(ZLIB_ADLER32_BYTES));
  copies.saturating_add(u64::try_from(header_bytes.saturating_add(trailer_bytes)).unwrap_or(0))
}

/// Rotates `active` into `ready_slices` without borrowing `ShardState` (pure `Vec` move) when
/// `active.len() >= min_parallel_zlib_slice_bytes()`.
fn rotate_slice(active: &mut Vec<u8>, ready_slices: &mut Vec<Vec<u8>>, staged_plain: &mut usize) {
  if active.len() >= min_parallel_zlib_slice_bytes() {
    let piece = core::mem::take(active);
    *staged_plain = staged_plain.saturating_add(piece.len());
    ready_slices.push(piece);
  }
}

/// Splits an oversized single staged buffer into `slice_bytes` pieces via fallible
/// `try_reserve_exact` under a scoped [`ParallelBudgetGuard`] covering the transient split copy
/// until `plain` drops (used only when an individual slice reaches `2 x slice_bytes`).
fn split_plain_into_work(
  level: i32,
  plain: Vec<u8>,
  workers: usize,
) -> Result<Vec<ZlibWorkItem>, Failed> {
  let slices = choose_zlib_slices(workers, plain.len());
  if slices <= 1 {
    return Ok(vec![ZlibWorkItem { level, plain }]);
  }
  let _split_budget = ParallelBudgetGuard::reserve(u64::try_from(plain.len()).unwrap_or(u64::MAX))
    .map_err(|()| Failed(Status::SERVICE_UNAVAILABLE))?;
  #[cfg(test)]
  SPLIT_PLAIN_COPIES.with(|c| c.set(c.get().saturating_add(1)));
  let chunk_size = plain.len().div_ceil(slices).max(1);
  let mut work = Vec::new();
  work
    .try_reserve_exact(slices)
    .map_err(|_| Failed(Status::SERVICE_UNAVAILABLE))?;
  for piece in plain.chunks(chunk_size) {
    let mut owned = Vec::new();
    owned
      .try_reserve_exact(piece.len())
      .map_err(|_| Failed(Status::SERVICE_UNAVAILABLE))?;
    owned.extend_from_slice(piece);
    work.push(ZlibWorkItem {
      level,
      plain: owned,
    });
  }
  drop(plain);
  Ok(work)
}

/// Runs one or more owned [`ZlibWorkItem`]s on `BulkPool`, appending raw-DEFLATE sync slices into
/// `out` via fallible `try_reserve_exact` and folding Adler-32 checksums into `adler`.
async fn run_zlib_work_on_pool(
  work: Vec<ZlibWorkItem>,
  adler: &mut u32,
  out: &mut Vec<u8>,
) -> Result<u64, Failed> {
  let dispatched = u64::try_from(work.len()).unwrap_or(u64::MAX);
  let outputs =
    crate::bulk_pool::run_batch_with_state::<ZlibWorkItem, ZlibWorkResult, ZlibSliceCompressor, _>(
      work,
      |scratch, item| {
        let len = item.plain.len();
        let (compressed, slice_adler) = compress_zlib_sync_slice(scratch, item.level, &item.plain)?;
        Ok((compressed, slice_adler, len))
      },
    )
    .await;
  let mut total_compressed = 0_usize;
  let mut ready = Vec::new();
  ready
    .try_reserve_exact(outputs.len())
    .map_err(|_| Failed(Status::SERVICE_UNAVAILABLE))?;
  for result in outputs {
    let item = result.map_err(|_| Failed(Status::INTERNAL_SERVER_ERROR))?;
    total_compressed = total_compressed.saturating_add(item.0.len());
    ready.push(item);
  }
  out
    .try_reserve_exact(total_compressed)
    .map_err(|_| Failed(Status::SERVICE_UNAVAILABLE))?;
  for (compressed, slice_adler, slice_len) in ready {
    out.extend_from_slice(&compressed);
    *adler = adler32_combine(*adler, slice_adler, slice_len);
  }
  Ok(dispatched)
}

/// Stateful single-stream parallel RFC 1950 zlib encoder owned by `HgExchange` across turns when
/// `Engine::Zlib` (`level > 0`) is selected on a paced link (zero `Arc`, zero `unsafe`). Stages
/// plain bytes directly into slice-sized `Vec<u8>`s under [`ParallelBudgetGuard`] so multi-slice
/// `BulkPool` dispatch moves buffers in O(1) without a Shard-0 copy.
pub(crate) struct ParallelZlibStream {
  level: i32,
  header_sent: bool,
  adler: u32,
  ready_slices: Vec<Vec<u8>>,
  active: Vec<u8>,
  staged_plain: usize,
  charged_plain: usize,
  staged_budget: ParallelBudgetGuard,
  inline_scratch: ZlibSliceCompressor,
}

impl ParallelZlibStream {
  /// Begins a single-stream parallel RFC 1950 zlib encoder at `level` (`1..=9`).
  pub(crate) fn new(level: i32) -> Self {
    Self {
      level,
      header_sent: false,
      adler: 1,
      ready_slices: Vec::new(),
      active: Vec::new(),
      staged_plain: 0,
      charged_plain: 0,
      staged_budget: ParallelBudgetGuard::default(),
      inline_scratch: ZlibSliceCompressor::default(),
    }
  }

  /// Mutable staging buffer for accumulating the current plain slice.
  pub(crate) fn plain_buf_mut(&mut self) -> &mut Vec<u8> {
    &mut self.active
  }

  /// Total staged plain bytes across completed slices and `active`.
  pub(crate) fn plain_len(&self) -> usize {
    self.staged_plain.saturating_add(self.active.len())
  }

  /// Whether zero plain bytes are currently staged.
  pub(crate) fn is_empty(&self) -> bool {
    self.plain_len() == 0
  }

  /// Number of pre-rotated ready slices currently staged (test observer).
  #[cfg(test)]
  pub(crate) fn ready_slices_len(&self) -> usize {
    self.ready_slices.len()
  }

  /// Rotates `active` into `ready_slices` once it reaches `min_parallel_zlib_slice_bytes()` (pure
  /// O(1) `Vec` move, zero `ShardState` borrow; called inside `step_plain_turn`'s `lend_held` loop
  /// so normal uncontended waves produce ~`workers` ready slices with zero Shard-0 memcpy).
  pub(crate) fn rotate_active_if_ready(&mut self) {
    rotate_slice(
      &mut self.active,
      &mut self.ready_slices,
      &mut self.staged_plain,
    );
  }

  /// Settles a pre-reserved `pre_guard` from `step_plain_turn` against newly staged plain bytes:
  /// releases any unused overshoot immediately back to `ShardBudget`, absorbs the exact staged
  /// delta into `staged_budget`, charges any tiny framing overshoot if needed, and rotates
  /// `active` if ready (must be called strictly outside `stores.lend_held`).
  pub(crate) fn settle_staging(
    &mut self,
    mut pre_guard: ParallelBudgetGuard,
  ) -> Result<(), Failed> {
    let total = self.plain_len();
    let delta = total.saturating_sub(self.charged_plain);
    let delta_u64 = u64::try_from(delta).unwrap_or(u64::MAX);
    let pre_held = pre_guard.held();
    if pre_held >= delta_u64 {
      pre_guard.release_bytes(pre_held.saturating_sub(delta_u64));
      self.staged_budget.absorb(&mut pre_guard);
    } else {
      let short = delta_u64.saturating_sub(pre_held);
      self.staged_budget.absorb(&mut pre_guard);
      self
        .staged_budget
        .grow(short)
        .map_err(|()| Failed(Status::SERVICE_UNAVAILABLE))?;
    }
    self.charged_plain = total;
    self.rotate_active_if_ready();
    Ok(())
  }

  /// Accounts newly staged bytes in `active` against `ShardBudget` and rotates `active` into
  /// `ready_slices` once it reaches one parallel zlib slice (`min_parallel_zlib_slice_bytes()`).
  pub(crate) fn commit_staged(&mut self) -> Result<(), Failed> {
    self.settle_staging(ParallelBudgetGuard::default())
  }

  /// Releases all staged plain buffers and their `ShardBudget` reservation immediately.
  fn release_staged(&mut self) {
    self.ready_slices.clear();
    self.active = Vec::new();
    self.staged_plain = 0;
    self.charged_plain = 0;
    self.staged_budget.release_all();
  }

  /// Writes the 2-byte RFC 1950 zlib stream header once on the first flush.
  fn write_header_if_needed(&mut self, out: &mut Vec<u8>) -> Result<(), Failed> {
    if self.header_sent {
      return Ok(());
    }
    let header =
      zlib_stream_header(self.level).map_err(|_| Failed(Status::INTERNAL_SERVER_ERROR))?;
    out
      .try_reserve_exact(header.len())
      .map_err(|_| Failed(Status::SERVICE_UNAVAILABLE))?;
    out.extend_from_slice(&header);
    self.header_sent = true;
    Ok(())
  }

  /// Appends the final empty RFC 1951 `BFINAL = 1` block and combined Adler-32 checksum at EOF.
  fn write_trailer_if_done(&self, done: bool, out: &mut Vec<u8>) -> Result<(), Failed> {
    if !done {
      return Ok(());
    }
    let trailer_len = ZLIB_FINAL_BLOCK.len().saturating_add(ZLIB_ADLER32_BYTES);
    out
      .try_reserve_exact(trailer_len)
      .map_err(|_| Failed(Status::SERVICE_UNAVAILABLE))?;
    out.extend_from_slice(&ZLIB_FINAL_BLOCK);
    out.extend_from_slice(&self.adler.to_be_bytes());
    Ok(())
  }

  /// Compresses accumulated plain slices into `out` across `BulkPool` (reserving `2 x`
  /// `sum(parallel_zlib_bound)` for live worker `ready` buffers plus `out`, offloading single
  /// large slices `>= RFC1950_ZLIB_WINDOW_BYTES` to 1 worker when helpers exist, and compressing
  /// inline only for tiny EOF tails or `workers == 0`), appending the final empty `BFINAL = 1`
  /// block and combined Adler-32 when `done`. Releases staged `ShardBudget` unconditionally.
  pub(crate) async fn flush_plain(
    &mut self,
    done: bool,
    out: &mut Vec<u8>,
  ) -> Result<ZlibFlushReport, Failed> {
    let started = slates_rt::futures::now_ns();
    let before_out = out.len();
    let total_plain = self.plain_len();
    let workers = crate::bulk_pool::worker_count();
    self.commit_staged()?;
    let work = match self.take_work_items(workers) {
      Ok(work) => work,
      Err(err) => {
        self.release_staged();
        return Err(err);
      }
    };
    let output_reserve = zlib_work_output_reserve(&work, !self.header_sent, done);
    let _output_budget = match ParallelBudgetGuard::reserve(output_reserve) {
      Ok(guard) => guard,
      Err(()) => {
        drop(work);
        self.release_staged();
        return Err(Failed(Status::SERVICE_UNAVAILABLE));
      }
    };
    if let Err(err) = self.write_header_if_needed(out) {
      drop(work);
      self.release_staged();
      return Err(err);
    }
    let used_parallel = if !work.is_empty() {
      match self
        .compress_work_into(work, total_plain, workers, done, out)
        .await
      {
        Ok(used) => used,
        Err(err) => {
          self.release_staged();
          return Err(err);
        }
      }
    } else {
      false
    };
    self.release_staged();
    self.write_trailer_if_done(done, out)?;
    let elapsed_ns = slates_rt::futures::now_ns().saturating_sub(started);
    let wire_bytes = u64::try_from(out.len().saturating_sub(before_out)).unwrap_or(u64::MAX);
    Ok(ZlibFlushReport {
      elapsed_ns,
      plain_bytes: u64::try_from(total_plain).unwrap_or(u64::MAX),
      wire_bytes,
      used_parallel,
    })
  }

  /// Drains `ready_slices` + `active` into owned [`ZlibWorkItem`]s in O(1) per normal slice,
  /// splitting ANY individual slice `>= 2 x min_parallel_zlib_slice_bytes()` across `workers`
  /// under a scoped [`ParallelBudgetGuard`] so rare oversized wire chunks never skew `BulkPool`.
  fn take_work_items(&mut self, workers: usize) -> Result<Vec<ZlibWorkItem>, Failed> {
    let mut slices = core::mem::take(&mut self.ready_slices);
    let tail = core::mem::take(&mut self.active);
    if !tail.is_empty() {
      slices.push(tail);
    }
    if slices.is_empty() {
      return Ok(Vec::new());
    }
    let split_threshold = parallel_zlib_min_wave_bytes();
    let mut work = Vec::new();
    work
      .try_reserve(slices.len())
      .map_err(|_| Failed(Status::SERVICE_UNAVAILABLE))?;
    for plain in slices {
      if plain.is_empty() {
        continue;
      }
      if workers >= MIN_PARALLEL_SLICES && plain.len() >= split_threshold {
        let parts = split_plain_into_work(self.level, plain, workers)?;
        work
          .try_reserve(parts.len())
          .map_err(|_| Failed(Status::SERVICE_UNAVAILABLE))?;
        work.extend(parts);
      } else {
        work.push(ZlibWorkItem {
          level: self.level,
          plain,
        });
      }
    }
    Ok(work)
  }

  /// Compresses non-empty `work` items into `out`, returning `true` strictly when `>= 2` slices
  /// executed in parallel on `BulkPool`.
  async fn compress_work_into(
    &mut self,
    mut work: Vec<ZlibWorkItem>,
    total_plain: usize,
    workers: usize,
    done: bool,
    out: &mut Vec<u8>,
  ) -> Result<bool, Failed> {
    if work.len() >= MIN_PARALLEL_SLICES && workers >= MIN_PARALLEL_SLICES {
      let dispatched = run_zlib_work_on_pool(work, &mut self.adler, out).await?;
      record_parallel_zlib_frames(dispatched);
      return Ok(true);
    }
    if workers >= 1 && (!done || total_plain >= RFC1950_ZLIB_WINDOW_BYTES) {
      let _ = run_zlib_work_on_pool(work, &mut self.adler, out).await?;
      return Ok(false);
    }
    for item in work.drain(..) {
      let (compressed, slice_adler) =
        compress_zlib_sync_slice(&mut self.inline_scratch, item.level, &item.plain)
          .map_err(|_| Failed(Status::INTERNAL_SERVER_ERROR))?;
      out
        .try_reserve_exact(compressed.len())
        .map_err(|_| Failed(Status::SERVICE_UNAVAILABLE))?;
      out.extend_from_slice(&compressed);
      self.adler = adler32_combine(self.adler, slice_adler, item.plain.len());
    }
    Ok(false)
  }
}

/// Decides how many parallel raw-DEFLATE sync slices to split `plain_len` bytes across (`1` when
/// `workers <= 1` or smaller than `2 x min_parallel_zlib_slice_bytes()`).
fn choose_zlib_slices(workers: usize, plain_len: usize) -> usize {
  let min_slice = min_parallel_zlib_slice_bytes();
  if workers <= 1 || plain_len < min_slice.saturating_mul(MIN_PARALLEL_SLICES) {
    return 1;
  }
  let by_size = plain_len.checked_div(min_slice).unwrap_or(1).max(1);
  workers.min(by_size)
}
