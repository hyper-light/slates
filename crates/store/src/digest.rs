//! Off-owner parallel pre-digesting for `FORMAT = 4` keyed log sections (Wave 13.2 `W13.2-C1`,
//! §4.17.1).
//!
//! **Why this exists.** On large Git pushes, Mercurial unbundles, and Subversion loads, streaming
//! every payload through the single `StoreOwner` OS thread serialized three independent passes over
//! every byte: per-[`PIECE_BYTES`] keyed BLAKE3 `B`-row hashing, whole-section plain BLAKE3 `P`-row
//! hashing (`active.hasher`), and section payload CRC-32C. Offloading those three computations onto
//! `BulkPool` helpers in multi-MiB slabs cuts `StoreOwner` CPU work and cross-thread IPC hops by an
//! order of magnitude while keeping `FORMAT = 4` on-disk bytes (`SLSE`/`SLCS`/`SLCC`/`SLSF`),
//! `record.identity` (byte-105 unaligned keyed BLAKE3), `P`-rows, and `B`-rows bit-for-bit
//! identical to serial [`crate::store::Store::landing_part`].
//!
//! **Boundary discipline (`check-your-boundaries`, `no-leaked-secrets`).**
//! - [`PreDigestContext`] is minted solely by [`crate::store::Store::landing_section_predigest`]
//!   (and [`crate::owner::SlicedLanding::section_predigest`]) for predigestable keyed sections
//!   ([`SectionKind::Payload`] and [`SectionKind::Record`], refusing `Texts`, `Work`, and `Names`),
//!   and its `Debug` implementation redacts the 32-byte per-store `seal`.
//! - [`PreDigestedSlab`] is constructible **only** inside this module via
//!   [`PreDigestContext::digest_slab`] with immutable fields, so callers cannot forge mismatched
//!   `(bytes, plain, blocks, crc32c)` tuples or replay a slab across sections or stores.
//! - [`PlainBlake3CvStack`] wraps `blake3::hazmat` behind zero-panic checked arithmetic and
//!   explicit alignment guards (`offset % 1024 == 0`, power-of-two interior subtree bounds),
//!   handling `0 B`, `<= 1024 B`, `1025 B`, arbitrary partial tails, and mixed
//!   `part()`/`part_predigested()` sequences with zero panics under `panic = "abort"`.

use core::fmt;
use core::ops::Deref;
use core::sync::atomic::{AtomicU64, Ordering};

use blake3::hazmat::{
  ChainingValue, HasherExt, Mode, merge_subtrees_non_root, merge_subtrees_root,
};
use slates_machine::{Derived, derived};

use crate::log::{LogError, SEAL_BYTES, Seal, SectionKind};
use crate::staging::Identity;
use crate::store::{PIECE_BYTES, StoreError, keyed_block_tag};

/// Format: BLAKE3 leaf chunk width in bytes (`blake3::CHUNK_LEN = 1024`, BLAKE3 paper §2.1).
const CHUNK_LEN_U64: u64 = 1024;

/// Format: maximum BLAKE3 chaining-value stack depth for any input `< 2^64` bytes
/// (`64 - log2(1024) + 1 = 55`, matching `blake3` `MAX_DEPTH + 1` with lazy equal-pair collapsing;
/// BLAKE3 paper §2.1).
const MAX_CV_STACK_DEPTH: usize = 55;

/// Derived: double-buffer handoff factor matching `BulkPool` / `StoreOwner` overlap (one slab
/// writing to disk on `StoreOwner` while its successor pre-digests off-owner; R3).
const SLAB_HANDOFF_FACTOR: usize = 2;

/// Cache-line-padded `u64` atomic counter (`#[repr(align(128))]`, `AGENTS.md` §3) updated at most
/// once per pre-digested slab or text-plan batch, never on a per-item path.
#[repr(align(128))]
pub struct PaddedAtomicU64(AtomicU64);

impl PaddedAtomicU64 {
  /// Creates a zero-initialized padded atomic counter.
  #[must_use]
  pub const fn new() -> Self {
    Self(AtomicU64::new(0))
  }
}

impl Default for PaddedAtomicU64 {
  fn default() -> Self {
    Self::new()
  }
}

impl Deref for PaddedAtomicU64 {
  type Target = AtomicU64;

  fn deref(&self) -> &Self::Target {
    &self.0
  }
}

/// Non-vacuity counter: total section payload bytes landed through [`PreDigestedSlab`] via
/// [`crate::store::Store::landing_part_predigested`].
pub static STORE_PREDIGESTED_SLAB_BYTES: PaddedAtomicU64 = PaddedAtomicU64::new();

/// Derived multi-MiB maximum byte length for one [`PreDigestedSlab`]: rounds
/// `max(slates_mem::large::floor() * SLAB_HANDOFF_FACTOR, PIECE_BYTES)` up to a power of two so
/// every full interior slab is a valid BLAKE3 power-of-two subtree and an exact multiple of both
/// `blake3::CHUNK_LEN` (`1024 B`) and [`PIECE_BYTES`] (`64 KiB`) (`2 MiB` on 16 KiB Apple Silicon
/// pages, `512 KiB` on 4 KiB pages; R3).
#[must_use]
pub fn predigest_slab_cap() -> Derived<usize> {
  derived!(
    {
      let raw = slates_mem::large::floor()
        .saturating_mul(SLAB_HANDOFF_FACTOR)
        .max(PIECE_BYTES);
      raw.checked_next_power_of_two().unwrap_or(PIECE_BYTES)
    },
    "next_power_of_two(max(slates_mem::large::floor() * SLAB_HANDOFF_FACTOR, PIECE_BYTES))",
    [
      "slates_mem::large::floor",
      "SLAB_HANDOFF_FACTOR",
      "slates_store::store::PIECE_BYTES",
    ]
  )
}

/// Returns whether `kind` supports off-owner [`PreDigestedSlab`] streaming: strictly keyed
/// non-`Texts` sections ([`SectionKind::Payload`] and [`SectionKind::Record`]). `SectionKind::Texts`
/// is excluded because its bytes are buffered in RAM for pre-commit decoding; `Work` and `Names`
/// are unkeyed.
#[must_use]
pub(crate) const fn is_predigestable(kind: SectionKind) -> bool {
  matches!(kind, SectionKind::Payload | SectionKind::Record)
}

/// Sealed per-section context authorizing off-owner parallel pre-digesting of [`PreDigestedSlab`]s
/// for one active keyed section opened through [`crate::store::Store::landing_section_predigest`]
/// or [`crate::owner::SlicedLanding::section_predigest`].
///
/// Carries a monotonic per-section token (never reset on landing abandonment) so a slab digested
/// for an abandoned landing can never match a subsequent landing opened at the exact same log
/// offset, and `Debug` redacts the store's per-store `seal` key (`no-leaked-secrets`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PreDigestContext {
  section_offset: u64,
  section_len: u64,
  section_token: u64,
  kind: SectionKind,
  seal: Seal,
  slab_cap: usize,
}

