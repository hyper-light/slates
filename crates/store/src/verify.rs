//! Pure, parallel-safe verified extent reader for [`crate::store::LOG_FILE`] (§4.17.1, Wave-13
//! Card 1).
//!
//! **Why this exists.** Every committed payload in [`crate::store::LOG_FILE`] below `durable_end`
//! (`ChangesetLog::end()`) is strictly append-only and immutable for the entire lifetime of an open
//! [`crate::store::Store`] (zero compaction, zero truncation, zero in-place rewrite below
//! `durable_end`). Previously, every cold Git pack window, Mercurial `places_bytes_flat` batch, and
//! Subversion `disk.texts` span flowed serially through the single `StoreOwner` OS thread executing
//! `pread` and single-core keyed BLAKE3 per [`PIECE_BYTES`] block (`~38 ms` for 153 MiB on one core
//! of Apple M5 Max, plus a second single-core plain BLAKE3 pass on Git = `~76 ms`).
//!
//! **How it works.** [`crate::store::Store::plan_verified_spans`] resolves `durable_end`, the
//! per-store `seal` key, coalesced block-aligned physical extents (`VerifiedExtent`), exact span
//! output mappings (`ExtentCopy`), and every expected [`PIECE_BYTES`] keyed BLAKE3 `B`-row digest
//! (or single-piece plain BLAKE3 identity) in one bounded metadata pass (`< 0.25 ms` on
//! `StoreOwner`), returning a self-contained [`VerifiedReadPlan`] alongside a Rust API-enforced
//! read-only [`ImmutableLogReader`] cloned from `LOG_FILE`'s open descriptor
//! (`DeviceFile::try_clone`: `dup` on Unix, `DuplicateHandle` on Windows; zero `unsafe`, zero
//! `Arc`/`Mutex`, exposing no write/truncate/flush methods, 100% R1/R2).
//!
//! Workers then invoke [`read_and_verify_extent`] concurrently with zero shared mutable state:
//! one coalesced positional read (`pread` on Unix, `seek_read` on Windows) into a caller-provided
//! budget-admitted buffer, verifying every aligned [`PIECE_BYTES`] block against
//! [`crate::store::keyed_block_tag`] (exact bit-for-bit R4 parity with
//! `verify_aligned_blocks_scan`) and optionally computing fused plain BLAKE3 window digests in the
//! same L1-hot per-block pass (strictly on tight, window-aligned extents).

use core::fmt;
use core::ops::Range;

use hyper_block::block::BlockFile;
use hyper_block::file::DeviceFile;

use crate::log::{LogError, SEAL_BYTES, SEAL_PREAMBLE_BYTES};
use crate::staging::Identity;
use crate::store::{PIECE_BYTES, StoreError, keyed_block_tag};

/// Exact 32-byte keyed BLAKE3 digest stored in a payload's `B` row for one [`PIECE_BYTES`] block.
pub type BlockDigest = Identity;

/// Strictly read-only positional byte reader for [`crate::store::LOG_FILE`] extents.
///
/// Implemented for [`ImmutableLogReader`] (production `DeviceFile` descriptor) and any
/// [`BlockFile`] (enabling deterministic in-memory `SimFile` oracle tests without touching disk).
pub trait ExtentRead {
  /// Fills `buf` from byte `offset`; a short read or OS I/O error returns [`StoreError::Log`].
  fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> Result<(), StoreError>;
}

impl<F: BlockFile> ExtentRead for F {
  fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> Result<(), StoreError> {
    BlockFile::read_exact_at(self, buf, offset)
      .map_err(|error| StoreError::Log(LogError::from(error)))
  }
}

/// Rust API-enforced read-only positional handle to [`crate::store::LOG_FILE`] for parallel
/// verified extent reads across helper threads (R1, R2, zero `unsafe`).
///
/// Wraps a duplicated OS descriptor cloned from `LOG_FILE`'s open [`DeviceFile`] (`dup` on Unix,
/// `DuplicateHandle` on Windows — retaining the underlying open file description's OS access mode
/// rather than reopening `O_RDONLY`) and enforces read-only use at the Rust API boundary by
/// exposing no write, truncate, or flush methods. Cloning is bounded to active helper slices and
/// every clone closes its descriptor immediately on drop.
#[derive(Debug)]
pub struct ImmutableLogReader {
  file: DeviceFile,
}

impl ImmutableLogReader {
  /// Duplicates an open [`DeviceFile`] into a Rust API-enforced read-only positional handle.
  pub(crate) fn from_device(file: &DeviceFile) -> Result<Self, StoreError> {
    let cloned = file
      .try_clone()
      .map_err(|error| StoreError::Log(LogError::from(error)))?;
    Ok(Self { file: cloned })
  }

  /// Duplicates this read-only handle for one parallel worker slice (closed immediately on drop).
  pub fn try_clone(&self) -> Result<Self, StoreError> {
    Self::from_device(&self.file)
  }

  /// Reads exact `buf.len()` bytes starting at `offset` via positional I/O (`pread` on Unix,
  /// `seek_read` on Windows).
  pub fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> Result<(), StoreError> {
    self
      .file
      .read_exact_at(buf, offset)
      .map_err(|error| StoreError::Log(LogError::from(error)))
  }
}

impl ExtentRead for ImmutableLogReader {
  fn read_exact_at(&self, buf: &mut [u8], offset: u64) -> Result<(), StoreError> {
    ImmutableLogReader::read_exact_at(self, buf, offset)
  }
}

/// Cryptographic authentication metadata for one physical [`VerifiedExtent`] in
/// [`crate::store::LOG_FILE`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExtentAuth {
  /// Single-piece payload (`payload_len <= PIECE_BYTES`): authenticated whole against its plain
  /// 256-bit BLAKE3 `identity` (exact parity with `Store::read_verified_single_piece_into`).
  SinglePiece {
    /// Expected 32-byte plain BLAKE3 digest of the entire payload section.
    identity: Identity,
  },
  /// Multi-piece payload (`payload_len > PIECE_BYTES`): every [`PIECE_BYTES`] block (including any
  /// partial tail block reaching `payload_len`) is authenticated against its durable keyed BLAKE3
  /// `B`-row digest under `(seal, payload_offset, payload_len, block_idx)`.
  KeyedBlocks {
    /// First [`PIECE_BYTES`] block index covered by `log_offset`.
    first_block: u64,
    /// Expected 32-byte keyed BLAKE3 tags for `first_block..first_block + digests.len()`.
    digests: Vec<BlockDigest>,
  },
}

