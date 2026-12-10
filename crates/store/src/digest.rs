//! Off-owner parallel pre-digesting for `FORMAT = 4` log sections (keyed `Payload`/`Record` and
//! unkeyed `Names`), Wave 13.2 `W13.2-C1` and `W13.2-C2`, §4.17.1.
//!
//! **Why this exists.** On large Git pushes, Mercurial unbundles, and Subversion loads, streaming
//! every payload through the single `StoreOwner` OS thread serialized four independent passes over
//! every byte: per-[`PIECE_BYTES`] keyed BLAKE3 `B`-row hashing, whole-section plain BLAKE3 `P`-row
//! hashing (`active.hasher`), section payload CRC-32C, and the record's own keyed BLAKE3 identity.
//! Offloading all four onto `BulkPool` helpers in multi-MiB slabs leaves `StoreOwner` the write, a
//! few parent merges and fewer than two chunks of hashing a slab, while keeping `FORMAT = 4`
//! on-disk bytes (`SLSE`/`SLCS`/`SLCC`/`SLSF`), `record.identity`, `P`-rows, and `B`-rows
//! bit-for-bit identical to serial [`crate::store::Store::landing_part`].
//!
//! **The record's identity off its owner (Wave 13.2 `W13.2-C2`).** A record's identity is one keyed
//! BLAKE3 stream over its file offset, its header and every section's label and bytes, so a
//! section's first byte lies at no chunk boundary (the first section's at byte 105). BLAKE3's tree
//! depends only on a byte's place in the stream (paper §2.1), and the section's place is known when
//! it opens. So a helper hashes every whole chunk its slab covers at the chunk's own stream offset
//! and folds them to the fewest aligned subtrees ([`IdentityForest`]); the owner feeds the bytes
//! before the first whole chunk, pushes the subtrees, and feeds the bytes after the last one
//! ([`KeyedBlake3CvStack`]).
//!
//! **Boundary discipline (`check-your-boundaries`, `no-leaked-secrets`).**
//! - [`PreDigestContext`] is minted solely by [`crate::store::Store::landing_section_predigest`]
//!   (and [`crate::owner::SlicedLanding::section_predigest`]) for predigestable sections: the keyed
//!   [`SectionKind::Payload`] and [`SectionKind::Record`], and the unkeyed [`SectionKind::Names`],
//!   whose slabs carry no `P` or `B` digest ([`SectionDigests::Unkeyed`]). `Texts` and `Work` are
//!   refused. Its `Debug` implementation redacts the 32-byte per-store `seal`.
//! - [`PreDigestedSlab`] is constructible **only** inside this module via
//!   [`PreDigestContext::digest_slab`] with immutable fields, so callers cannot forge mismatched
//!   `(bytes, digests, crc32c, identity)` tuples or replay a slab across sections or stores.
//! - [`SubtreeStack`], which [`PlainBlake3CvStack`] and [`KeyedBlake3CvStack`] share, wraps
//!   `blake3::hazmat` behind zero-panic checked arithmetic and explicit alignment guards
//!   (`offset % 1024 == 0`, power-of-two interior subtree bounds), handling `0 B`, `<= 1024 B`,
//!   `1025 B`, arbitrary partial tails, and mixed `part()`/`part_predigested()` sequences with zero
//!   panics under `panic = "abort"`.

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

/// The refusal of a tree whose last subtree has none before it to merge with.
const INCOMPLETE_CV_STACK: LogError =
  LogError::OutOfOrder("incomplete BLAKE3 chaining-value stack");

/// Shape: the slopes of an aligned tiling, its subtrees' sizes rising and then falling
/// ([`most_aligned_subtrees`]).
const SUBTREE_SLOPES: usize = 2;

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

/// Non-vacuity counter (`store.log.identity_predigested_chunks`): whole 1024-byte chunks of records'
/// keyed identities the log took from slabs' [`IdentityForest`]s rather than hash on its owner.
pub static IDENTITY_PREDIGESTED_CHUNKS: PaddedAtomicU64 = PaddedAtomicU64::new();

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

/// Returns whether `kind` supports off-owner [`PreDigestedSlab`] streaming: the keyed
/// [`SectionKind::Payload`] and [`SectionKind::Record`], and the unkeyed [`SectionKind::Names`].
/// `SectionKind::Texts` is excluded because its bytes are buffered in RAM for pre-commit decoding;
/// `Work` is a few hundred bytes a record.
#[must_use]
pub(crate) const fn is_predigestable(kind: SectionKind) -> bool {
  matches!(
    kind,
    SectionKind::Payload | SectionKind::Record | SectionKind::Names
  )
}

/// Where an open section's body starts and how long it is, in the two spaces a slab of it is
/// digested in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SectionPlace {
  /// The body's first byte in the changeset log.
  pub(crate) offset: u64,
  /// The body's first byte in its record's keyed identity stream
  /// ([`crate::log::ChangesetLog::open_identity_offset`]).
  pub(crate) identity_offset: u64,
  /// The body's declared length.
  pub(crate) len: u64,
}

/// Sealed per-section context authorizing off-owner parallel pre-digesting of [`PreDigestedSlab`]s
/// for one active section opened through [`crate::store::Store::landing_section_predigest`]
/// or [`crate::owner::SlicedLanding::section_predigest`].
///
/// Carries a monotonic per-section token (never reset on landing abandonment) so a slab digested
/// for an abandoned landing can never match a subsequent landing opened at the exact same log
/// offset, and `Debug` redacts the store's per-store `seal` key (`no-leaked-secrets`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct PreDigestContext {
  section_offset: u64,
  identity_offset: u64,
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
      .field("identity_offset", &self.identity_offset)
      .field("section_len", &self.section_len)
      .field("section_token", &self.section_token)
      .field("kind", &self.kind)
      .field("slab_cap", &self.slab_cap)
      .field("seal", &RedactedSeal)
      .finish()
  }
}

impl PreDigestContext {
  /// Constructs a sealed context for one open section at `place`; private to `slates-store`.
  pub(crate) fn new(
    place: SectionPlace,
    kind: SectionKind,
    seal: [u8; SEAL_BYTES],
    section_token: u64,
  ) -> Result<Self, StoreError> {
    if !is_predigestable(kind) {
      return Err(StoreError::Log(LogError::OutOfOrder(
        "pre-digesting is only allowed on Payload, Record or Names sections",
      )));
    }
    let slab_cap = predigest_slab_cap().get();
    Ok(Self {
      section_offset: place.offset,
      identity_offset: place.identity_offset,
      section_len: place.len,
      section_token,
      kind,
      seal: Seal(seal),
      slab_cap,
    })
  }