/// Redacted placeholder for secret seal bytes in `Debug` output.
struct RedactedSeal;

impl fmt::Debug for RedactedSeal {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.write_str("[redacted]")
  }
}

impl fmt::Debug for PreDigestContext {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("PreDigestContext")
      .field("section_offset", &self.section_offset)
      .field("section_len", &self.section_len)
      .field("section_token", &self.section_token)
      .field("kind", &self.kind)
      .field("slab_cap", &self.slab_cap)
      .field("seal", &RedactedSeal)
      .finish()
  }
}

impl PreDigestContext {
  /// Constructs a sealed context for one open keyed section; private to `slates-store`.
  pub(crate) fn new(
    section_offset: u64,
    section_len: u64,
    kind: SectionKind,
    seal: [u8; SEAL_BYTES],
    section_token: u64,
  ) -> Result<Self, StoreError> {
    if !is_predigestable(kind) {
      return Err(StoreError::Log(LogError::OutOfOrder(
        "pre-digesting is only allowed on Payload or Record sections",
      )));
    }
    let slab_cap = predigest_slab_cap().get();
    Ok(Self {
      section_offset,
      section_len,
      section_token,
      kind,
      seal: Seal(seal),
      slab_cap,
    })
  }

  /// Exact byte offset in the changeset log where this section's body starts.
  #[must_use]
  pub const fn section_offset(&self) -> u64 {
    self.section_offset
  }

  /// Declared byte length of this open section.
  #[must_use]
  pub const fn section_len(&self) -> u64 {
    self.section_len
  }

  /// Section kind (`Payload` or `Record`).
  #[must_use]
  pub const fn kind(&self) -> SectionKind {
    self.kind
  }

  /// Derived maximum byte length allowed for one [`PreDigestedSlab`] in this section (R3).
  #[must_use]
  pub const fn slab_cap(&self) -> usize {
    self.slab_cap
  }

  /// Pre-digests `bytes` covering `[slab_offset, slab_offset + bytes.len())` of this section off
  /// `StoreOwner` in ONE L1D-hot [`PIECE_BYTES`] chunk pass (fusing plain BLAKE3, per-[`PIECE_BYTES`]
  /// keyed BLAKE3 `B`-row digests, and CRC-32C), returning an immutable [`PreDigestedSlab`].
  ///
  /// # Errors
  /// - [`StoreError::Sizing`] when `bytes.len() > self.slab_cap()` or memory reservation fails.
  /// - [`StoreError::Log`] (`OutOfOrder` / `TooLarge`) when `bytes` is empty, `slab_offset` is not
  ///   `1024`-byte aligned, `slab_offset + bytes.len() > self.section_len()`, or an interior
  ///   (non-final) slab is not a power-of-two multiple of `1024` bytes aligned to its own length.
  pub fn digest_slab(
    self,
    slab_offset: u64,
    bytes: Vec<u8>,
  ) -> Result<PreDigestedSlab, StoreError> {
    match self.digest_slab_cancellable(slab_offset, bytes, || false)? {
      Some(slab) => Ok(slab),
      None => Err(StoreError::Log(LogError::OutOfOrder(
        "pre-digested slab cancelled",
      ))),
    }
  }

  /// Cooperatively cancellable single-pass L1D-hot variant of [`Self::digest_slab`]: polls
  /// `is_cancelled` before starting and before every [`PIECE_BYTES`] (`64 KiB`) chunk, dropping
  /// `bytes` immediately and returning `Ok(None)` when cancelled so off-owner helpers stop work
  /// promptly on coordinator cancellation.
  ///
  /// # Errors
  /// Same validation and sizing refusals as [`Self::digest_slab`].
  pub fn digest_slab_cancellable(
    self,
    slab_offset: u64,
    bytes: Vec<u8>,
    mut is_cancelled: impl FnMut() -> bool,
  ) -> Result<Option<PreDigestedSlab>, StoreError> {
    let (_, is_final) = validate_slab_geometry(&self, slab_offset, bytes.len())?;
    if is_cancelled() {
      return Ok(None);
    }
    let mut plain_state = FusedPlainState::new(slab_offset, bytes.len(), is_final)?;
    let mut block_state = FusedBlockState::new(&self, slab_offset, bytes.len(), is_final)?;
    let mut crc32c = 0u32;
    for (chunk_idx, chunk) in bytes.chunks(PIECE_BYTES).enumerate() {
      if is_cancelled() {
        return Ok(None);
      }
      plain_state.update_chunk(chunk)?;
      block_state.update_chunk(&self, chunk_idx, chunk)?;
      crc32c = mantle_crc::crc32c_extend(crc32c, chunk);
    }
    Ok(Some(PreDigestedSlab {
      section_offset: self.section_offset,
      section_len: self.section_len,
      section_token: self.section_token,
      kind: self.kind,
      seal: self.seal,
      slab_offset,
      bytes,
      plain: plain_state.finish(),
      blocks: block_state.finish(),
      crc32c,
    }))
  }
}

/// Plain 256-bit BLAKE3 contribution computed for one [`PreDigestedSlab`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PlainDigest {
  /// Slab covered the entire section `[0..section_len]` (`0 < section_len <= slab_cap`); holds the
  /// exact root hash directly (including `<= 1024 B` single-chunk inputs).
  WholeRoot(Identity),
  /// One or more complete power-of-two subtree `(chaining_value, log2_chunks)` entries in
  /// left-to-right order, plus an optional partial `< 1024 B` final tail chunk CV.
  Subtrees {
    complete: Vec<(ChainingValue, u8)>,
    tail_cv: Option<ChainingValue>,
  },
}

/// Precomputed per-[`PIECE_BYTES`] keyed BLAKE3 `B`-row digests for one [`PreDigestedSlab`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PrecomputedBlocks {
  /// Single-piece section (`section_len <= PIECE_BYTES`), which writes no `B` rows.
  None,
  /// Multi-piece section slab aligned to [`PIECE_BYTES`] boundaries (`first_block..first_block +
  /// digests.len()`).
  Aligned {
    first_block: u64,
    digests: Vec<Identity>,
  },
  /// Multi-piece section slab not aligned to [`PIECE_BYTES`] (e.g. a small power-of-two
  /// `CHUNK_LEN`-aligned slab or a slab following an unaligned `part()`); `StoreOwner` feeds
  /// `bytes` into `BlockDigestAccumulator` for exact parity.
  Deferred,
}