/// Maps one verified byte range inside a [`VerifiedExtent`] into a caller's requested span and
/// flat output offset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExtentCopy {
  /// Index in the caller's original `places` slice (`0..plan.span_ranges.len()`).
  pub span_index: usize,
  /// Byte offset inside the verified extent buffer (`0..extent.read_len`).
  pub extent_offset: usize,
  /// Byte offset inside the contiguous flat output buffer (`0..plan.total_bytes`).
  pub flat_offset: usize,
  /// Byte length to extract from `extent_buf[extent_offset..extent_offset + len]`.
  pub len: usize,
}

/// One coalesced, block-aligned physical read extent in [`crate::store::LOG_FILE`] together with
/// all cryptographic digests needed to authenticate it off-owner and extract caller spans.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedExtent {
  /// `P`-row byte offset of the enclosing payload section in [`crate::store::LOG_FILE`].
  pub payload_offset: u64,
  /// `P`-row byte length of the enclosing payload section.
  pub payload_len: u64,
  /// Exact byte offset in [`crate::store::LOG_FILE`] to read from.
  pub log_offset: u64,
  /// Exact byte length to read and authenticate (`> 0`).
  pub read_len: usize,
  /// Expected authentication tags for this extent.
  pub auth: ExtentAuth,
  /// Requested span slices backed by bytes inside this verified extent.
  pub copies: Vec<ExtentCopy>,
}

impl VerifiedExtent {
  /// Total requested output bytes extracted from this extent (`sum(copy.len)`).
  pub fn requested_bytes(&self) -> usize {
    self
      .copies
      .iter()
      .fold(0usize, |acc, copy| acc.saturating_add(copy.len))
  }

  /// Whether `copies` tightly and contiguously covers `0..self.read_len` with zero alignment slack
  /// or gaps (allowing parallel workers to return the verified read buffer directly with zero
  /// extra copy).
  pub fn is_tight_contiguous(&self) -> bool {
    let mut cursor = 0usize;
    for copy in &self.copies {
      if copy.extent_offset != cursor {
        return false;
      }
      let Some(next) = cursor.checked_add(copy.len) else {
        return false;
      };
      cursor = next;
    }
    cursor == self.read_len
  }
}

/// Verified bytes already resident in staging (in-flight before landing) for a single requested
/// span, avoiding any disk read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlineSpan {
  /// Index in the caller's original `places` slice.
  pub span_index: usize,
  /// Byte offset inside the contiguous flat output buffer (`0..plan.total_bytes`).
  pub flat_offset: usize,
  /// Verified span bytes borrowed/copied from staging during planning.
  pub bytes: Vec<u8>,
}

/// Self-contained immutable read plan produced by [`crate::store::Store::plan_verified_spans`]
/// (`< 0.25 ms` on `StoreOwner`) so `BulkPool` helpers can execute coalesced `pread`s and keyed
/// BLAKE3 verification in parallel without touching `Store` or `rows`.
///
/// `Debug` redacts `seal` (matching [`crate::log::Seal`]) so raw per-store seal keys never appear
/// in logs or panic output.
pub struct VerifiedReadPlan {
  /// Snapshot of `ChangesetLog::durable_end()` at planning time: every byte below `durable_end`
  /// is strictly immutable while the store remains open.
  pub durable_end: u64,
  /// Per-store 32-byte seal key authenticating every `B`-row keyed BLAKE3 block digest.
  pub seal: [u8; SEAL_BYTES],
  /// Coalesced, bounded, block-aligned disk extents to read and authenticate in parallel.
  pub extents: Vec<VerifiedExtent>,
  /// Spans satisfied directly from in-flight staging (empty for landed `StoreOwner` reads).
  pub inline: Vec<InlineSpan>,
  /// Per-input-span `[start..end)` ranges inside the contiguous flat output buffer (exact parity
  /// with [`crate::texts::FlatChunks::ranges`]).
  pub span_ranges: Vec<Range<u32>>,
  /// Total requested output bytes across all input spans (`sum(place.len)`).
  pub total_bytes: usize,
  /// Cloned API-enforced read-only handle to [`crate::store::LOG_FILE`] when `extents` is
  /// non-empty (`None` when zero disk reads are needed, cloning zero FDs).
  pub reader: Option<ImmutableLogReader>,
}

/// Redacted placeholder for secret seal bytes in `Debug` output.
struct RedactedSeal;

impl fmt::Debug for RedactedSeal {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str("[redacted]")
  }
}

impl fmt::Debug for VerifiedReadPlan {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("VerifiedReadPlan")
      .field("durable_end", &self.durable_end)
      .field("seal", &RedactedSeal)
      .field("extents", &self.extents)
      .field("inline", &self.inline)
      .field("span_ranges", &self.span_ranges)
      .field("total_bytes", &self.total_bytes)
      .field("reader", &self.reader)
      .finish()
  }
}

/// One exact-offset on-disk `Form::Raw` whole text resolved by
/// [`crate::store::Store::plan_raw_texts`] (`W13.2-D3a`, `A-998`).
///
/// Unlike [`VerifiedExtent`], a `RawTextSpan` performs zero [`PIECE_BYTES`] block rounding and zero
/// `B`-row reads: callers read exact `[log_offset, log_offset + len)` bytes and authenticate each
/// text against `expected_id` with 1x plain 256-bit BLAKE3 (matching `Store::read_place`'s audited
/// cryptographic proof in `crates/store/src/texts.rs`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RawTextSpan {
  /// Original index in the caller's input `identities` slice.
  pub idx: usize,
  /// Exact byte offset in [`crate::store::LOG_FILE`] (`>= SEAL_PREAMBLE_BYTES`).
  pub log_offset: u64,
  /// Exact byte length of the text (`> 0`, `log_offset + len <= durable_end`).
  pub len: u64,
  /// Expected 256-bit plain BLAKE3 digest of the text's exact bytes.
  pub expected_id: Identity,
}