  pub(crate) const fn section_token(&self) -> u64 {
    self.section_token
  }

  pub(crate) const fn seal(&self) -> Seal {
    self.seal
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

  /// Section kind (`Payload`, `Record` or `Names`).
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
  /// `StoreOwner` in ONE L1D-hot [`PIECE_BYTES`] chunk pass (fusing the record identity's whole
  /// chunks and CRC-32C with, for a keyed section, plain BLAKE3 and per-[`PIECE_BYTES`] keyed BLAKE3
  /// `B`-row digests), returning an immutable [`PreDigestedSlab`].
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
    let mut keyed_state = FusedKeyedState::new(&self, slab_offset, bytes.len(), is_final)?;
    let mut identity_state = IdentityForestBuilder::new(&self, slab_offset, bytes.len())?;
    let mut crc32c = 0u32;
    for (chunk_idx, chunk) in bytes.chunks(PIECE_BYTES).enumerate() {
      if is_cancelled() {
        return Ok(None);
      }
      if let Some(keyed) = keyed_state.as_mut() {
        keyed.update_chunk(&self, chunk_idx, chunk)?;
      }
      identity_state.advance(&bytes, chunk.len())?;
      crc32c = mantle_crc::crc32c_extend(crc32c, chunk);
    }
    Ok(Some(PreDigestedSlab {
      context: self,
      slab_offset,
      digests: keyed_state.map_or(SectionDigests::Unkeyed, FusedKeyedState::finish),
      identity: identity_state.finish(),
      bytes,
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

/// What a slab's section stores its bytes by.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum SectionDigests {
  /// A keyed section's `P`-row (plain) and `B`-row (block) contributions.
  Keyed {
    plain: PlainDigest,
    blocks: PrecomputedBlocks,
  },
  /// An unkeyed section ([`SectionKind::Names`]) is stored by no identity of its own, so it has no
  /// `P` or `B` row to contribute to.
  Unkeyed,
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
/// `(bytes, digests, identity, crc32c)` metadata (`check-your-boundaries`).
pub struct PreDigestedSlab {
  context: PreDigestContext,
  slab_offset: u64,
  bytes: Vec<u8>,
  digests: SectionDigests,
  identity: IdentityForest,
  crc32c: u32,
}

impl fmt::Debug for PreDigestedSlab {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("PreDigestedSlab")
      .field("context", &self.context)
      .field("slab_offset", &self.slab_offset)
      .field("len", &self.bytes.len())
      .field("crc32c", &self.crc32c)
      .finish_non_exhaustive()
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

  /// The open section this slab was digested for.
  pub(crate) const fn context(&self) -> &PreDigestContext {
    &self.context
  }

  pub(crate) fn bytes(&self) -> &[u8] {
    &self.bytes
  }

  /// The section's own digests of these bytes.
  pub(crate) const fn digests(&self) -> &SectionDigests {
    &self.digests
  }

  /// The whole chunks of its record's keyed identity these bytes cover.
  pub(crate) const fn identity(&self) -> &IdentityForest {
    &self.identity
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

/// A keyed section's digests of one slab while its bytes pass; an unkeyed section's slab has none.
struct FusedKeyedState {
  plain: FusedPlainState,
  blocks: FusedBlockState,
}

impl FusedKeyedState {
  /// `None` for an unkeyed section.
  fn new(
    ctx: &PreDigestContext,
    slab_offset: u64,
    len: usize,
    is_final: bool,
  ) -> Result<Option<Self>, StoreError> {
    if !ctx.kind.keyed() {
      return Ok(None);
    }
    Ok(Some(Self {
      plain: FusedPlainState::new(slab_offset, len, is_final)?,
      blocks: FusedBlockState::new(ctx, slab_offset, len, is_final)?,
    }))
  }

  fn update_chunk(
    &mut self,
    ctx: &PreDigestContext,
    chunk_index: usize,
    chunk: &[u8],
  ) -> Result<(), StoreError> {
    self.plain.update_chunk(chunk)?;
    self.blocks.update_chunk(ctx, chunk_index, chunk)
  }

  fn finish(self) -> SectionDigests {
    SectionDigests::Keyed {
      plain: self.plain.finish(),
      blocks: self.blocks.finish(),
    }
  }
}

/// The whole chunks one slab covers in its record's keyed identity stream, as the fewest aligned
/// subtrees that tile them, left to right. The bytes before the first whole chunk and after the last
/// one belong to chunks the slab shares with its neighbours, which only the log can finish.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct IdentityForest {
  /// Where the slab's first byte lies in its record's identity stream.
  stream_offset: u64,
  /// The slab's bytes before its first whole chunk.
  lead_len: usize,
  /// The bytes `subtrees` cover, a whole number of chunks.
  covered_len: usize,
  /// Each subtree's chaining value and `log2` of its chunks.
  subtrees: Vec<(ChainingValue, u8)>,
}

impl IdentityForest {
  /// Splits a slab's `bytes` into those before its first whole chunk, and those after its last one.
  fn edges<'a>(&self, bytes: &'a [u8]) -> Option<(&'a [u8], &'a [u8])> {
    let (lead, rest) = bytes.split_at_checked(self.lead_len)?;
    let (_, tail) = rest.split_at_checked(self.covered_len)?;
    Some((lead, tail))
  }

  /// The whole chunks covered.
  fn chunks(&self) -> u64 {
    let chunks = self.covered_len.checked_div(blake3::CHUNK_LEN);
    chunks
      .and_then(|count| u64::try_from(count).ok())
      .unwrap_or(u64::MAX)
  }
}

/// Builds a slab's [`IdentityForest`] as its [`PIECE_BYTES`] pieces pass.
///
/// A piece is hashed up to the last [`PIECE_BYTES`] boundary *of the identity stream* it reaches,
/// the rest left for the next piece: the stream's boundaries never line up with the slab's, and
/// hashing to every slab boundary would split each piece into subtrees too small to fill BLAKE3's
/// vector lanes.
struct IdentityForestBuilder {
  mode: TreeMode,
  forest: IdentityForest,
  /// The slab's bytes passed so far.
  passed: usize,
  /// The slab's bytes settled so far: its lead, and the chunks hashed.
  settled: usize,
}

impl IdentityForestBuilder {
  fn new(ctx: &PreDigestContext, slab_offset: u64, len: usize) -> Result<Self, StoreError> {
    let stream_offset = ctx
      .identity_offset
      .checked_add(slab_offset)
      .ok_or(StoreError::Log(LogError::TooLarge))?;
    let into_chunk = stream_offset
      .checked_rem(CHUNK_LEN_U64)
      .and_then(|rem| usize::try_from(rem).ok())
      .ok_or(StoreError::Log(LogError::TooLarge))?;
    // The stream's first chunk is always the log's to finish: alone, it is its own root.
    let lead_len = if into_chunk == 0 && stream_offset != 0 {
      0
    } else {
      blake3::CHUNK_LEN.saturating_sub(into_chunk).min(len)
    };
    let covered_len = len
      .saturating_sub(lead_len)
      .checked_div(blake3::CHUNK_LEN)
      .and_then(|chunks| chunks.checked_mul(blake3::CHUNK_LEN))
      .ok_or(StoreError::Log(LogError::TooLarge))?;
    let mut subtrees = Vec::new();
    subtrees
      .try_reserve_exact(most_aligned_subtrees(covered_len))
      .map_err(|_| StoreError::Sizing("pre-digested identity subtrees past memory"))?;
    Ok(Self {
      mode: TreeMode::Keyed(ctx.seal),
      forest: IdentityForest {
        stream_offset,
        lead_len,
        covered_len,
        subtrees,
      },
      passed: 0,
      settled: lead_len,
    })
  }

  /// Takes the next `piece_len` bytes of `slab` as passed and hashes the whole chunks they let it.
  fn advance(&mut self, slab: &[u8], piece_len: usize) -> Result<(), StoreError> {
    self.passed = self.passed.saturating_add(piece_len);
    let until = self.hashable_to(slab.len())?;
    while let Some(rest) = slab.get(self.settled..until)
      && !rest.is_empty()
    {
      let at = self.stream_position(self.settled)?;
      let take = next_aligned_subtree_take(at, rest.len())?;
      let (subtree, _) = rest
        .split_at_checked(take)
        .ok_or(StoreError::Log(LogError::TooLarge))?;
      let cv = hash_aligned_subtree_cv(&self.mode, at, subtree)?;
      self.push(cv, subtree_level(take)?, at);
      self.settled = self.settled.saturating_add(take);
    }
    Ok(())
  }

  /// Where in the slab the whole chunks passed may be hashed to: the last one once the whole slab
  /// passed, else the last [`PIECE_BYTES`] boundary of the stream.
  fn hashable_to(&self, slab_len: usize) -> Result<usize, StoreError> {
    if self.passed >= slab_len {
      return Ok(self.forest.lead_len.saturating_add(self.forest.covered_len));
    }
    let piece = u64::try_from(PIECE_BYTES).map_err(|_| StoreError::BadRow)?;
    let passed_to = self.stream_position(self.passed)?;
    let past_boundary = passed_to
      .checked_rem(piece)
      .and_then(|rem| usize::try_from(rem).ok())
      .ok_or(StoreError::Log(LogError::TooLarge))?;
    Ok(self.passed.saturating_sub(past_boundary))
  }

  fn stream_position(&self, slab_position: usize) -> Result<u64, StoreError> {
    u64::try_from(slab_position)
      .ok()
      .and_then(|at| self.forest.stream_offset.checked_add(at))
      .ok_or(StoreError::Log(LogError::TooLarge))
  }

  /// Adds the subtree starting at stream offset `start`, folding it with its left sibling while the
  /// forest ends in one, so the forest stays the fewest subtrees that tile it.
  fn push(&mut self, mut cv: ChainingValue, mut level: u8, mut start: u64) {
    while let Some(&(left, left_level)) = self.forest.subtrees.last()
      && left_level == level
      && let Some(left_start) = left_sibling_start(start, level)
    {
      self.forest.subtrees.pop();
      cv = merge_subtrees_non_root(&left, &cv, self.mode.merging());
      level = level.saturating_add(1);
      start = left_start;
    }
    self.forest.subtrees.push((cv, level));
  }

  fn finish(self) -> IdentityForest {
    self.forest
  }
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

/// The mode a BLAKE3 tree is hashed in: plain (`P` rows), or keyed by the store's seal (a record's
/// identity).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TreeMode {
  Plain,
  Keyed(Seal),
}

impl TreeMode {
  fn hasher(&self) -> blake3::Hasher {
    match self {
      Self::Plain => blake3::Hasher::new(),
      Self::Keyed(seal) => blake3::Hasher::new_keyed(&seal.0),
    }
  }

  fn merging(&self) -> Mode<'_> {
    match self {
      Self::Plain => Mode::Hash,
      Self::Keyed(seal) => Mode::KeyedHash(&seal.0),
    }
  }
}

/// The most aligned subtrees the fewest that tile `len` bytes of whole chunks can be, whatever the
/// chunk they start at.
///
/// Derived: their sizes rise and then fall, no size twice on either slope, so a run of `n` chunks is
/// tiled by at most `2 * ceil(log2(n + 1))` of them.
fn most_aligned_subtrees(len: usize) -> usize {
  let chunks = len.checked_div(blake3::CHUNK_LEN).unwrap_or(0);
  let widths = usize::BITS.saturating_sub(chunks.leading_zeros());
  usize::try_from(widths)
    .unwrap_or(usize::MAX)
    .saturating_mul(SUBTREE_SLOPES)
}

/// Where the left sibling of the subtree of `1 << level` chunks at stream offset `start` starts, or
/// `None` when the subtree is itself a left child.
fn left_sibling_start(start: u64, level: u8) -> Option<u64> {
  let width = CHUNK_LEN_U64.checked_shl(u32::from(level))?;
  let index = start.checked_div(width)?;
  let is_right_child = index & 1 == 1;
  is_right_child.then(|| start.checked_sub(width)).flatten()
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
fn max_subtree_len_checked(input_offset: u64) -> Result<Option<u64>, LogError> {
  if input_offset == 0 {
    return Ok(None);
  }
  if input_offset.checked_rem(CHUNK_LEN_U64) != Some(0) {
    return Err(LogError::OutOfOrder("unaligned BLAKE3 subtree offset"));
  }
  let chunk_index = input_offset
    .checked_div(CHUNK_LEN_U64)
    .ok_or(LogError::TooLarge)?;
  let max_chunks = 1u64
    .checked_shl(chunk_index.trailing_zeros())
    .ok_or(LogError::TooLarge)?;
  let max_bytes = max_chunks
    .checked_mul(CHUNK_LEN_U64)
    .ok_or(LogError::TooLarge)?;
  Ok(Some(max_bytes))
}

/// Returns `log2(len / CHUNK_LEN)` for a power-of-two `CHUNK_LEN`-aligned `len >= CHUNK_LEN`.
fn subtree_level(len: usize) -> Result<u8, LogError> {
  if len < blake3::CHUNK_LEN || !len.is_power_of_two() {
    return Err(LogError::OutOfOrder(
      "BLAKE3 subtree length must be a power-of-two multiple of 1024 bytes",
    ));
  }
  let chunks = len
    .checked_div(blake3::CHUNK_LEN)
    .ok_or(LogError::TooLarge)?;
  u8::try_from(chunks.trailing_zeros()).map_err(|_| LogError::TooLarge)
}

/// Zero-panic wrapper around `blake3::hazmat::HasherExt` enforcing every non-empty and subtree
/// alignment precondition before invoking `blake3::hazmat`.
fn hash_aligned_subtree_cv(
  mode: &TreeMode,
  offset: u64,
  bytes: &[u8],
) -> Result<ChainingValue, LogError> {
  if bytes.is_empty() {
    return Err(LogError::OutOfOrder("empty BLAKE3 subtree"));
  }
  let len_u64 = u64::try_from(bytes.len()).map_err(|_| LogError::TooLarge)?;
  if let Some(max_len) = max_subtree_len_checked(offset)?
    && len_u64 > max_len
  {
    return Err(LogError::OutOfOrder(
      "BLAKE3 subtree exceeds offset alignment bound",
    ));
  }
  let mut hasher = mode.hasher();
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
      *tail_cv = Some(hash_aligned_subtree_cv(&TreeMode::Plain, *pos, rest)?);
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
    let cv = hash_aligned_subtree_cv(&TreeMode::Plain, *pos, head)?;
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
fn next_aligned_subtree_take(pos: u64, available: usize) -> Result<usize, LogError> {
  let limit = match max_subtree_len_checked(pos)? {
    Some(max_len) => available.min(usize::try_from(max_len).unwrap_or(usize::MAX)),
    None => available,
  };
  Ok(prev_power_of_two_usize(limit))
}

/// Complete subtrees' `(chaining value, level)` in stream order, held in place: every record a landing
/// opens has one, so it takes nothing from the heap.
#[derive(Debug)]
struct CvStack {
  entries: [(ChainingValue, u8); MAX_CV_STACK_DEPTH],
  len: usize,
}

impl CvStack {
  fn new() -> Self {
    Self {
      entries: [(ChainingValue::default(), 0); MAX_CV_STACK_DEPTH],
      len: 0,
    }
  }

  /// The subtrees held, the first of the stream first.
  fn as_slice(&self) -> &[(ChainingValue, u8)] {
    self.entries.get(..self.len).unwrap_or(&[])
  }

  /// Holds one more, refused past the deepest stack a stream under `2^64` bytes needs.
  fn push(&mut self, entry: (ChainingValue, u8)) -> Result<(), LogError> {
    let place = self.entries.get_mut(self.len).ok_or(LogError::TooLarge)?;
    *place = entry;
    self.len = self.len.saturating_add(1);
    Ok(())
  }

  /// Puts `entry` in the place of the last two.
  fn replace_last_pair(&mut self, entry: (ChainingValue, u8)) -> Result<(), LogError> {
    self.len = self.len.checked_sub(2).ok_or(LogError::TooLarge)?;
    self.push(entry)
  }
}

/// The bytes of the chunk a stream stands in, held in place as [`CvStack`] is.
#[derive(Debug)]
struct PartialChunk {
  bytes: [u8; blake3::CHUNK_LEN],
  len: usize,
}

impl PartialChunk {
  fn new() -> Self {
    Self {
      bytes: [0u8; blake3::CHUNK_LEN],
      len: 0,
    }
  }

  fn as_slice(&self) -> &[u8] {
    self.bytes.get(..self.len).unwrap_or(&[])
  }

  fn is_full(&self) -> bool {
    self.len == blake3::CHUNK_LEN
  }

  /// Takes the chunk's next `bytes`, refused where they do not fit it.
  fn extend(&mut self, bytes: &[u8]) -> Result<(), LogError> {
    let end = self
      .len
      .checked_add(bytes.len())
      .ok_or(LogError::TooLarge)?;
    let place = self.bytes.get_mut(self.len..end);
    place.ok_or(LogError::TooLarge)?.copy_from_slice(bytes);
    self.len = end;
    Ok(())
  }
}

/// A streaming BLAKE3 tree in one [`TreeMode`], taking raw bytes and whole subtrees' chaining values
/// in stream order, bit-for-bit equivalent to `blake3::Hasher` with zero panics.
///
/// Maintains a stack of complete power-of-two subtree `(cv, level)` entries (`<= 55` entries)
/// using lazy equal-pair collapsing: equal-level sibling pairs at the top of the stack are merged
/// strictly *before* any subsequent subtree, byte, or partial tail arrives, so the top-most root
/// parent merge is never prematurely folded as a non-root node.
#[derive(Debug)]
struct SubtreeStack {
  mode: TreeMode,
  stack: CvStack,
  total_bytes: u64,
  partial_chunk: PartialChunk,
}

impl SubtreeStack {
  fn new(mode: TreeMode) -> Self {
    Self {
      mode,
      stack: CvStack::new(),
      total_bytes: 0,
      partial_chunk: PartialChunk::new(),
    }
  }

  /// Whether a whole subtree may come next: the stream stands on a chunk boundary.
  fn at_chunk_boundary(&self) -> bool {
    self.partial_chunk.len == 0 || self.partial_chunk.is_full()
  }

  /// Counts `added` more bytes of the stream.
  fn advance(&mut self, added: usize) -> Result<(), LogError> {
    let added = u64::try_from(added).map_err(|_| LogError::TooLarge)?;
    self.total_bytes = self
      .total_bytes
      .checked_add(added)
      .ok_or(LogError::TooLarge)?;
    Ok(())
  }

  /// Takes the next `subtrees`, which cover `len` bytes of whole chunks, in O(log N) parent merges.
  fn push_subtrees(
    &mut self,
    subtrees: &[(ChainingValue, u8)],
    len: usize,
  ) -> Result<(), LogError> {
    if self.partial_chunk.is_full() {
      self.flush_partial_chunk()?;
    }
    for &(cv, level) in subtrees {
      self.push_complete_cv(cv, level)?;
    }
    self.advance(len)
  }

  /// Takes the next raw `bytes`, hashing whole aligned subtrees in place wherever they allow it.
  fn update(&mut self, mut bytes: &[u8]) -> Result<(), LogError> {
    if bytes.is_empty() {
      return Ok(());
    }
    self.fill_partial_chunk(&mut bytes)?;
    self.push_full_subtrees(&mut bytes)?;
    if !bytes.is_empty() {
      if self.partial_chunk.is_full() {
        self.flush_partial_chunk()?;
      }
      self.partial_chunk.extend(bytes)?;
      self.advance(bytes.len())?;
    }
    Ok(())
  }

  /// Completes any buffered partial chunk from the front of `bytes`, flushing it as a complete
  /// chunk CV whenever bytes still remain after it.
  fn fill_partial_chunk(&mut self, bytes: &mut &[u8]) -> Result<(), LogError> {
    if self.partial_chunk.len == 0 {
      return Ok(());
    }
    if self.partial_chunk.is_full() {
      return self.flush_partial_chunk();
    }
    let room = blake3::CHUNK_LEN.saturating_sub(self.partial_chunk.len);
    let take = bytes.len().min(room);
    let (head, tail) = bytes.split_at_checked(take).ok_or(LogError::TooLarge)?;
    self.partial_chunk.extend(head)?;
    self.advance(take)?;
    *bytes = tail;
    if self.partial_chunk.is_full() && !bytes.is_empty() {
      self.flush_partial_chunk()?;
    }
    Ok(())
  }

  /// Hashes aligned power-of-two subtrees directly from `bytes` while leaving `1..=CHUNK_LEN`
  /// trailing bytes for `partial_chunk`.
  fn push_full_subtrees(&mut self, bytes: &mut &[u8]) -> Result<(), LogError> {
    while bytes.len() > blake3::CHUNK_LEN {
      let max_take = bytes.len().saturating_sub(1);
      let take = next_aligned_subtree_take(self.total_bytes, max_take)?;
      let level = subtree_level(take)?;
      let (head, tail) = bytes.split_at_checked(take).ok_or(LogError::TooLarge)?;
      let cv = hash_aligned_subtree_cv(&self.mode, self.total_bytes, head)?;
      self.push_complete_cv(cv, level)?;
      self.advance(take)?;
      *bytes = tail;
    }
    Ok(())
  }

  /// Flushes a full `CHUNK_LEN`-byte `partial_chunk` into the CV stack as a level-0 subtree.
  fn flush_partial_chunk(&mut self) -> Result<(), LogError> {
    let offset = self
      .total_bytes
      .checked_sub(CHUNK_LEN_U64)
      .ok_or(LogError::TooLarge)?;
    let cv = hash_aligned_subtree_cv(&self.mode, offset, self.partial_chunk.as_slice())?;
    self.partial_chunk.len = 0;
    self.push_complete_cv(cv, 0)
  }

  /// Collapses any equal-level sibling pairs at the top of `self.stack`, then pushes `(cv, level)`.
  fn push_complete_cv(&mut self, cv: ChainingValue, level: u8) -> Result<(), LogError> {
    self.collapse_equal_pairs()?;
    if let Some(&(_, top_level)) = self.stack.as_slice().last()
      && level > top_level
    {
      return Err(LogError::OutOfOrder(
        "BLAKE3 subtree level exceeds stack alignment",
      ));
    }
    self.stack.push((cv, level))
  }

  /// Merges equal-level sibling pairs at the top of `self.stack` into non-root parent CVs.
  fn collapse_equal_pairs(&mut self) -> Result<(), LogError> {
    while let [.., left, right] = self.stack.as_slice()
      && let Some(parent) = self.parent_of_pair(left, right)
    {
      self.stack.replace_last_pair(parent)?;
    }
    Ok(())
  }

  /// The parent of two neighbouring subtrees of one level, which is never the root; `None` where their
  /// levels differ.
  fn parent_of_pair(
    &self,
    (left_cv, left_level): &(ChainingValue, u8),
    (right_cv, right_level): &(ChainingValue, u8),
  ) -> Option<(ChainingValue, u8)> {
    (left_level == right_level).then(|| {
      let parent = merge_subtrees_non_root(left_cv, right_cv, self.mode.merging());
      (parent, left_level.saturating_add(1))
    })
  }

  /// The root of the tree so far, its last bytes being `tail_cv`'s where a digested tail ended it. The
  /// stream may go on after it.
  fn finalize(&self, tail_cv: Option<ChainingValue>) -> Result<Identity, LogError> {
    let Some((top, below)) = self.stack.as_slice().split_last() else {
      return self.finalize_only_chunk(tail_cv);
    };
    let tail = match tail_cv {
      Some(cv) => Some(cv),
      None => self.partial_cv()?,
    };
    let Some(tail) = tail else {
      return self.merge_to_root(below, top.0);
    };
    let (mut top, mut below) = (*top, below);
    while let Some((left, rest)) = below.split_last()
      && let Some(parent) = self.parent_of_pair(left, &top)
    {
      (top, below) = (parent, rest);
    }
    if below.is_empty() {
      return Ok(self.root_of(&top.0, &tail));
    }
    let right = merge_subtrees_non_root(&top.0, &tail, self.mode.merging());
    self.merge_to_root(below, right)
  }

  /// The root of a stream of one chunk at most, which has no chaining value of its own.
  fn finalize_only_chunk(&self, tail_cv: Option<ChainingValue>) -> Result<Identity, LogError> {
    if tail_cv.is_some() {
      return Err(INCOMPLETE_CV_STACK);
    }
    let mut only_chunk = self.mode.hasher();
    only_chunk.update(self.partial_chunk.as_slice());
    Ok(*only_chunk.finalize().as_bytes())
  }

  /// The chaining value of the chunk the stream stands in, if it holds any byte.
  fn partial_cv(&self) -> Result<Option<ChainingValue>, LogError> {
    let partial = self.partial_chunk.as_slice();
    if partial.is_empty() {
      return Ok(None);
    }
    let held = u64::try_from(partial.len()).map_err(|_| LogError::TooLarge)?;
    let offset = self
      .total_bytes
      .checked_sub(held)
      .ok_or(LogError::TooLarge)?;
    hash_aligned_subtree_cv(&self.mode, offset, partial).map(Some)
  }

  /// Merges `right`, the stream's last subtree, with the subtrees before it from the last back to the
  /// first, whose merge is the root.
  fn merge_to_root(
    &self,
    before: &[(ChainingValue, u8)],
    mut right: ChainingValue,
  ) -> Result<Identity, LogError> {
    let ((first, _), rest) = before.split_first().ok_or(INCOMPLETE_CV_STACK)?;
    for (left, _) in rest.iter().rev() {
      right = merge_subtrees_non_root(left, &right, self.mode.merging());
    }
    Ok(self.root_of(first, &right))
  }

  /// The root whose children are `left` and `right`.
  fn root_of(&self, left: &ChainingValue, right: &ChainingValue) -> Identity {
    *merge_subtrees_root(left, right, self.mode.merging()).as_bytes()
  }
}

/// One keyed section's plain BLAKE3 (its `P` row's identity), taking raw bytes ([`Self::update`]) and
/// pre-digested [`PreDigestedSlab`] chaining values ([`Self::push_predigested`]).
#[derive(Debug)]
pub(crate) struct PlainBlake3CvStack {
  tree: SubtreeStack,
  whole_root: Option<Identity>,
  final_tail_cv: Option<ChainingValue>,
}

impl PlainBlake3CvStack {
  /// Creates an empty plain BLAKE3 accumulator.
  pub(crate) fn new() -> Self {
    Self {
      tree: SubtreeStack::new(TreeMode::Plain),
      whole_root: None,
      final_tail_cv: None,
    }
  }

  /// Validates that `plain`, a slab of `len` bytes at `slab_offset`, can be pushed onto this
  /// accumulator without mutating state.
  pub(crate) fn validate_predigested(
    &self,
    plain: &PlainDigest,
    (slab_offset, len): (u64, usize),
  ) -> Result<(), StoreError> {
    if slab_offset != self.tree.total_bytes {
      return Err(StoreError::Log(LogError::OutOfOrder(
        "pre-digested slab offset does not match section cursor",
      )));
    }
    if self.whole_root.is_some() || self.final_tail_cv.is_some() {
      return Err(StoreError::Log(LogError::OutOfOrder(
        "pre-digested slab past finalized tail",
      )));
    }
    let len_u64 = u64::try_from(len).map_err(|_| StoreError::Log(LogError::TooLarge))?;
    let _ = slab_offset
      .checked_add(len_u64)
      .ok_or(StoreError::Log(LogError::TooLarge))?;
    match plain {
      PlainDigest::WholeRoot(_) if slab_offset != 0 => Err(StoreError::Log(LogError::OutOfOrder(
        "whole-section pre-digested slab not at offset 0",
      ))),
      PlainDigest::Subtrees { .. } if !self.tree.at_chunk_boundary() => Err(StoreError::Log(
        LogError::OutOfOrder("pre-digested slab after unaligned partial chunk"),
      )),
      PlainDigest::Subtrees { complete, tail_cv }
        if slab_offset == 0 && complete.is_empty() && tail_cv.is_some() =>
      {
        Err(StoreError::Log(LogError::OutOfOrder(
          "non-root tail CV without preceding chunks",
        )))
      }
      PlainDigest::WholeRoot(_) | PlainDigest::Subtrees { .. } => Ok(()),
    }
  }

  /// Appends a validated slab's plain BLAKE3 contribution in O(log N) parent merges.
  pub(crate) fn push_predigested(
    &mut self,
    plain: &PlainDigest,
    (slab_offset, len): (u64, usize),
  ) -> Result<(), StoreError> {
    self.validate_predigested(plain, (slab_offset, len))?;
    match plain {
      PlainDigest::WholeRoot(root) => {
        self.whole_root = Some(*root);
        self.tree.advance(len)?;
      }
      PlainDigest::Subtrees { complete, tail_cv } => {
        self.tree.push_subtrees(complete, len)?;
        if tail_cv.is_some() {
          self.final_tail_cv = *tail_cv;
        }
      }
    }
    Ok(())
  }

  /// Feeds arbitrary raw `bytes` (regular [`crate::store::Store::landing_part`] path or mixed
  /// mode) into the accumulator using multi-chunk SIMD subtrees whenever possible.
  pub(crate) fn update(&mut self, bytes: &[u8]) -> Result<(), StoreError> {
    if !bytes.is_empty() && (self.whole_root.is_some() || self.final_tail_cv.is_some()) {
      return Err(StoreError::Log(LogError::OutOfOrder(
        "section bytes past a finalized pre-digested slab",
      )));
    }
    Ok(self.tree.update(bytes)?)
  }

  /// Finalizes the accumulated plain 256-bit BLAKE3 digest with exact parity to `blake3::hash`.
  pub(crate) fn finalize(self) -> Result<Identity, StoreError> {
    match self.whole_root {
      Some(root) => Ok(root),
      None => Ok(self.tree.finalize(self.final_tail_cv)?),
    }
  }
}

/// An open record's keyed BLAKE3 identity (by the store's seal), taking the record's own bytes
/// ([`Self::update`]) and the whole chunks a slab's [`IdentityForest`] covers
/// ([`Self::push_forest`]), bit-for-bit what `blake3::Hasher::new_keyed` makes of the same stream. It
/// takes nothing from the heap, opened or finalized, as `blake3::Hasher` does not.
#[derive(Debug)]
pub(crate) struct KeyedBlake3CvStack {
  tree: SubtreeStack,
}

impl KeyedBlake3CvStack {
  /// An empty identity stream keyed by `seal`.
  pub(crate) fn new(seal: Seal) -> Self {
    Self {
      tree: SubtreeStack::new(TreeMode::Keyed(seal)),
    }
  }

  /// The bytes taken so far, which is where the next byte lies in the stream.
  pub(crate) fn position(&self) -> u64 {
    self.tree.total_bytes
  }

  /// Takes the stream's next raw `bytes`.
  pub(crate) fn update(&mut self, bytes: &[u8]) -> Result<(), LogError> {
    self.tree.update(bytes)
  }

  /// Validates, changing nothing, that `forest` was made of `bytes` for the place the stream stands
  /// at.
  pub(crate) fn validate_forest(
    &self,
    bytes: &[u8],
    forest: &IdentityForest,
  ) -> Result<(), LogError> {
    if forest.stream_offset != self.position() || forest.edges(bytes).is_none() {
      return Err(LogError::OutOfOrder(
        "a pre-digested slab's identity chunks past the record's place",
      ));
    }
    let added = u64::try_from(bytes.len()).map_err(|_| LogError::TooLarge)?;
    let past = self.position().checked_add(added);
    past.map(|_| ()).ok_or(LogError::TooLarge)
  }

  /// Takes the stream's next `bytes` by the whole chunks `forest` covers of them: hashes only the
  /// bytes before and after those, and folds their subtrees in O(log N) parent merges.
  pub(crate) fn push_forest(
    &mut self,
    bytes: &[u8],
    forest: &IdentityForest,
  ) -> Result<(), LogError> {
    self.validate_forest(bytes, forest)?;
    let (lead, tail) = forest.edges(bytes).ok_or(LogError::TooLarge)?;
    self.tree.update(lead)?;
    if !forest.subtrees.is_empty() {
      self
        .tree
        .push_subtrees(&forest.subtrees, forest.covered_len)?;
    }
    self.tree.update(tail)?;
    IDENTITY_PREDIGESTED_CHUNKS.fetch_add(forest.chunks(), Ordering::Relaxed);
    Ok(())
  }

  /// The identity of the stream so far.
  pub(crate) fn finalize(&self) -> Result<Identity, LogError> {
    self.tree.finalize(None)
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

  /// A context for a section of `len` bytes at log offset `offset`, whose body starts where a
  /// record's first section's does in its identity stream: past its offset, header and label.
  fn context(
    offset: u64,
    len: u64,
    kind: SectionKind,
    seal: [u8; SEAL_BYTES],
    token: u64,
  ) -> Result<PreDigestContext, StoreError> {
    let place = SectionPlace {
      offset,
      identity_offset: 105,
      len,
    };
    PreDigestContext::new(place, kind, seal, token)
  }

  /// Pushes `slab`'s plain digest, as its open section does.
  fn push(stack: &mut PlainBlake3CvStack, slab: &PreDigestedSlab) -> Result<(), StoreError> {
    let SectionDigests::Keyed { plain, .. } = slab.digests() else {
      return Err(StoreError::Log(LogError::OutOfOrder(
        "a keyed section's slab without its digests",
      )));
    };
    stack.push_predigested(plain, (slab.slab_offset(), slab.len()))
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
      let ctx = context(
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
        push(&mut stack, &slab).unwrap();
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
    let ctx = context(256, 3024, SectionKind::Payload, seal, 1).unwrap();
    let mut stack = PlainBlake3CvStack::new();
    let slab0 = ctx.digest_slab(0, data[..1024].to_vec()).unwrap();
    let slab1 = ctx.digest_slab(1024, data[1024..].to_vec()).unwrap();
    push(&mut stack, &slab0).unwrap();
    push(&mut stack, &slab1).unwrap();
    assert_eq!(stack.finalize().unwrap(), *blake3::hash(&data).as_bytes());

    // Case 2: raw 500 + raw 524 (= 1024) -> predigested(1024, 1024) -> predigested(2048, 2048) -> raw 777.
    let mixed = pattern_bytes(4873, 0x44);
    let ctx2 = context(512, 4873, SectionKind::Record, seal, 2).unwrap();
    let mut stack2 = PlainBlake3CvStack::new();
    stack2.update(&mixed[..500]).unwrap();
    stack2.update(&mixed[500..1024]).unwrap();
    let s1 = ctx2.digest_slab(1024, mixed[1024..2048].to_vec()).unwrap();
    let s2 = ctx2.digest_slab(2048, mixed[2048..4096].to_vec()).unwrap();
    push(&mut stack2, &s1).unwrap();
    push(&mut stack2, &s2).unwrap();
    stack2.update(&mixed[4096..]).unwrap();
    assert_eq!(stack2.finalize().unwrap(), *blake3::hash(&mixed).as_bytes());

    // Case 3: predigested(0, 2048) -> raw 1 B (exercises lazy equal-pair collapse before tail).
    let edge = pattern_bytes(2049, 0x55);
    let ctx3 = context(512, 2049, SectionKind::Payload, seal, 3).unwrap();
    let mut stack3 = PlainBlake3CvStack::new();
    let first = ctx3.digest_slab(0, edge[..1024].to_vec()).unwrap();
    let second = ctx3.digest_slab(1024, edge[1024..2048].to_vec()).unwrap();
    push(&mut stack3, &first).unwrap();
    push(&mut stack3, &second).unwrap();
    stack3.update(&edge[2048..]).unwrap();
    assert_eq!(stack3.finalize().unwrap(), *blake3::hash(&edge).as_bytes());
  }

  /// What `blake3` itself makes of `parts` as one keyed stream: the oracle for a record's identity.
  fn keyed_oracle(seal: [u8; SEAL_BYTES], parts: &[&[u8]]) -> Identity {
    let mut hasher = blake3::Hasher::new_keyed(&seal);
    for part in parts {
      hasher.update(part);
    }
    *hasher.finalize().as_bytes()
  }

  /// Streams `prefix`, then `body` as an interior slab of `interior` bytes (none where 0) and a
  /// final slab, then `suffix`, checking the identity against [`keyed_oracle`] as the section ends
  /// and as the record goes on. Returns the most subtrees a slab's forest held.
  fn assert_forest_matches_oracle(
    seal: [u8; SEAL_BYTES],
    (prefix, body, suffix): (&[u8], &[u8], &[u8]),
    interior: usize,
  ) -> usize {
    let place = SectionPlace {
      offset: 4096,
      identity_offset: u64::try_from(prefix.len()).unwrap(),
      len: u64::try_from(body.len()).unwrap(),
    };
    let ctx = PreDigestContext::new(place, SectionKind::Names, seal, 1).unwrap();
    let mut identity = KeyedBlake3CvStack::new(Seal(seal));
    identity.update(prefix).unwrap();
    let (first, last) = body.split_at(interior);
    let mut most = 0;
    for (at, part) in [(0, first), (interior, last)] {
      if part.is_empty() {
        continue;
      }
      let slab = ctx
        .digest_slab(u64::try_from(at).unwrap(), part.to_vec())
        .unwrap();
      assert_eq!(slab.digests(), &SectionDigests::Unkeyed);
      most = most.max(slab.identity().subtrees.len());
      identity.push_forest(slab.bytes(), slab.identity()).unwrap();
    }
    let at = (prefix.len(), body.len(), interior);
    assert_eq!(
      identity.finalize().unwrap(),
      keyed_oracle(seal, &[prefix, body]),
      "the identity at the section's end, at {at:?}"
    );
    identity.update(suffix).unwrap();
    assert_eq!(
      identity.finalize().unwrap(),
      keyed_oracle(seal, &[prefix, body, suffix]),
      "the identity past the section, at {at:?}"
    );
    most
  }

  /// W13.2-C2: Do: stream a section as pre-digested slabs starting at every byte offset `0..=2048` of
  /// a record's identity stream, with final slabs from 1 byte to several chunks and an interior slab
  /// before them, and near-cap final slabs whose whole chunks need the most subtrees. Expect: the
  /// identity is bit-exact with `blake3::Hasher::new_keyed` over the same bytes at the section's end
  /// and past it, a forest of 20 subtrees or more folds whole, and the non-vacuity counter moves.
  #[test]
  fn keyed_blake3_cv_stack_bit_exact_every_alignment_and_final_slab_lengths() {
    let seal = [0xC2u8; SEAL_BYTES];
    let slab_cap = predigest_slab_cap().get();
    let bytes = pattern_bytes(slab_cap * 2, 0x6B);
    let suffix = &bytes[7..7 + 41];
    let counted = || IDENTITY_PREDIGESTED_CHUNKS.load(Ordering::Relaxed);
    let before = counted();
    for offset in 0..=2048usize {
      let prefix = &bytes[..offset];
      for (interior, last) in [
        (0, 1),
        (0, 1023),
        (0, 1024),
        (0, 2047),
        (0, 5 * 1024 + 3),
        (1024, 1025),
        (4096, 3 * 1024 - 1),
      ] {
        let body = &bytes[offset..offset + interior + last];
        assert_forest_matches_oracle(seal, (prefix, body, suffix), interior);
      }
    }
    assert!(counted() > before, "no identity chunk came from a forest");

    let mut most = 0;
    for offset in [0usize, 105, 1023, 1024, 1025, 2048] {
      for last in [
        PIECE_BYTES - 1,
        PIECE_BYTES + 1,
        slab_cap - 2048,
        slab_cap - 1,
        slab_cap,
      ] {
        let streams = (&bytes[..offset], &bytes[offset..offset + last], suffix);
        most = most.max(assert_forest_matches_oracle(seal, streams, 0));
      }
      let body = &bytes[offset..offset + slab_cap + PIECE_BYTES + 777];
      assert_forest_matches_oracle(seal, (&bytes[..offset], body, suffix), slab_cap);
    }
    let widest = 2 * (slab_cap / blake3::CHUNK_LEN).ilog2();
    assert!(
      most + 2 >= usize::try_from(widest).unwrap(),
      "the near-cap slabs must need about the most subtrees a slab can ({most} of {widest})"
    );
  }

  /// W13.2-C2: Do: push a slab's identity chunks where the stream does not stand, or with bytes
  /// shorter than it was made of. Expect: typed `OutOfOrder` refusals, the identity unchanged.
  #[test]
  fn identity_forest_at_another_place_is_refused_unchanged() {
    let seal = [0x2Du8; SEAL_BYTES];
    let body = pattern_bytes(4096, 0x19);
    let slab = context(160, 4096, SectionKind::Names, seal, 1)
      .unwrap()
      .digest_slab(0, body.clone())
      .unwrap();
    let mut identity = KeyedBlake3CvStack::new(Seal(seal));
    identity.update(&[7u8; 104]).unwrap();
    assert!(matches!(
      identity.push_forest(&body, slab.identity()),
      Err(LogError::OutOfOrder(_))
    ));
    identity.update(&[7u8; 1]).unwrap();
    assert!(matches!(
      identity.push_forest(&body[..2048], slab.identity()),
      Err(LogError::OutOfOrder(_))
    ));
    identity.push_forest(&body, slab.identity()).unwrap();
    assert_eq!(
      identity.finalize().unwrap(),
      keyed_oracle(seal, &[&[7u8; 105], &body])
    );
  }

  /// W13.2-C2 R1 P4 8: Do: check a forest at a stream's last chunk before `u64::MAX`, its bytes ending
  /// past it, as the log does before it writes them. Expect: refused `TooLarge`, before a byte is taken.
  #[test]
  fn identity_forest_past_the_last_offset_is_refused_before_it_is_taken() {
    let last_chunk = u64::MAX - (CHUNK_LEN_U64 - 1);
    let mut identity = KeyedBlake3CvStack::new(Seal([0x2Du8; SEAL_BYTES]));
    identity.tree.total_bytes = last_chunk;
    let forest = IdentityForest {
      stream_offset: last_chunk,
      lead_len: 0,
      covered_len: 0,
      subtrees: Vec::new(),
    };
    let refused = identity.validate_forest(&[7u8; blake3::CHUNK_LEN], &forest);
    assert!(matches!(refused, Err(LogError::TooLarge)));
    let fits = identity.validate_forest(&[7u8; blake3::CHUNK_LEN - 1], &forest);
    assert!(fits.is_ok());
  }

  /// W13.2-C2 R1 P3 6: Do: ask whether a record's identity stream owns anything to let go. Expect: no,
  /// so opening, filling and finalizing one takes nothing from the heap.
  #[test]
  fn a_records_identity_stream_owns_no_heap() {
    assert!(!core::mem::needs_drop::<KeyedBlake3CvStack>());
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
    let ctx = context(4096, 2048, SectionKind::Payload, seal, 9).unwrap();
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
    for kind in [SectionKind::Texts, SectionKind::Work] {
      assert!(matches!(
        context(128, 4096, kind, seal, 1),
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
      push(&mut stack, &slab_at_1024),
      Err(StoreError::Log(LogError::OutOfOrder(_)))
    ));
    stack.update(&[1u8; 500]).unwrap();
    assert!(matches!(
      push(&mut stack, &slab_at_1024),
      Err(StoreError::Log(LogError::OutOfOrder(_)))
    ));
    let small_ctx = context(128, 1000, SectionKind::Payload, seal, 2).unwrap();
    let whole = small_ctx.digest_slab(0, vec![9u8; 1000]).unwrap();
    let mut done_stack = PlainBlake3CvStack::new();
    push(&mut done_stack, &whole).unwrap();
    assert!(matches!(
      done_stack.update(b"extra"),
      Err(StoreError::Log(LogError::OutOfOrder(_)))
    ));
  }

  /// Do: submit hostile inputs (`Texts`/`Work` kind, empty slab, past-cap slab, misaligned
  /// offset, non-power-of-two interior slab, unaligned power-of-two interior slab, `u64` overflow,
  /// past-length, out-of-order offset, post-finalized bytes). Expect: typed [`StoreError`]
  /// refusals with zero panics.
  #[test]
  fn hostile_predigest_inputs_refuse_without_panicking() {
    let seal = [0x77u8; SEAL_BYTES];
    let slab_cap = predigest_slab_cap().get();
    let total = u64::try_from(slab_cap * 4).unwrap();
    let ctx = context(128, total, SectionKind::Payload, seal, 1).unwrap();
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
    let ctx = context(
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
    assert_eq!(actual.digests(), expected.digests());
    assert_eq!(actual.identity(), expected.identity());
    assert_eq!(actual.crc32c(), expected.crc32c());
    assert_eq!(actual.context().section_token(), 42);
  }
}