/// Immutable section slab pre-digested off-owner against a [`PreDigestContext`].
///
/// Constructible exclusively via [`PreDigestContext::digest_slab`] or
/// [`PreDigestContext::digest_slab_cancellable`] so callers cannot forge mismatched
/// `(bytes, plain, blocks, crc32c)` metadata (`check-your-boundaries`).
pub struct PreDigestedSlab {
  section_offset: u64,
  section_len: u64,
  section_token: u64,
  kind: SectionKind,
  seal: Seal,
  slab_offset: u64,
  bytes: Vec<u8>,
  plain: PlainDigest,
  blocks: PrecomputedBlocks,
  crc32c: u32,
}

impl fmt::Debug for PreDigestedSlab {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("PreDigestedSlab")
      .field("section_offset", &self.section_offset)
      .field("section_len", &self.section_len)
      .field("section_token", &self.section_token)
      .field("kind", &self.kind)
      .field("slab_offset", &self.slab_offset)
      .field("len", &self.bytes.len())
      .field("crc32c", &self.crc32c)
      .field("seal", &RedactedSeal)
      .finish()
  }
}

impl PreDigestedSlab {
  /// Byte length of this slab's payload.
  #[must_use]
  pub fn len(&self) -> usize {
    self.bytes.len()
  }

  /// Always `false` because [`PreDigestContext::digest_slab`] refuses empty slabs.
  #[must_use]
  pub fn is_empty(&self) -> bool {
    self.bytes.is_empty()
  }

  /// Starting byte offset of this slab within its section body.
  #[must_use]
  pub const fn slab_offset(&self) -> u64 {
    self.slab_offset
  }

  /// Consumes the slab and returns its owned byte buffer (for reclaiming memory on cancellation).
  #[must_use]
  pub fn into_bytes(self) -> Vec<u8> {
    self.bytes
  }

  pub(crate) const fn section_offset(&self) -> u64 {
    self.section_offset
  }

  pub(crate) const fn section_len(&self) -> u64 {
    self.section_len
  }

  pub(crate) const fn section_token(&self) -> u64 {
    self.section_token
  }

  pub(crate) const fn kind(&self) -> SectionKind {
    self.kind
  }

  pub(crate) const fn seal(&self) -> Seal {
    self.seal
  }

  pub(crate) fn bytes(&self) -> &[u8] {
    &self.bytes
  }

  pub(crate) const fn plain(&self) -> &PlainDigest {
    &self.plain
  }

  pub(crate) const fn blocks(&self) -> &PrecomputedBlocks {
    &self.blocks
  }

  pub(crate) const fn crc32c(&self) -> u32 {
    self.crc32c
  }
}

/// Validates slab length, section bounds, `1024`-byte offset alignment, and power-of-two interior
/// subtree alignment before touching `blake3::hazmat`.
fn validate_slab_geometry(
  ctx: &PreDigestContext,
  slab_offset: u64,
  len: usize,
) -> Result<(u64, bool), StoreError> {
  if len == 0 {
    return Err(StoreError::Log(LogError::OutOfOrder(
      "an empty pre-digested slab",
    )));
  }
  if len > ctx.slab_cap {
    return Err(StoreError::Sizing("a pre-digested slab past the slab cap"));
  }
  let len_u64 = u64::try_from(len).map_err(|_| StoreError::Log(LogError::TooLarge))?;
  let slab_end = slab_offset
    .checked_add(len_u64)
    .ok_or(StoreError::Log(LogError::TooLarge))?;
  if slab_end > ctx.section_len {
    return Err(StoreError::Log(LogError::OutOfOrder(
      "a section's bytes past its length",
    )));
  }
  if slab_offset.checked_rem(CHUNK_LEN_U64) != Some(0) {
    return Err(StoreError::Log(LogError::OutOfOrder(
      "a pre-digested slab offset must be 1024-byte aligned",
    )));
  }
  let is_final = slab_end == ctx.section_len;
  if !is_final {
    validate_interior_slab(slab_offset, len, len_u64)?;
  }
  Ok((len_u64, is_final))
}

/// Validates that an interior (non-final) slab is a power-of-two multiple of `CHUNK_LEN` and that
/// `slab_offset` is aligned to `len_u64` (ensuring `len_u64 <= max_subtree_len(slab_offset)`).
fn validate_interior_slab(slab_offset: u64, len: usize, len_u64: u64) -> Result<(), StoreError> {
  if len < blake3::CHUNK_LEN || !len.is_power_of_two() {
    return Err(StoreError::Log(LogError::OutOfOrder(
      "an interior pre-digested slab must be a power-of-two multiple of 1024 bytes",
    )));
  }
  if slab_offset.checked_rem(len_u64) != Some(0) {
    return Err(StoreError::Log(LogError::OutOfOrder(
      "an interior pre-digested slab offset must align to its length",
    )));
  }
  Ok(())
}

/// Streaming plain-BLAKE3 accumulator driven in L1D-hot [`PIECE_BYTES`] chunks alongside
/// `keyed_block_tag` and `mantle_crc::crc32c_extend` inside
/// [`PreDigestContext::digest_slab_cancellable`] (`relentless-ceiling`).
enum FusedPlainState {
  /// Whole section `[0..section_len]` (`slab_offset == 0 && is_final`).
  Whole(blake3::Hasher),
  /// Aligned power-of-two interior slab (`!is_final`): streams `PIECE_BYTES` chunks into one
  /// offset-pinned `blake3::Hasher` and emits a single `(cv, level)` entry.
  Interior { hasher: blake3::Hasher, level: u8 },
  /// Non-offset-0 final tail slab (`slab_offset > 0 && is_final`): decomposes each L1D-hot chunk
  /// in place into complete power-of-two subtree CVs plus an optional `< 1024 B` trailing CV.
  FinalTail {
    pos: u64,
    complete: Vec<(ChainingValue, u8)>,
    tail_cv: Option<ChainingValue>,
  },
}

impl FusedPlainState {
  fn new(slab_offset: u64, len: usize, is_final: bool) -> Result<Self, StoreError> {
    if slab_offset == 0 && is_final {
      return Ok(Self::Whole(blake3::Hasher::new()));
    }
    if !is_final {
      let level = subtree_level(len)?;
      let mut hasher = blake3::Hasher::new();
      if slab_offset != 0 {
        hasher.set_input_offset(slab_offset);
      }
      return Ok(Self::Interior { hasher, level });
    }
    Ok(Self::FinalTail {
      pos: slab_offset,
      complete: Vec::new(),
      tail_cv: None,
    })
  }

  fn update_chunk(&mut self, chunk: &[u8]) -> Result<(), StoreError> {
    match self {
      Self::Whole(hasher) | Self::Interior { hasher, .. } => {
        hasher.update(chunk);
        Ok(())
      }
      Self::FinalTail {
        pos,
        complete,
        tail_cv,
      } => decompose_tail_chunk(pos, chunk, complete, tail_cv),
    }
  }