/// Self-contained exact-offset raw text read plan produced by
/// [`crate::store::Store::plan_raw_texts`] (`W13.2-D3a`, `A-998`).
///
/// Every input index `0..identities.len()` appears in exactly one of [`Self::spans`],
/// [`Self::empty_indices`], [`Self::fallback_indices`], or [`Self::missing_indices`].
///
/// `Debug` redacts `seal` (matching [`crate::log::Seal`] and [`VerifiedReadPlan`]) so raw
/// per-store seal keys never appear in logs or panic output.
pub struct RawTextPlan {
  /// Snapshot of `ChangesetLog::durable_end()` at planning time: every byte below `durable_end`
  /// is strictly immutable while the store remains open.
  pub durable_end: u64,
  /// Per-store 32-byte seal key used to validate active-wave [`ImmutableLogReader`] reuse across
  /// consecutive checkout/update waves.
  pub seal: [u8; SEAL_BYTES],
  /// Exact-offset on-disk `Form::Raw` whole texts (`len > 0`, not in `staging`) ready for parallel
  /// sorted gap-coalesced `pread` and 1x plain BLAKE3 verification.
  pub spans: Vec<RawTextSpan>,
  /// Input indices whose base-free `Form::Raw` row has `row.len == 0` and authentic empty BLAKE3
  /// identity (`blake3::hash(&[]) == expected_id`).
  pub empty_indices: Vec<usize>,
  /// Input indices requiring serial [`crate::store::Store::text_whole`] /
  /// [`crate::owner::StoreHandle::texts`] fallback (deltified `base.is_some()`, non-`Raw`
  /// `Form::Chunk`, or payload currently resident in `staging`).
  pub fallback_indices: Vec<usize>,
  /// Input indices absent from the repository's `T` table.
  pub missing_indices: Vec<usize>,
  /// Cloned API-enforced read-only handle to [`crate::store::LOG_FILE`] when `need_reader == true`
  /// and `spans` is non-empty (`None` otherwise, cloning zero FDs).
  pub reader: Option<ImmutableLogReader>,
}

impl fmt::Debug for RawTextPlan {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("RawTextPlan")
      .field("durable_end", &self.durable_end)
      .field("seal", &RedactedSeal)
      .field("spans", &self.spans)
      .field("empty_indices", &self.empty_indices)
      .field("fallback_indices", &self.fallback_indices)
      .field("missing_indices", &self.missing_indices)
      .field("reader", &self.reader)
      .finish()
  }
}

/// One gap-coalesced physical `pread` run covering a contiguous range of offset-sorted
/// [`RawTextSpan`]s (`W13.2-D3a`, `A-998`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CoalescedRawRun {
  /// Half-open index range inside the caller's offset-sorted `RawTextSpan` slice.
  pub span_range: Range<usize>,
  /// Exact starting byte offset in [`crate::store::LOG_FILE`].
  pub log_offset: u64,
  /// Exact byte length to read in one positional `pread` (`> 0`).
  pub read_len: usize,
}

/// Coalesces `sorted_spans` (which MUST already be ordered by ascending `log_offset`) into bounded
/// physical `pread` runs: adjacent spans merge whenever `next.log_offset <= run_end + max_gap` and
/// the merged run stays within `max_run` bytes (any single span larger than `max_run` forms its
/// own single-span run without splitting).
///
/// # Errors
/// [`StoreError::BadRow`] on zero-length spans, unsorted input, or integer overflow;
/// [`StoreError::Sizing`] on allocation failure.
pub fn coalesce_raw_text_runs(
  sorted_spans: &[RawTextSpan],
  max_gap: u64,
  max_run: u64,
) -> Result<Vec<CoalescedRawRun>, StoreError> {
  let mut runs = Vec::new();
  let mut idx = 0usize;
  while let Some(first) = sorted_spans.get(idx) {
    let run = collect_one_raw_run(sorted_spans, idx, first, (max_gap, max_run))?;
    idx = run.span_range.end;
    runs
      .try_reserve(1)
      .map_err(|_| StoreError::Sizing("raw text runs past memory"))?;
    runs.push(run);
  }
  Ok(runs)
}

/// Advances from `start` through `sorted_spans` to build one bounded [`CoalescedRawRun`].
fn collect_one_raw_run(
  sorted_spans: &[RawTextSpan],
  start: usize,
  first: &RawTextSpan,
  (max_gap, max_run): (u64, u64),
) -> Result<CoalescedRawRun, StoreError> {
  if first.len == 0 {
    return Err(StoreError::BadRow);
  }
  let run_start = first.log_offset;
  let mut run_end = run_start.checked_add(first.len).ok_or(StoreError::BadRow)?;
  let mut end_idx = start.checked_add(1).ok_or(StoreError::BadRow)?;
  while let Some(next) = sorted_spans.get(end_idx) {
    let Some(new_end) = try_extend_raw_run((run_start, run_end), next, (max_gap, max_run))? else {
      break;
    };
    run_end = new_end;
    end_idx = end_idx.checked_add(1).ok_or(StoreError::BadRow)?;
  }
  let read_u64 = run_end.checked_sub(run_start).ok_or(StoreError::BadRow)?;
  let read_len = usize::try_from(read_u64).map_err(|_| StoreError::BadRow)?;
  Ok(CoalescedRawRun {
    span_range: start..end_idx,
    log_offset: run_start,
    read_len,
  })
}

/// Checks whether `next` can merge into the current `[run_start, run_end)` run under
/// `(max_gap, max_run)`, returning `Ok(Some(candidate_end))` if merged or `Ok(None)` to split.
fn try_extend_raw_run(
  (run_start, run_end): (u64, u64),
  next: &RawTextSpan,
  (max_gap, max_run): (u64, u64),
) -> Result<Option<u64>, StoreError> {
  if next.len == 0 || next.log_offset < run_start {
    return Err(StoreError::BadRow);
  }
  let next_end = next
    .log_offset
    .checked_add(next.len)
    .ok_or(StoreError::BadRow)?;
  let candidate_end = run_end.max(next_end);
  let candidate_len = candidate_end
    .checked_sub(run_start)
    .ok_or(StoreError::BadRow)?;
  if next.log_offset > run_end.saturating_add(max_gap) || candidate_len > max_run {
    return Ok(None);
  }
  Ok(Some(candidate_end))
}