  fn finish(self) -> PlainDigest {
    match self {
      Self::Whole(hasher) => PlainDigest::WholeRoot(*hasher.finalize().as_bytes()),
      Self::Interior { hasher, level } => PlainDigest::Subtrees {
        complete: vec![(hasher.finalize_non_root(), level)],
        tail_cv: None,
      },
      Self::FinalTail {
        complete, tail_cv, ..
      } => PlainDigest::Subtrees { complete, tail_cv },
    }
  }
}

/// Streaming per-[`PIECE_BYTES`] keyed BLAKE3 `B`-row accumulator driven in the same L1D-hot chunk
/// pass as [`FusedPlainState`] and `mantle_crc::crc32c_extend`.
enum FusedBlockState {
  None,
  Deferred,
  Aligned {
    first_block: u64,
    digests: Vec<Identity>,
  },
}

impl FusedBlockState {
  fn new(
    ctx: &PreDigestContext,
    slab_offset: u64,
    bytes_len: usize,
    is_final: bool,
  ) -> Result<Self, StoreError> {
    let piece_cap = u64::try_from(PIECE_BYTES).map_err(|_| StoreError::BadRow)?;
    if ctx.section_len <= piece_cap {
      return Ok(Self::None);
    }
    let aligned_start = slab_offset.checked_rem(piece_cap) == Some(0);
    let aligned_len = is_final || bytes_len.checked_rem(PIECE_BYTES) == Some(0);
    if !aligned_start || !aligned_len {
      return Ok(Self::Deferred);
    }
    let first_block = slab_offset
      .checked_div(piece_cap)
      .ok_or(StoreError::BadRow)?;
    let block_count = bytes_len.div_ceil(PIECE_BYTES);
    let mut digests = Vec::new();
    digests
      .try_reserve_exact(block_count)
      .map_err(|_| StoreError::Sizing("pre-digested block digests past memory"))?;
    Ok(Self::Aligned {
      first_block,
      digests,
    })
  }

  fn update_chunk(
    &mut self,
    ctx: &PreDigestContext,
    chunk_index: usize,
    chunk: &[u8],
  ) -> Result<(), StoreError> {
    let Self::Aligned {
      first_block,
      digests,
    } = self
    else {
      return Ok(());
    };
    let idx_u64 = u64::try_from(chunk_index).map_err(|_| StoreError::BadRow)?;
    let block_idx = first_block.checked_add(idx_u64).ok_or(StoreError::BadRow)?;
    digests.push(keyed_block_tag(
      &ctx.seal.0,
      ctx.section_offset,
      ctx.section_len,
      block_idx,
      chunk,
    ));
    Ok(())
  }

  fn finish(self) -> PrecomputedBlocks {
    match self {
      Self::None => PrecomputedBlocks::None,
      Self::Deferred => PrecomputedBlocks::Deferred,
      Self::Aligned {
        first_block,
        digests,
      } => PrecomputedBlocks::Aligned {
        first_block,
        digests,
      },
    }
  }
}

/// Returns the largest power of two `<= value`, or `0` when `value == 0`.
fn prev_power_of_two_usize(value: usize) -> usize {
  if value == 0 {
    return 0;
  }
  let shift = usize::BITS
    .saturating_sub(1)
    .saturating_sub(value.leading_zeros());
  1usize.checked_shl(shift).unwrap_or(1)
}

/// Zero-panic equivalent of `blake3::hazmat::max_subtree_len`: returns `Ok(None)` at offset 0,
/// `Ok(Some(max_bytes))` for any non-zero `1024`-byte aligned offset, and `Err` on misalignment
/// or overflow.
fn max_subtree_len_checked(input_offset: u64) -> Result<Option<u64>, StoreError> {
  if input_offset == 0 {
    return Ok(None);
  }
  if input_offset.checked_rem(CHUNK_LEN_U64) != Some(0) {
    return Err(StoreError::Log(LogError::OutOfOrder(
      "unaligned BLAKE3 subtree offset",
    )));
  }
  let chunk_index = input_offset
    .checked_div(CHUNK_LEN_U64)
    .ok_or(StoreError::Log(LogError::TooLarge))?;
  let max_chunks = 1u64
    .checked_shl(chunk_index.trailing_zeros())
    .ok_or(StoreError::Log(LogError::TooLarge))?;
  let max_bytes = max_chunks
    .checked_mul(CHUNK_LEN_U64)
    .ok_or(StoreError::Log(LogError::TooLarge))?;
  Ok(Some(max_bytes))
}

/// Returns `log2(len / CHUNK_LEN)` for a power-of-two `CHUNK_LEN`-aligned `len >= CHUNK_LEN`.
fn subtree_level(len: usize) -> Result<u8, StoreError> {
  if len < blake3::CHUNK_LEN || !len.is_power_of_two() {
    return Err(StoreError::Log(LogError::OutOfOrder(
      "BLAKE3 subtree length must be a power-of-two multiple of 1024 bytes",
    )));
  }
  let chunks = len
    .checked_div(blake3::CHUNK_LEN)
    .ok_or(StoreError::Log(LogError::TooLarge))?;
  u8::try_from(chunks.trailing_zeros()).map_err(|_| StoreError::Log(LogError::TooLarge))
}

/// Zero-panic wrapper around `blake3::hazmat::HasherExt` enforcing every non-empty and subtree
/// alignment precondition before invoking `blake3::hazmat`.
fn hash_aligned_subtree_cv(offset: u64, bytes: &[u8]) -> Result<ChainingValue, StoreError> {
  if bytes.is_empty() {
    return Err(StoreError::Log(LogError::OutOfOrder(
      "empty BLAKE3 subtree",
    )));
  }
  let len_u64 = u64::try_from(bytes.len()).map_err(|_| StoreError::Log(LogError::TooLarge))?;
  if let Some(max_len) = max_subtree_len_checked(offset)?
    && len_u64 > max_len
  {
    return Err(StoreError::Log(LogError::OutOfOrder(
      "BLAKE3 subtree exceeds offset alignment bound",
    )));
  }
  let mut hasher = blake3::Hasher::new();
  if offset != 0 {
    hasher.set_input_offset(offset);
  }
  hasher.update(bytes);
  Ok(hasher.finalize_non_root())
}