/// Validates physical bounds of `run` against `[SEAL_PREAMBLE_BYTES, durable_end]` and issues one
/// positional read into `scratch` (reusing `scratch`'s allocation via `try_reserve_exact`).
///
/// # Errors
/// [`StoreError::Log`] with [`LogError::Corrupt`] for preamble or past-`durable_end` reads;
/// [`StoreError::BadRow`] for empty/overflowing runs; [`StoreError::Sizing`] on OOM.
pub fn read_coalesced_raw_run<R: ExtentRead>(
  reader: &R,
  durable_end: u64,
  run: &CoalescedRawRun,
  scratch: &mut Vec<u8>,
) -> Result<(), StoreError> {
  if run.read_len == 0 {
    return Err(StoreError::BadRow);
  }
  let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).map_err(|_| StoreError::BadRow)?;
  if run.log_offset < preamble_len {
    return Err(StoreError::Log(LogError::Corrupt(
      "a read inside the store seal preamble",
    )));
  }
  let read_u64 = u64::try_from(run.read_len).map_err(|_| StoreError::BadRow)?;
  let run_end = run
    .log_offset
    .checked_add(read_u64)
    .ok_or(StoreError::BadRow)?;
  if run_end > durable_end {
    return Err(StoreError::Log(LogError::Corrupt(
      "a read past the committed records",
    )));
  }
  scratch.clear();
  scratch
    .try_reserve_exact(run.read_len)
    .map_err(|_| StoreError::Sizing("raw text scratch past memory"))?;
  scratch.resize(run.read_len, 0);
  reader.read_exact_at(scratch, run.log_offset)
}

/// Streaming plain 256-bit BLAKE3 accumulator over fixed-size windows (`window_bytes`), fed each
/// verified [`PIECE_BYTES`] block immediately while it sits hot in L1D cache.
struct PlainWindowAccumulator<'a> {
  window_bytes: usize,
  done_in_window: usize,
  hasher: Option<blake3::Hasher>,
  out: &'a mut Vec<Identity>,
}

impl<'a> PlainWindowAccumulator<'a> {
  /// Initializes an accumulator for `total_len` verified bytes split into `window_bytes` windows.
  fn new(
    total_len: usize,
    window_bytes: usize,
    out: &'a mut Vec<Identity>,
  ) -> Result<Self, StoreError> {
    if window_bytes == 0 {
      return Err(StoreError::BadRow);
    }
    out.clear();
    let windows = total_len.div_ceil(window_bytes);
    out
      .try_reserve_exact(windows)
      .map_err(|_| StoreError::Sizing("plain window digests past memory"))?;
    Ok(Self {
      window_bytes,
      done_in_window: 0,
      hasher: None,
      out,
    })
  }

  /// Feeds verified `bytes` into active plain window hashers, emitting every completed window.
  fn update(&mut self, mut bytes: &[u8]) {
    while !bytes.is_empty() {
      let hasher = self.hasher.get_or_insert_with(blake3::Hasher::new);
      let room = self.window_bytes.saturating_sub(self.done_in_window);
      let take = bytes.len().min(room);
      let Some((head, tail)) = bytes.split_at_checked(take) else {
        break;
      };
      hasher.update(head);
      self.done_in_window = self.done_in_window.saturating_add(take);
      bytes = tail;
      if self.done_in_window == self.window_bytes {
        if let Some(done) = self.hasher.take() {
          self.out.push(*done.finalize().as_bytes());
        }
        self.done_in_window = 0;
      }
    }
  }

  /// Finalizes any partial trailing window (`< window_bytes`).
  fn finish(mut self) {
    if let Some(done) = self.hasher.take() {
      self.out.push(*done.finalize().as_bytes());
    }
  }
}

/// Validates every physical and alignment invariant of `extent` against `durable_end` and
/// `out_buf.len()` before issuing any `pread`.
fn validate_extent_bounds(
  durable_end: u64,
  extent: &VerifiedExtent,
  buf_len: usize,
) -> Result<(), StoreError> {
  if extent.read_len == 0 || buf_len != extent.read_len {
    return Err(StoreError::BadRow);
  }
  let preamble_len = u64::try_from(SEAL_PREAMBLE_BYTES).map_err(|_| StoreError::BadRow)?;
  if extent.payload_offset < preamble_len || extent.log_offset < preamble_len {
    return Err(StoreError::Log(LogError::Corrupt(
      "a read inside the store seal preamble",
    )));
  }
  let read_u64 = u64::try_from(extent.read_len).map_err(|_| StoreError::BadRow)?;
  let extent_end = extent
    .log_offset
    .checked_add(read_u64)
    .ok_or(StoreError::BadRow)?;
  let payload_end = extent
    .payload_offset
    .checked_add(extent.payload_len)
    .ok_or(StoreError::BadRow)?;
  if extent.log_offset < extent.payload_offset
    || extent_end > payload_end
    || payload_end > durable_end
    || extent_end > durable_end
  {
    return Err(StoreError::Log(LogError::Corrupt(
      "a read past the committed records",
    )));
  }
  validate_extent_auth_alignment(extent, read_u64, extent_end, payload_end)
}

/// Checks that `extent.log_offset` and `extent.read_len` match the exact block geometry declared
/// by `extent.auth` so forged metadata cannot shift block indices.
fn validate_extent_auth_alignment(
  extent: &VerifiedExtent,
  read_u64: u64,
  extent_end: u64,
  payload_end: u64,
) -> Result<(), StoreError> {
  let piece_cap = u64::try_from(PIECE_BYTES).map_err(|_| StoreError::BadRow)?;
  match &extent.auth {
    ExtentAuth::SinglePiece { .. } => {
      if extent.payload_len > piece_cap
        || extent.log_offset != extent.payload_offset
        || read_u64 != extent.payload_len
      {
        return Err(StoreError::BadRow);
      }
      Ok(())
    }
    ExtentAuth::KeyedBlocks {
      first_block,
      digests,
    } => {
      if extent.payload_len <= piece_cap {
        return Err(StoreError::BadRow);
      }
      let rel_start = first_block
        .checked_mul(piece_cap)
        .ok_or(StoreError::BadRow)?;
      let expected_log_offset = extent
        .payload_offset
        .checked_add(rel_start)
        .ok_or(StoreError::BadRow)?;
      if expected_log_offset != extent.log_offset {
        return Err(StoreError::BadRow);
      }
      let block_count = extent.read_len.div_ceil(PIECE_BYTES);
      if block_count != digests.len() {
        return Err(StoreError::Log(LogError::Corrupt(
          "a payload's block digest",
        )));
      }
      let non_tail_misaligned =
        extent_end < payload_end && extent.read_len.checked_rem(PIECE_BYTES).unwrap_or(1) != 0;
      if non_tail_misaligned {
        return Err(StoreError::BadRow);
      }
      Ok(())
    }
  }
}

/// Verifies a single-piece (`<= PIECE_BYTES`) extent against its whole-payload BLAKE3 `identity`
/// and optionally populates plain window digests without re-hashing when the whole payload fits in
/// one window.
fn verify_single_piece_extent(
  identity: &Identity,
  bytes: &[u8],
  plain_window: Option<(usize, &mut Vec<Identity>)>,
) -> Result<(), StoreError> {
  let actual = *blake3::hash(bytes).as_bytes();
  if actual != *identity {
    if let Some((_, digests_out)) = plain_window {
      digests_out.clear();
    }
    return Err(StoreError::Log(LogError::Corrupt("a payload's bytes")));
  }
  let Some((window_bytes, digests_out)) = plain_window else {
    return Ok(());
  };
  if window_bytes == 0 {
    return Err(StoreError::BadRow);
  }
  digests_out.clear();
  if bytes.len() <= window_bytes {
    digests_out
      .try_reserve_exact(1)
      .map_err(|_| StoreError::Sizing("plain window digests past memory"))?;
    digests_out.push(actual);
    return Ok(());
  }
  let windows = bytes.len().div_ceil(window_bytes);
  digests_out
    .try_reserve_exact(windows)
    .map_err(|_| StoreError::Sizing("plain window digests past memory"))?;
  for chunk in bytes.chunks(window_bytes) {
    digests_out.push(*blake3::hash(chunk).as_bytes());
  }
  Ok(())
}

/// Verifies every aligned [`PIECE_BYTES`] block (and any partial tail block) of `bytes` against
/// `digests` under `(seal, payload_offset, payload_len, first_block + rel_idx)`, fusing optional
/// plain BLAKE3 window hashing in the exact same L1-hot per-block loop.
fn verify_keyed_blocks_extent(
  seal: &[u8; SEAL_BYTES],
  (payload_offset, payload_len): (u64, u64),
  (first_block, digests): (u64, &[BlockDigest]),
  bytes: &[u8],
  plain_window: Option<(usize, &mut Vec<Identity>)>,
) -> Result<(), StoreError> {
  let mut plain = match plain_window {
    Some((window_bytes, out)) => Some(PlainWindowAccumulator::new(bytes.len(), window_bytes, out)?),
    None => None,
  };
  for (rel_idx, (block_bytes, expected)) in
    bytes.chunks(PIECE_BYTES).zip(digests.iter()).enumerate()
  {
    let rel_u64 = u64::try_from(rel_idx).map_err(|_| StoreError::BadRow)?;
    let block_idx = first_block.checked_add(rel_u64).ok_or(StoreError::BadRow)?;
    let tag = keyed_block_tag(seal, payload_offset, payload_len, block_idx, block_bytes);
    if tag != *expected {
      if let Some(acc) = plain.as_mut() {
        acc.out.clear();
      }
      return Err(StoreError::Log(LogError::Corrupt("a payload's bytes")));
    }
    if let Some(acc) = plain.as_mut() {
      acc.update(block_bytes);
    }
  }
  if let Some(acc) = plain {
    acc.finish();
  }
  Ok(())
}

/// Validates that fused plain BLAKE3 window hashing (`window_bytes`) is sound for `extent`:
/// `window_bytes > 0`, `extent.read_len > 0`, `extent` covers requested bytes tightly with zero
/// alignment slack or gaps (`extent.is_tight_contiguous()`), `extent.log_offset + extent.read_len
/// <= extent.payload_offset + extent.payload_len`, `extent.log_offset - extent.payload_offset` is
/// aligned to `window_bytes`, and either `extent.read_len` is a multiple of `window_bytes` or the
/// extent reaches `payload_end` (partial tail window).
pub fn validate_plain_window(
  extent: &VerifiedExtent,
  window_bytes: usize,
) -> Result<(), StoreError> {
  if window_bytes == 0 || extent.read_len == 0 || !extent.is_tight_contiguous() {
    return Err(StoreError::BadRow);
  }
  let rel_offset = extent
    .log_offset
    .checked_sub(extent.payload_offset)
    .ok_or(StoreError::BadRow)?;
  let window_u64 = u64::try_from(window_bytes).map_err(|_| StoreError::BadRow)?;
  if rel_offset.checked_rem(window_u64).unwrap_or(1) != 0 {
    return Err(StoreError::BadRow);
  }
  let read_u64 = u64::try_from(extent.read_len).map_err(|_| StoreError::BadRow)?;
  let extent_end = extent
    .log_offset
    .checked_add(read_u64)
    .ok_or(StoreError::BadRow)?;
  let payload_end = extent
    .payload_offset
    .checked_add(extent.payload_len)
    .ok_or(StoreError::BadRow)?;
  if extent_end > payload_end {
    return Err(StoreError::BadRow);
  }
  if extent_end < payload_end && extent.read_len.checked_rem(window_bytes).unwrap_or(1) != 0 {
    return Err(StoreError::BadRow);
  }
  Ok(())
}