/// Decomposes one L1D-hot `1024`-byte aligned chunk of a final tail slab at `*pos > 0` into
/// complete power-of-two subtree CVs plus an optional `< 1024 B` trailing chunk CV.
fn decompose_tail_chunk(
  pos: &mut u64,
  mut rest: &[u8],
  complete: &mut Vec<(ChainingValue, u8)>,
  tail_cv: &mut Option<ChainingValue>,
) -> Result<(), StoreError> {
  while !rest.is_empty() {
    if rest.len() < blake3::CHUNK_LEN {
      *tail_cv = Some(hash_aligned_subtree_cv(*pos, rest)?);
      let step_u64 = u64::try_from(rest.len()).map_err(|_| StoreError::Log(LogError::TooLarge))?;
      *pos = pos
        .checked_add(step_u64)
        .ok_or(StoreError::Log(LogError::TooLarge))?;
      break;
    }
    let take = next_aligned_subtree_take(*pos, rest.len())?;
    let level = subtree_level(take)?;
    let (head, next_rest) = rest
      .split_at_checked(take)
      .ok_or(StoreError::Log(LogError::TooLarge))?;
    let cv = hash_aligned_subtree_cv(*pos, head)?;
    complete
      .try_reserve(1)
      .map_err(|_| StoreError::Sizing("pre-digested plain CVs past memory"))?;
    complete.push((cv, level));
    let step_u64 = u64::try_from(take).map_err(|_| StoreError::Log(LogError::TooLarge))?;
    *pos = pos
      .checked_add(step_u64)
      .ok_or(StoreError::Log(LogError::TooLarge))?;
    rest = next_rest;
  }
  Ok(())
}

/// Largest power-of-two `CHUNK_LEN`-aligned byte length `<= available` that fits inside
/// `max_subtree_len(pos)`.
fn next_aligned_subtree_take(pos: u64, available: usize) -> Result<usize, StoreError> {
  let limit = match max_subtree_len_checked(pos)? {
    Some(max_len) => available.min(usize::try_from(max_len).unwrap_or(usize::MAX)),
    None => available,
  };
  Ok(prev_power_of_two_usize(limit))
}

/// Streaming plain 256-bit BLAKE3 accumulator accepting both arbitrary byte slices
/// ([`Self::update`]) and pre-digested [`PreDigestedSlab`] chaining values
/// ([`Self::push_predigested`]), bit-for-bit equivalent to `blake3::Hasher` with zero panics.
///
/// Maintains a stack of complete power-of-two subtree `(cv, level)` entries (`<= 55` entries)
/// using lazy equal-pair collapsing: equal-level sibling pairs at the top of the stack are merged
/// strictly *before* any subsequent subtree, byte, or partial tail arrives, so the top-most root
/// parent merge is never prematurely folded as a non-root node.
#[derive(Debug, Default)]
pub(crate) struct PlainBlake3CvStack {
  stack: Vec<(ChainingValue, u8)>,
  total_bytes: u64,
  partial_chunk: Vec<u8>,
  whole_root: Option<Identity>,
  final_tail_cv: Option<ChainingValue>,
}

impl PlainBlake3CvStack {
  /// Creates an empty plain BLAKE3 accumulator.
  pub(crate) fn new() -> Self {
    Self::default()
  }

  /// Validates that `slab` can be pushed onto this accumulator without mutating state.
  pub(crate) fn validate_predigested(&self, slab: &PreDigestedSlab) -> Result<(), StoreError> {
    if slab.slab_offset() != self.total_bytes {
      return Err(StoreError::Log(LogError::OutOfOrder(
        "pre-digested slab offset does not match section cursor",
      )));
    }
    if self.whole_root.is_some() || self.final_tail_cv.is_some() {
      return Err(StoreError::Log(LogError::OutOfOrder(
        "pre-digested slab past finalized tail",
      )));
    }
    let len_u64 =
      u64::try_from(slab.bytes().len()).map_err(|_| StoreError::Log(LogError::TooLarge))?;
    let _ = self
      .total_bytes
      .checked_add(len_u64)
      .ok_or(StoreError::Log(LogError::TooLarge))?;
    match slab.plain() {
      PlainDigest::WholeRoot(_) => {
        if self.total_bytes != 0 || !self.stack.is_empty() || !self.partial_chunk.is_empty() {
          return Err(StoreError::Log(LogError::OutOfOrder(
            "whole-section pre-digested slab not at offset 0",
          )));
        }
      }
      PlainDigest::Subtrees { complete, tail_cv } => {
        if !self.partial_chunk.is_empty() && self.partial_chunk.len() != blake3::CHUNK_LEN {
          return Err(StoreError::Log(LogError::OutOfOrder(
            "pre-digested slab after unaligned partial chunk",
          )));
        }
        if tail_cv.is_some()
          && complete.is_empty()
          && self.stack.is_empty()
          && self.partial_chunk.is_empty()
        {
          return Err(StoreError::Log(LogError::OutOfOrder(
            "non-root tail CV without preceding chunks",
          )));
        }
      }
    }
    Ok(())
  }

  /// Appends a validated [`PreDigestedSlab`]'s plain BLAKE3 contribution in O(log N) parent merges.
  pub(crate) fn push_predigested(&mut self, slab: &PreDigestedSlab) -> Result<(), StoreError> {
    self.validate_predigested(slab)?;
    let len_u64 =
      u64::try_from(slab.bytes().len()).map_err(|_| StoreError::Log(LogError::TooLarge))?;
    match slab.plain() {
      PlainDigest::WholeRoot(root) => {
        self.whole_root = Some(*root);
        self.total_bytes = len_u64;
        Ok(())
      }
      PlainDigest::Subtrees { complete, tail_cv } => {
        if self.partial_chunk.len() == blake3::CHUNK_LEN {
          self.flush_partial_chunk()?;
        }
        for &(cv, level) in complete {
          self.push_complete_cv(cv, level)?;
        }
        if let Some(tail) = *tail_cv {
          self.collapse_equal_pairs();
          self.final_tail_cv = Some(tail);
        }
        self.total_bytes = self
          .total_bytes
          .checked_add(len_u64)
          .ok_or(StoreError::Log(LogError::TooLarge))?;
        Ok(())
      }
    }
  }

  /// Feeds arbitrary raw `bytes` (regular [`crate::store::Store::landing_part`] path or mixed
  /// mode) into the accumulator using multi-chunk SIMD subtrees whenever possible.
  pub(crate) fn update(&mut self, mut bytes: &[u8]) -> Result<(), StoreError> {
    if bytes.is_empty() {
      return Ok(());
    }
    if self.whole_root.is_some() || self.final_tail_cv.is_some() {
      return Err(StoreError::Log(LogError::OutOfOrder(
        "section bytes past a finalized pre-digested slab",
      )));
    }
    self.fill_partial_chunk(&mut bytes)?;
    self.push_full_subtrees(&mut bytes)?;
    if !bytes.is_empty() {
      if self.partial_chunk.len() == blake3::CHUNK_LEN {
        self.flush_partial_chunk()?;
      }
      self.partial_chunk.extend_from_slice(bytes);
      let added = u64::try_from(bytes.len()).map_err(|_| StoreError::Log(LogError::TooLarge))?;
      self.total_bytes = self
        .total_bytes
        .checked_add(added)
        .ok_or(StoreError::Log(LogError::TooLarge))?;
    }
    Ok(())
  }

  /// Completes any buffered partial chunk from the front of `bytes`, flushing it as a complete
  /// chunk CV whenever bytes still remain after it.
  fn fill_partial_chunk(&mut self, bytes: &mut &[u8]) -> Result<(), StoreError> {
    if self.partial_chunk.is_empty() {
      return Ok(());
    }
    if self.partial_chunk.len() == blake3::CHUNK_LEN {
      return self.flush_partial_chunk();
    }
    let room = blake3::CHUNK_LEN.saturating_sub(self.partial_chunk.len());
    let take = bytes.len().min(room);
    let (head, tail) = bytes
      .split_at_checked(take)
      .ok_or(StoreError::Log(LogError::TooLarge))?;
    self.partial_chunk.extend_from_slice(head);
    let added = u64::try_from(take).map_err(|_| StoreError::Log(LogError::TooLarge))?;
    self.total_bytes = self
      .total_bytes
      .checked_add(added)
      .ok_or(StoreError::Log(LogError::TooLarge))?;
    *bytes = tail;
    if self.partial_chunk.len() == blake3::CHUNK_LEN && !bytes.is_empty() {
      self.flush_partial_chunk()?;
    }
    Ok(())
  }

  /// Hashes aligned power-of-two subtrees directly from `bytes` while leaving `1..=CHUNK_LEN`
  /// trailing bytes for `partial_chunk`.
  fn push_full_subtrees(&mut self, bytes: &mut &[u8]) -> Result<(), StoreError> {
    while bytes.len() > blake3::CHUNK_LEN {
      let max_take = bytes.len().saturating_sub(1);
      let take = next_aligned_subtree_take(self.total_bytes, max_take)?;
      let level = subtree_level(take)?;
      let (head, tail) = bytes
        .split_at_checked(take)
        .ok_or(StoreError::Log(LogError::TooLarge))?;
      let cv = hash_aligned_subtree_cv(self.total_bytes, head)?;
      self.push_complete_cv(cv, level)?;
      let step_u64 = u64::try_from(take).map_err(|_| StoreError::Log(LogError::TooLarge))?;
      self.total_bytes = self
        .total_bytes
        .checked_add(step_u64)
        .ok_or(StoreError::Log(LogError::TooLarge))?;
      *bytes = tail;
    }
    Ok(())
  }

  /// Flushes a full `CHUNK_LEN`-byte `partial_chunk` into the CV stack as a level-0 subtree.
  fn flush_partial_chunk(&mut self) -> Result<(), StoreError> {
    let offset = self
      .total_bytes
      .checked_sub(CHUNK_LEN_U64)
      .ok_or(StoreError::Log(LogError::TooLarge))?;
    let cv = hash_aligned_subtree_cv(offset, &self.partial_chunk)?;
    self.partial_chunk.clear();
    self.push_complete_cv(cv, 0)
  }

  /// Collapses any equal-level sibling pairs at the top of `self.stack`, then pushes `(cv, level)`.
  fn push_complete_cv(&mut self, cv: ChainingValue, level: u8) -> Result<(), StoreError> {
    self.collapse_equal_pairs();
    if let Some(&(_, top_level)) = self.stack.last()
      && level > top_level
    {
      return Err(StoreError::Log(LogError::OutOfOrder(
        "BLAKE3 subtree level exceeds stack alignment",
      )));
    }
    if self.stack.len() >= MAX_CV_STACK_DEPTH {
      return Err(StoreError::Log(LogError::TooLarge));
    }
    self.stack.push((cv, level));
    Ok(())
  }

  /// Merges equal-level sibling pairs at the top of `self.stack` into non-root parent CVs.
  fn collapse_equal_pairs(&mut self) {
    while let [.., (_, left_level), (_, right_level)] = self.stack.as_slice() {
      if left_level != right_level {
        break;
      }
      let Some((right_cv, _)) = self.stack.pop() else {
        break;
      };
      let Some((left_cv, level)) = self.stack.pop() else {
        break;
      };
      let parent = merge_subtrees_non_root(&left_cv, &right_cv, Mode::Hash);
      self.stack.push((parent, level.saturating_add(1)));
    }
  }

  /// Finalizes the accumulated plain 256-bit BLAKE3 digest with exact parity to `blake3::hash`.
  pub(crate) fn finalize(mut self) -> Result<Identity, StoreError> {
    if let Some(root) = self.whole_root {
      return Ok(root);
    }
    if self.stack.is_empty() && self.final_tail_cv.is_none() {
      return Ok(*blake3::hash(&self.partial_chunk).as_bytes());
    }
    let mut right = self.take_rightmost_cv()?;
    while self.stack.len() > 1 {
      let Some((left, _)) = self.stack.pop() else {
        break;
      };
      right = merge_subtrees_non_root(&left, &right, Mode::Hash);
    }
    let (left, _) = self
      .stack
      .pop()
      .ok_or(StoreError::Log(LogError::OutOfOrder(
        "incomplete BLAKE3 chaining-value stack",
      )))?;
    Ok(*merge_subtrees_root(&left, &right, Mode::Hash).as_bytes())
  }

  /// Pops or computes the rightmost subtree chaining value for [`Self::finalize`].
  fn take_rightmost_cv(&mut self) -> Result<ChainingValue, StoreError> {
    if let Some(tail) = self.final_tail_cv.take() {
      return Ok(tail);
    }
    if !self.partial_chunk.is_empty() {
      self.collapse_equal_pairs();
      let partial_u64 =
        u64::try_from(self.partial_chunk.len()).map_err(|_| StoreError::Log(LogError::TooLarge))?;
      let offset = self
        .total_bytes
        .checked_sub(partial_u64)
        .ok_or(StoreError::Log(LogError::TooLarge))?;
      return hash_aligned_subtree_cv(offset, &self.partial_chunk);
    }
    self
      .stack
      .pop()
      .map(|(cv, _)| cv)
      .ok_or(StoreError::Log(LogError::OutOfOrder(
        "empty BLAKE3 chaining-value stack",
      )))
  }
}