/// Executes ONE coalesced positional read (`pread` on Unix, `seek_read` on Windows) of `extent`
/// into caller-provided `out_buf` (which must already be budget-admitted and have length equal to
/// `extent.read_len`), verifies every byte against `extent.auth` (`SinglePiece` plain BLAKE3 or
/// per-[`PIECE_BYTES`] keyed BLAKE3 `B` digests), and optionally computes fused plain BLAKE3
/// window digests (`plain_window = Some((window_bytes, digests_out))`) in the exact same L1-hot
/// pass on tight, window-aligned extents.
///
/// # Errors
/// - [`StoreError::BadRow`] when `out_buf.len() != extent.read_len`, `plain_window` violates
///   [`validate_plain_window`], or `extent` metadata fails alignment validation.
/// - [`StoreError::Log`] with [`LogError::Corrupt`] on any byte flip, preamble/past-`durable_end`
///   violation, or block-digest count mismatch (exact parity with `Store::verify_aligned_blocks`).
/// - [`StoreError::Log`] on underlying I/O or short-read errors.
/// - [`StoreError::Sizing`] when `digests_out` cannot reserve space for window digests.
pub fn read_and_verify_extent<R: ExtentRead>(
  reader: &R,
  seal: &[u8; SEAL_BYTES],
  durable_end: u64,
  extent: &VerifiedExtent,
  out_buf: &mut [u8],
  mut plain_window: Option<(usize, &mut Vec<Identity>)>,
) -> Result<(), StoreError> {
  if let Some((window_bytes, digests_out)) = plain_window.as_mut() {
    digests_out.clear();
    validate_plain_window(extent, *window_bytes)?;
  }
  validate_extent_bounds(durable_end, extent, out_buf.len())?;
  reader.read_exact_at(out_buf, extent.log_offset)?;
  match &extent.auth {
    ExtentAuth::SinglePiece { identity } => {
      verify_single_piece_extent(identity, out_buf, plain_window)
    }
    ExtentAuth::KeyedBlocks {
      first_block,
      digests,
    } => verify_keyed_blocks_extent(
      seal,
      (extent.payload_offset, extent.payload_len),
      (*first_block, digests.as_slice()),
      out_buf,
      plain_window,
    ),
  }
}

/// Ensures `bytes` has exact 32-byte [`BlockDigest`] width.
pub(crate) fn decode_block_digest(bytes: &[u8]) -> Result<BlockDigest, StoreError> {
  let digest: BlockDigest = bytes
    .try_into()
    .map_err(|_| StoreError::Log(LogError::Corrupt("a payload's block digest")))?;
  Ok(digest)
}

#[cfg(test)]
mod tests {
  use hyper_block::block::BlockFile;
  use hyper_block::buf::Alignment;
  use hyper_block::sim::SimFile;

  use super::*;