/// Records `bytes` written through [`crate::store::Store::landing_part_predigested`] into
/// [`STORE_PREDIGESTED_SLAB_BYTES`].
pub(crate) fn record_predigested_slab_bytes(bytes: u64) {
  STORE_PREDIGESTED_SLAB_BYTES.fetch_add(bytes, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
  use super::*;

  fn pattern_bytes(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
      .map(|idx| {
        let mixed = idx
          .wrapping_mul(31)
          .wrapping_add(idx >> 7)
          .wrapping_add(usize::from(seed));
        u8::try_from(mixed & 0xFF).unwrap_or(0)
      })
      .collect()
  }

  fn assert_raw_stack_matches(data: &[u8], expected: &Identity) {
    let mut raw_stack = PlainBlake3CvStack::new();
    let mut pos = 0usize;
    for step in [1usize, 7, 1023, 1024, 1025, 65_536, 131_072] {
      if pos >= data.len() {
        break;
      }
      let end = (pos + step).min(data.len());
      raw_stack.update(&data[pos..end]).unwrap();
      pos = end;
    }
    if pos < data.len() {
      raw_stack.update(&data[pos..]).unwrap();
    }
    assert_eq!(
      raw_stack.finalize().unwrap(),
      *expected,
      "raw len={}",
      data.len()
    );
  }

  fn assert_predigest_slabs_match(data: &[u8], expected: &Identity, seal: [u8; SEAL_BYTES]) {
    let slab_cap = predigest_slab_cap().get();
    for step in [1024usize, 4096, PIECE_BYTES, slab_cap] {
      if step > slab_cap {
        continue;
      }
      let ctx = PreDigestContext::new(
        160,
        u64::try_from(data.len()).unwrap(),
        SectionKind::Payload,
        seal,
        1,
      )
      .unwrap();
      let mut stack = PlainBlake3CvStack::new();
      let mut offset = 0usize;
      while offset < data.len() {
        let take = step.min(data.len() - offset);
        let slice = &data[offset..offset + take];
        let slab = ctx
          .digest_slab(u64::try_from(offset).unwrap(), slice.to_vec())
          .unwrap();
        assert_eq!(slab.crc32c(), mantle_crc::crc32c(slice));
        stack.push_predigested(&slab).unwrap();
        offset += take;
      }
      assert_eq!(
        stack.finalize().unwrap(),
        *expected,
        "predigested len={} step={step}",
        data.len()
      );
    }
  }

  /// Do: hash inputs across all BLAKE3 tree boundaries (`0 B` through `> 2 MiB`) via
  /// [`PreDigestContext::digest_slab`] and [`PlainBlake3CvStack`]. Expect: exact bit-for-bit
  /// equality with `blake3::hash` and `keyed_block_tag` on every length and slab size.
  #[test]
  fn cv_stack_matches_blake3_across_all_boundaries_and_slab_sizes() {
    let seal = [0x5Au8; SEAL_BYTES];
    let slab_cap = predigest_slab_cap().get();
    assert!(slab_cap >= PIECE_BYTES && slab_cap.is_power_of_two());
    assert_eq!(CHUNK_LEN_U64, u64::try_from(blake3::CHUNK_LEN).unwrap());

    let lengths = [
      0usize,
      1,
      513,
      1023,
      1024,
      1025,
      2047,
      2048,
      2049,
      3072,
      4095,
      4096,
      4097,
      7168,
      8192,
      12_288,
      65_535,
      65_536,
      65_537,
      131_072,
      131_073,
      slab_cap,
      slab_cap + 1,
      slab_cap + 1025,
      slab_cap * 2 + 131_073,
    ];
    for len in lengths {
      let data = pattern_bytes(len, 0x11);
      let expected = *blake3::hash(&data).as_bytes();
      assert_raw_stack_matches(&data, &expected);
      if len > 0 {
        assert_predigest_slabs_match(&data, &expected, seal);
      }
    }
  }

  /// Do: interleave raw `update()` pieces and `PreDigestedSlab`s on the same section (including a
  /// non-power-of-two final tail starting at offset `1024` where `max_subtree_len(1024) == 1024`).
  /// Expect: exact bit-for-bit match with `blake3::hash` and zero panics.
  #[test]
  fn cv_stack_handles_mixed_raw_and_predigested_plus_unaligned_tail_offset() {
    let seal = [0x33u8; SEAL_BYTES];
    // Case 1: offset 1024 + 2000-byte final tail (`len > max_subtree_len(1024) = 1024`).
    let data = pattern_bytes(3024, 0x22);
    let ctx = PreDigestContext::new(256, 3024, SectionKind::Payload, seal, 1).unwrap();
    let mut stack = PlainBlake3CvStack::new();
    let slab0 = ctx.digest_slab(0, data[..1024].to_vec()).unwrap();
    let slab1 = ctx.digest_slab(1024, data[1024..].to_vec()).unwrap();
    stack.push_predigested(&slab0).unwrap();
    stack.push_predigested(&slab1).unwrap();
    assert_eq!(stack.finalize().unwrap(), *blake3::hash(&data).as_bytes());

    // Case 2: raw 500 + raw 524 (= 1024) -> predigested(1024, 1024) -> predigested(2048, 2048) -> raw 777.
    let mixed = pattern_bytes(4873, 0x44);
    let ctx2 = PreDigestContext::new(512, 4873, SectionKind::Record, seal, 2).unwrap();
    let mut stack2 = PlainBlake3CvStack::new();
    stack2.update(&mixed[..500]).unwrap();
    stack2.update(&mixed[500..1024]).unwrap();
    let s1 = ctx2.digest_slab(1024, mixed[1024..2048].to_vec()).unwrap();
    let s2 = ctx2.digest_slab(2048, mixed[2048..4096].to_vec()).unwrap();
    stack2.push_predigested(&s1).unwrap();
    stack2.push_predigested(&s2).unwrap();
    stack2.update(&mixed[4096..]).unwrap();
    assert_eq!(stack2.finalize().unwrap(), *blake3::hash(&mixed).as_bytes());

    // Case 3: predigested(0, 2048) -> raw 1 B (exercises lazy equal-pair collapse before tail).
    let edge = pattern_bytes(2049, 0x55);
    let ctx3 = PreDigestContext::new(512, 2049, SectionKind::Payload, seal, 3).unwrap();
    let mut stack3 = PlainBlake3CvStack::new();
    stack3
      .push_predigested(&ctx3.digest_slab(0, edge[..1024].to_vec()).unwrap())
      .unwrap();
    stack3
      .push_predigested(&ctx3.digest_slab(1024, edge[1024..2048].to_vec()).unwrap())
      .unwrap();
    stack3.update(&edge[2048..]).unwrap();
    assert_eq!(stack3.finalize().unwrap(), *blake3::hash(&edge).as_bytes());
  }

  /// Do: format [`PreDigestContext`] and [`PreDigestedSlab`] with `{:?}` and `{:#?}`. Expect:
  /// output contains `"[redacted]"` and never exposes any seal bytes (`no-leaked-secrets`).
  #[test]
  fn predigest_context_and_slab_debug_redact_seal() {
    let seal = [
      0xDE, 0xAD, 0xBE, 0xEF, 0xCA, 0xFE, 0xBA, 0xBE, 0x13, 0x37, 0x42, 0x99, 0xA1, 0xB2, 0xC3,
      0xD4, 0xE5, 0xF6, 0x77, 0x88, 0x9A, 0xAB, 0xBC, 0xCD, 0xDE, 0xEF, 0xF0, 0x19, 0x28, 0x37,
      0x46, 0x55,
    ];
    let ctx = PreDigestContext::new(4096, 2048, SectionKind::Payload, seal, 9).unwrap();
    let slab = ctx.digest_slab(0, vec![0x11; 2048]).unwrap();
    for rendered in [
      format!("{ctx:?}"),
      format!("{ctx:#?}"),
      format!("{slab:?}"),
      format!("{slab:#?}"),
    ] {
      assert!(
        rendered.contains("[redacted]"),
        "expected [redacted] in {rendered}"
      );
      for forbidden in ["222", "173", "190", "239", "deadbeef", "DEADBEEF", "0xde"] {
        assert!(
          !rendered.contains(forbidden),
          "seal marker {forbidden:?} leaked in {rendered}"
        );
      }
    }
  }

  fn assert_hostile_kinds_and_sizes(
    seal: [u8; SEAL_BYTES],
    ctx: PreDigestContext,
    slab_cap: usize,
  ) {
    for kind in [SectionKind::Texts, SectionKind::Work, SectionKind::Names] {
      assert!(matches!(
        PreDigestContext::new(128, 4096, kind, seal, 1),
        Err(StoreError::Log(LogError::OutOfOrder(_)))
      ));
    }
    assert!(matches!(
      ctx.digest_slab(0, Vec::new()),
      Err(StoreError::Log(LogError::OutOfOrder(_)))
    ));
    assert!(matches!(
      ctx.digest_slab(0, vec![0u8; slab_cap + 1]),
      Err(StoreError::Sizing(_))
    ));
  }

  fn assert_slab_out_of_order(result: Result<PreDigestedSlab, StoreError>) {
    assert!(matches!(
      result,
      Err(StoreError::Log(LogError::OutOfOrder(_)))
    ));
  }

  fn assert_hostile_offsets_and_bounds(ctx: PreDigestContext, total: u64) {
    for bad_offset in [1u64, 512, 1023, 1025] {
      assert_slab_out_of_order(ctx.digest_slab(bad_offset, vec![0u8; 1024]));
    }
    assert!(matches!(
      ctx.digest_slab(u64::MAX - 512, vec![0u8; 1024]),
      Err(StoreError::Log(LogError::TooLarge))
    ));
    assert_slab_out_of_order(ctx.digest_slab(total, vec![0u8; 1024]));
  }

  fn assert_hostile_interior_lens(ctx: PreDigestContext) {
    for bad_len in [512usize, 1023, 1536, 3072, PIECE_BYTES + 1024] {
      assert_slab_out_of_order(ctx.digest_slab(0, vec![0u8; bad_len]));
    }
    for (offset, len) in [(1024u64, 2048usize), (2048, 4096)] {
      assert_slab_out_of_order(ctx.digest_slab(offset, vec![0u8; len]));
    }
  }

  fn assert_hostile_cv_stack_transitions(seal: [u8; SEAL_BYTES], ctx: PreDigestContext) {
    let mut stack = PlainBlake3CvStack::new();
    let slab_at_1024 = ctx.digest_slab(1024, vec![0u8; 1024]).unwrap();
    assert!(matches!(
      stack.push_predigested(&slab_at_1024),
      Err(StoreError::Log(LogError::OutOfOrder(_)))
    ));
    stack.update(&[1u8; 500]).unwrap();
    assert!(matches!(
      stack.push_predigested(&slab_at_1024),
      Err(StoreError::Log(LogError::OutOfOrder(_)))
    ));
    let small_ctx = PreDigestContext::new(128, 1000, SectionKind::Payload, seal, 2).unwrap();
    let whole = small_ctx.digest_slab(0, vec![9u8; 1000]).unwrap();
    let mut done_stack = PlainBlake3CvStack::new();
    done_stack.push_predigested(&whole).unwrap();
    assert!(matches!(
      done_stack.update(b"extra"),
      Err(StoreError::Log(LogError::OutOfOrder(_)))
    ));
  }

  /// Do: submit hostile inputs (non-keyed/`Texts` kind, empty slab, past-cap slab, misaligned
  /// offset, non-power-of-two interior slab, unaligned power-of-two interior slab, `u64` overflow,
  /// past-length, out-of-order offset, post-finalized bytes). Expect: typed [`StoreError`]
  /// refusals with zero panics.
  #[test]
  fn hostile_predigest_inputs_refuse_without_panicking() {
    let seal = [0x77u8; SEAL_BYTES];
    let slab_cap = predigest_slab_cap().get();
    let total = u64::try_from(slab_cap * 4).unwrap();
    let ctx = PreDigestContext::new(128, total, SectionKind::Payload, seal, 1).unwrap();
    assert_hostile_kinds_and_sizes(seal, ctx, slab_cap);
    assert_hostile_offsets_and_bounds(ctx, total);
    assert_hostile_interior_lens(ctx);
    assert_hostile_cv_stack_transitions(seal, ctx);
  }

  /// Do: invoke [`PreDigestContext::digest_slab_cancellable`] with immediate cancellation,
  /// mid-slab cancellation after 2 [`PIECE_BYTES`] chunks, and uncancelled execution. Expect:
  /// immediate/mid-slab cancellations stop promptly returning `Ok(None)` without hashing trailing
  /// chunks, while uncancelled execution matches `digest_slab` bit-for-bit.
  #[test]
  fn digest_slab_cancellable_stops_between_chunks_and_matches_uncancelled() {
    let seal = [0x61u8; SEAL_BYTES];
    let slab_len = (PIECE_BYTES * 8).min(predigest_slab_cap().get());
    let data = pattern_bytes(slab_len, 0x3A);
    let ctx = PreDigestContext::new(
      512,
      u64::try_from(slab_len * 2).unwrap(),
      SectionKind::Payload,
      seal,
      42,
    )
    .unwrap();

    // Immediate cancel before first chunk.
    let mut immediate_polls = 0usize;
    let immediate = ctx
      .digest_slab_cancellable(0, data.clone(), || {
        immediate_polls += 1;
        true
      })
      .unwrap();
    assert!(immediate.is_none());
    assert_eq!(immediate_polls, 1);

    // Mid-slab cancel after 2 chunks (1 pre-loop + 2 chunk checks + 1 cancelling check = 4).
    let mut polls = 0usize;
    let mid = ctx
      .digest_slab_cancellable(0, data.clone(), || {
        polls += 1;
        polls > 3
      })
      .unwrap();
    assert!(mid.is_none());
    assert_eq!(polls, 4);

    // Uncancelled matches `digest_slab` bit-for-bit.
    let expected = ctx.digest_slab(0, data.clone()).unwrap();
    let actual = ctx
      .digest_slab_cancellable(0, data, || false)
      .unwrap()
      .unwrap();
    assert_eq!(actual.plain(), expected.plain());
    assert_eq!(actual.blocks(), expected.blocks());
    assert_eq!(actual.crc32c(), expected.crc32c());
    assert_eq!(actual.section_token(), 42);
  }
}