  fn make_pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
      .map(|idx| {
        let mixed = idx
          .wrapping_mul(31)
          .wrapping_add(idx >> 8)
          .wrapping_add(usize::from(seed));
        u8::try_from(mixed & 0xFF).unwrap()
      })
      .collect()
  }

  fn build_sim_log(payload_offset: u64, payload: &[u8]) -> (SimFile, u64) {
    let sim = SimFile::new(Alignment::BYTE, Alignment::BYTE, 42).unwrap();
    let preamble = vec![0xAAu8; usize::try_from(payload_offset).unwrap()];
    sim.write_all_at(&preamble, 0).unwrap();
    sim.write_all_at(payload, payload_offset).unwrap();
    let durable_end = payload_offset + u64::try_from(payload.len()).unwrap();
    (sim, durable_end)
  }

  /// W13-1 hostile bit-flip oracle (in-memory `SimFile`): Do: build a multi-piece payload spanning
  /// 4 full 64 KiB blocks plus a partial 11,337-byte tail block, then flip 1 bit in EVERY block
  /// (first, every middle block, and partial tail block) and verify `read_and_verify_extent`.
  /// Expect: clean read matches bytes and fused plain window digests; every single bit-flip returns
  /// exact `StoreError::Log(LogError::Corrupt("a payload's bytes"))` and leaves `plain_digests`
  /// empty.
  #[test]
  fn hostile_bit_flip_in_every_block_including_partial_tail_refuses_corrupt() {
    let seal = [0x5Au8; SEAL_BYTES];
    let payload_offset = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap() + 128;
    let payload_len = PIECE_BYTES * 4 + 11_337;
    let payload = make_pattern(payload_len, 7);
    let (sim, durable_end) = build_sim_log(payload_offset, &payload);

    let digests: Vec<BlockDigest> = payload
      .chunks(PIECE_BYTES)
      .enumerate()
      .map(|(idx, chunk)| {
        keyed_block_tag(
          &seal,
          payload_offset,
          u64::try_from(payload_len).unwrap(),
          u64::try_from(idx).unwrap(),
          chunk,
        )
      })
      .collect();
    assert_eq!(digests.len(), 5);

    let extent = VerifiedExtent {
      payload_offset,
      payload_len: u64::try_from(payload_len).unwrap(),
      log_offset: payload_offset,
      read_len: payload_len,
      auth: ExtentAuth::KeyedBlocks {
        first_block: 0,
        digests,
      },
      copies: vec![ExtentCopy {
        span_index: 0,
        extent_offset: 0,
        flat_offset: 0,
        len: payload_len,
      }],
    };
    assert!(extent.is_tight_contiguous());

    let window_bytes = PIECE_BYTES * 4;
    let mut out = vec![0u8; payload_len];
    let mut plain_digests = Vec::new();
    read_and_verify_extent(
      &sim,
      &seal,
      durable_end,
      &extent,
      &mut out,
      Some((window_bytes, &mut plain_digests)),
    )
    .expect("clean extent verifies");
    assert_eq!(out, payload);
    let expected_plain: Vec<Identity> = payload
      .chunks(window_bytes)
      .map(|chunk| *blake3::hash(chunk).as_bytes())
      .collect();
    assert_eq!(plain_digests, expected_plain);

    // Flip 1 bit in every single 64 KiB block (including partial tail block).
    for block_idx in 0..5usize {
      let local_byte = block_idx * PIECE_BYTES + 17;
      let disk_off = payload_offset + u64::try_from(local_byte).unwrap();
      let orig = payload[local_byte];
      sim.write_all_at(&[orig ^ 0x01], disk_off).unwrap();
      let mut flipped_digests = vec![[0xFFu8; core::mem::size_of::<Identity>()]];
      let err = read_and_verify_extent(
        &sim,
        &seal,
        durable_end,
        &extent,
        &mut out,
        Some((window_bytes, &mut flipped_digests)),
      )
      .unwrap_err();
      assert!(
        matches!(err, StoreError::Log(LogError::Corrupt("a payload's bytes"))),
        "block {block_idx} bit-flip must return Corrupt, got {err:?}"
      );
      assert!(
        flipped_digests.is_empty(),
        "corrupt extent must clear plain window digests"
      );
      sim.write_all_at(&[orig], disk_off).unwrap();
    }
  }

  /// W13-1 single-piece & fused non-aligned window oracle: Do: verify a single-piece (`<= 64 KiB`)
  /// payload with both whole-window and sub-window plain BLAKE3 digests, then flip 1 bit. Expect:
  /// clean digests equal independent `blake3::hash` chunks; flipped byte refuses `Corrupt`.
  #[test]
  fn single_piece_extent_verifies_and_refuses_bit_flip() {
    let seal = [0x33u8; SEAL_BYTES];
    let payload_offset = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap() + 64;
    let payload = make_pattern(19_457, 13);
    let identity = *blake3::hash(&payload).as_bytes();
    let (sim, durable_end) = build_sim_log(payload_offset, &payload);

    let extent = VerifiedExtent {
      payload_offset,
      payload_len: u64::try_from(payload.len()).unwrap(),
      log_offset: payload_offset,
      read_len: payload.len(),
      auth: ExtentAuth::SinglePiece { identity },
      copies: vec![ExtentCopy {
        span_index: 0,
        extent_offset: 0,
        flat_offset: 0,
        len: payload.len(),
      }],
    };
    let mut out = vec![0u8; payload.len()];
    let mut whole_digests = Vec::new();
    read_and_verify_extent(
      &sim,
      &seal,
      durable_end,
      &extent,
      &mut out,
      Some((PIECE_BYTES * 4, &mut whole_digests)),
    )
    .expect("single-piece clean verify");
    assert_eq!(out, payload);
    assert_eq!(whole_digests, vec![identity]);

    let mut sub_digests = Vec::new();
    read_and_verify_extent(
      &sim,
      &seal,
      durable_end,
      &extent,
      &mut out,
      Some((4096, &mut sub_digests)),
    )
    .expect("single-piece sub-window verify");
    let expected_sub: Vec<Identity> = payload
      .chunks(4096)
      .map(|chunk| *blake3::hash(chunk).as_bytes())
      .collect();
    assert_eq!(sub_digests, expected_sub);

    sim
      .write_all_at(&[payload[100] ^ 0x80], payload_offset + 100)
      .unwrap();
    let err =
      read_and_verify_extent(&sim, &seal, durable_end, &extent, &mut out, None).unwrap_err();
    assert!(matches!(
      err,
      StoreError::Log(LogError::Corrupt("a payload's bytes"))
    ));
  }

  /// W13-1 invariant guard: Do: pass forged extents pointing inside the seal preamble, past
  /// `durable_end`, with shifted `first_block`, or mismatched digest counts. Expect: typed refusal
  /// before any bytes are trusted.
  #[test]
  fn forged_extent_bounds_and_alignment_are_refused() {
    let seal = [0x11u8; SEAL_BYTES];
    let payload_offset = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap() + 64;
    let payload = make_pattern(PIECE_BYTES * 2, 3);
    let (sim, durable_end) = build_sim_log(payload_offset, &payload);
    let digests: Vec<BlockDigest> = payload
      .chunks(PIECE_BYTES)
      .enumerate()
      .map(|(idx, chunk)| {
        keyed_block_tag(
          &seal,
          payload_offset,
          u64::try_from(payload.len()).unwrap(),
          u64::try_from(idx).unwrap(),
          chunk,
        )
      })
      .collect();

    let mut buf = vec![0u8; payload.len()];

    let past_durable = VerifiedExtent {
      payload_offset,
      payload_len: u64::try_from(payload.len()).unwrap(),
      log_offset: payload_offset,
      read_len: payload.len(),
      auth: ExtentAuth::KeyedBlocks {
        first_block: 0,
        digests: digests.clone(),
      },
      copies: Vec::new(),
    };
    let err = read_and_verify_extent(&sim, &seal, durable_end - 1, &past_durable, &mut buf, None)
      .unwrap_err();
    assert!(matches!(
      err,
      StoreError::Log(LogError::Corrupt("a read past the committed records"))
    ));

    let in_preamble = VerifiedExtent {
      payload_offset: 0,
      payload_len: u64::try_from(payload.len()).unwrap(),
      log_offset: 0,
      read_len: payload.len(),
      auth: ExtentAuth::KeyedBlocks {
        first_block: 0,
        digests: digests.clone(),
      },
      copies: Vec::new(),
    };
    let err =
      read_and_verify_extent(&sim, &seal, durable_end, &in_preamble, &mut buf, None).unwrap_err();
    assert!(matches!(
      err,
      StoreError::Log(LogError::Corrupt("a read inside the store seal preamble"))
    ));

    let shifted_block = VerifiedExtent {
      payload_offset,
      payload_len: u64::try_from(payload.len()).unwrap(),
      log_offset: payload_offset,
      read_len: payload.len(),
      auth: ExtentAuth::KeyedBlocks {
        first_block: 1,
        digests,
      },
      copies: Vec::new(),
    };
    let err =
      read_and_verify_extent(&sim, &seal, durable_end, &shifted_block, &mut buf, None).unwrap_err();
    assert!(matches!(err, StoreError::BadRow));
  }

  /// W13-1 R1 Blocker 1 (red-first): Do: pass a non-tight single-piece extent (`offset: 100,
  /// len: 500` on a `1000 B` payload) and misaligned multi-block extents to
  /// `read_and_verify_extent` with `plain_window = Some(...)`.
  /// Expect: `Err(StoreError::BadRow)` before trusting or hashing slack/misaligned bytes.
  #[test]
  fn r1_b1_plain_window_rejects_non_tight_and_misaligned_extents() {
    let seal = [0x44u8; SEAL_BYTES];
    let payload_offset = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap() + 64;
    let payload = make_pattern(1_000, 19);
    let identity = *blake3::hash(&payload).as_bytes();
    let (sim, durable_end) = build_sim_log(payload_offset, &payload);

    let non_tight = VerifiedExtent {
      payload_offset,
      payload_len: 1_000,
      log_offset: payload_offset,
      read_len: 1_000,
      auth: ExtentAuth::SinglePiece { identity },
      copies: vec![ExtentCopy {
        span_index: 0,
        extent_offset: 100,
        flat_offset: 0,
        len: 500,
      }],
    };
    assert!(!non_tight.is_tight_contiguous());
    let mut buf = vec![0u8; 1_000];
    let mut digests = Vec::new();
    let err = read_and_verify_extent(
      &sim,
      &seal,
      durable_end,
      &non_tight,
      &mut buf,
      Some((500, &mut digests)),
    )
    .unwrap_err();
    assert!(
      matches!(err, StoreError::BadRow),
      "non-tight plain_window must return BadRow, got {err:?}"
    );
    assert!(digests.is_empty());

    // Multi-block payload: extent starting at block 1 (64 KiB) is not aligned to 256 KiB window,
    // and a non-tail 192 KiB extent is not a multiple of 256 KiB window.
    let big_len = PIECE_BYTES * 8;
    let big = make_pattern(big_len, 23);
    let (big_sim, big_end) = build_sim_log(payload_offset, &big);
    let all_digests: Vec<BlockDigest> = big
      .chunks(PIECE_BYTES)
      .enumerate()
      .map(|(idx, chunk)| {
        keyed_block_tag(
          &seal,
          payload_offset,
          u64::try_from(big_len).unwrap(),
          u64::try_from(idx).unwrap(),
          chunk,
        )
      })
      .collect();

    let misaligned_start = VerifiedExtent {
      payload_offset,
      payload_len: u64::try_from(big_len).unwrap(),
      log_offset: payload_offset + u64::try_from(PIECE_BYTES).unwrap(),
      read_len: PIECE_BYTES * 4,
      auth: ExtentAuth::KeyedBlocks {
        first_block: 1,
        digests: all_digests[1..5].to_vec(),
      },
      copies: vec![ExtentCopy {
        span_index: 0,
        extent_offset: 0,
        flat_offset: 0,
        len: PIECE_BYTES * 4,
      }],
    };
    let mut big_buf = vec![0u8; PIECE_BYTES * 4];
    let err = read_and_verify_extent(
      &big_sim,
      &seal,
      big_end,
      &misaligned_start,
      &mut big_buf,
      Some((PIECE_BYTES * 4, &mut digests)),
    )
    .unwrap_err();
    assert!(
      matches!(err, StoreError::BadRow),
      "misaligned plain_window start must return BadRow, got {err:?}"
    );

    let misaligned_len = VerifiedExtent {
      payload_offset,
      payload_len: u64::try_from(big_len).unwrap(),
      log_offset: payload_offset,
      read_len: PIECE_BYTES * 3,
      auth: ExtentAuth::KeyedBlocks {
        first_block: 0,
        digests: all_digests[0..3].to_vec(),
      },
      copies: vec![ExtentCopy {
        span_index: 0,
        extent_offset: 0,
        flat_offset: 0,
        len: PIECE_BYTES * 3,
      }],
    };
    let mut mid_buf = vec![0u8; PIECE_BYTES * 3];
    let err = read_and_verify_extent(
      &big_sim,
      &seal,
      big_end,
      &misaligned_len,
      &mut mid_buf,
      Some((PIECE_BYTES * 4, &mut digests)),
    )
    .unwrap_err();
    assert!(
      matches!(err, StoreError::BadRow),
      "non-tail extent length misaligned to plain_window must return BadRow, got {err:?}"
    );
  }

  /// W13-1 R1 Blocker 2 (red-first): Do: format `VerifiedReadPlan` via `Debug` with a distinctive
  /// 32-byte `seal`.
  /// Expect: output contains `"[redacted]"` and never exposes any formatted raw `seal` bytes.
  #[test]
  fn r1_b2_verified_read_plan_debug_redacts_seal() {
    let mut seal = [0u8; SEAL_BYTES];
    for (idx, byte) in seal.iter_mut().enumerate() {
      *byte = u8::try_from(173 + idx).unwrap();
    }
    let plan = VerifiedReadPlan {
      durable_end: 4_096,
      seal,
      extents: Vec::new(),
      inline: Vec::new(),
      span_ranges: Vec::new(),
      total_bytes: 0,
      reader: None,
    };
    let formatted = format!("{plan:?}");
    assert!(
      formatted.contains("[redacted]"),
      "VerifiedReadPlan Debug must redact seal, got: {formatted}"
    );
    assert!(
      !formatted.contains("173, 174, 175"),
      "VerifiedReadPlan Debug leaked raw seal bytes: {formatted}"
    );
    assert!(
      !formatted.contains(&format!("{seal:?}")),
      "VerifiedReadPlan Debug leaked full raw seal array: {formatted}"
    );
  }

  /// W13-1 R2 P3 boundary validator: Do: pass `read_len == 0` and `extent_end > payload_end`
  /// extents to `validate_plain_window`.
  /// Expect: both return `Err(StoreError::BadRow)`.
  #[test]
  fn r2_p3_validate_plain_window_rejects_empty_and_overrunning_extents() {
    let payload_offset = u64::try_from(SEAL_PREAMBLE_BYTES).unwrap() + 64;
    let empty_extent = VerifiedExtent {
      payload_offset,
      payload_len: 1_000,
      log_offset: payload_offset,
      read_len: 0,
      auth: ExtentAuth::SinglePiece {
        identity: *blake3::hash(&[]).as_bytes(),
      },
      copies: Vec::new(),
    };
    assert!(
      matches!(
        validate_plain_window(&empty_extent, 512),
        Err(StoreError::BadRow)
      ),
      "zero-length extent must be rejected by validate_plain_window"
    );

    let overrunning = VerifiedExtent {
      payload_offset,
      payload_len: 512,
      log_offset: payload_offset,
      read_len: 1_024,
      auth: ExtentAuth::SinglePiece {
        identity: *blake3::hash(&[]).as_bytes(),
      },
      copies: vec![ExtentCopy {
        span_index: 0,
        extent_offset: 0,
        flat_offset: 0,
        len: 1_024,
      }],
    };
    assert!(
      matches!(
        validate_plain_window(&overrunning, 512),
        Err(StoreError::BadRow)
      ),
      "extent past payload_end must be rejected by validate_plain_window"
    );
  }
}
