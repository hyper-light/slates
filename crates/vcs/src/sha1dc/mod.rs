//! Hardware-accelerated SHA-1 with Marc Stevens collision detection (§4.17.2, §4.17.3; A-600, A-588, A-949).
//!
//! Both git's `sha1dc_git.c` (`git_SHA1DCInit`: detection on, safe hash off) and Mercurial 7.2's
//! `thirdparty/sha1dc/cext.c` (`SHA1DCSetSafeHash(&ctx, 0)`) hash objects with SHA-1 while detecting known
//! collision attacks (SHAttered and every other Marc Stevens disturbance vector [A: Stevens, "Counter-Cryptanalysis",
//! CRYPTO 2013; B: `cr-marcstevens/sha1collisiondetection`]), refusing any input whose blocks trigger a matching
//! recompression while naming the plain SHA-1 digest.
//!
//! **Design and evidence.** Profiling initial pushes of `git.git` (424,984 objects) and `hg-src` (57,036 changesets)
//! showed RustCrypto's scalar `sha1-checked` taking ~73–74% of all daemon CPU because it runs scalar Rust SHA-1
//! compression on every 64-byte block so intermediate states at rounds 58 and 65 are always available. Across the 32
//! Stevens disturbance vectors, however, the unavoidable bit conditions (`ubc_check`) pass on a measured 4.74% of
//! uniform random blocks (95.26% return `ubc_mask == 0`).
//!
//! This module splits every 64-byte block along that boundary with **zero `unsafe`** in `slates`:
//! 1. [`ubc`] expands only `W[0..65]` (the highest word `ubc_check` reads is `W[64]`) eight blocks at a time in
//!    8-lane `[u32; 8]` arrays (`2 × u32x4` NEON/SSE registers per word, lazily allocated only when at least
//!    [`OCTET_BLOCKS`] full blocks are present) so LLVM auto-vectorizes the message schedule and Stage 1 bit-condition
//!    filters into 128-bit SIMD.
//! 2. Contiguous zero-mask runs (95.26% of blocks, averaging ~20 blocks / ~1.3 KiB per run so data stays L1-hot) feed
//!    directly into `sha1::block_api::compress` (RustCrypto `sha1 0.11.0`), which dispatches at run time to ARMv8
//!    `vsha1c/p/m/su0/su1`, x86 SHA-NI, or scalar fallback (paired under `#[cfg(miri)]` via [`compress_clean_blocks`]
//!    with canonical scalar `recompress::compress_block` because Miri does not emulate `llvm.aarch64.crypto.sha1h`).
//! 3. Only the 4.74% of single blocks with `ubc_mask != 0` run [`recompress::compress_and_check`] starting from
//!    the exact incoming chaining state `ihv`, capturing rounds 58 and 65 and running Stevens's backward/forward
//!    recompression for each set bit in `ubc_mask`.
//!
//! **What was rejected.** Whole-object fallback (running hardware SHA-1 first and falling back to scalar `sha1-checked`
//! whenever any block in the object had `ubc_mask != 0`) was ruled out by probability before coding: at 4.74% per
//! block, an 80–150 KiB Mercurial manifest (1,300–2,400 blocks) triggers at least one block with probability > 99.999%,
//! giving zero speedup on large objects. Four-lane `[u32; 4]` (924 MB/s vs 1,363 MB/s for 8-lane), `if`-branching
//! Stage 1 (breaks LLVM SLP), and raw NEON intrinsics without `unsafe` (E0133) were also measured and rejected.
//!
//! **Oracle.** Held bit-for-bit against both `sha1-checked` and an in-tree 32-DV reference oracle across golden
//! vectors, SHAttered-1/2 (including `>= 512`-byte inputs driving the 8-lane path), boundary lengths, arbitrary
//! streaming chunk splits, all 32 disturbance vectors, all 32 UBC mask bits, unperturbed round-58/65 recompression,
//! and proptest histories, with non-vacuity counters proving the 8-lane path, hardware fast path, and recompression
//! slow path all execute.
//!
//! **Upstream attribution.** The UBC filter and disturbance-vector tables translate Marc Stevens & Dan Shumow's
//! `sha1collisiondetection` (`lib/ubc_check.c`, `lib/sha1.c`):
//!
//! ```text
//! MIT License
//!
//! Copyright (c) 2017:
//!     Marc Stevens
//!     Cryptology Group
//!     Centrum Wiskunde & Informatica
//!     P.O. Box 94079, 1090 GB Amsterdam, Netherlands
//!     marc@marc-stevens.nl
//!
//!     Dan Shumow
//!     Microsoft Research
//!     danshu@microsoft.com
//!
//! Permission is hereby granted, free of charge, to any person obtaining a copy
//! of this software and associated documentation files (the "Software"), to deal
//! in the Software without restriction, including without limitation the rights
//! to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
//! copies of the Software, and to permit persons to whom the Software is
//! furnished to do so, subject to the following conditions:
//!
//! The above copyright notice and this permission notice shall be included in all
//! copies or substantial portions of the Software.
//!
//! THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
//! IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
//! FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
//! AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
//! LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
//! OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
//! SOFTWARE.
//! ```

mod recompress;
mod ubc;

/// Format: SHA-1 block length in bytes (FIPS 180-4 §5.1.1).
const BLOCK_LEN: usize = 64;

/// Format: SHA-1 digest length in bytes (FIPS 180-4 §1).
pub const DIGEST_LEN: usize = 20;

/// Format: bytes reserved at the end of the final SHA-1 padding block for the 64-bit big-endian bit length
/// (FIPS 180-4 §5.1.1).
const LENGTH_TRAILER_START: usize = 56;

/// Format: leading byte of SHA-1 message padding (`0b1000_0000`, FIPS 180-4 §5.1.1).
const PAD_LEAD_BYTE: u8 = 0x80;

/// Format: bits per byte, converting absorbed byte count to SHA-1's 64-bit message bit length.
const BITS_PER_BYTE: u64 = 8;

/// Shape: eight-block SIMD batch (`2 × u32x4` = 256-bit pair of 128-bit NEON/SSE registers, hiding load/rotate
/// latency during schedule expansion and UBC filtering).
const OCTET_BLOCKS: usize = 8;

/// Format: bytes per 32-bit SHA-1 schedule word (FIPS 180-4 §5.2.1).
const WORD_BYTES: usize = 4;

/// Format: 32-bit words in SHA-1's chaining state `H0..H4` (FIPS 180-4 §5.3.1).
const STATE_WORDS: usize = 5;

/// SHA-1's 160-bit chaining state.
type State = [u32; STATE_WORDS];

/// Format: SHA-1 initial chaining state `H0..H4` (FIPS 180-4 §5.3.1).
const INITIAL_STATE: State = [
  0x6745_2301,
  0xefcd_ab89,
  0x98ba_dcfe,
  // Format: SHA-1 initial chaining state `H3..H4` (FIPS 180-4 §5.3.1).
  0x1032_5476,
  0xc3d2_e1f0,
];

/// An input in which SHA-1 collision detection found a known collision attack, carrying the input's plain SHA-1 digest
/// (as git's `sha1dc_git.c` and Mercurial's `thirdparty/sha1dc/cext.c` compute with `safe_hash = false`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CollisionAttack {
  /// The plain SHA-1 digest of the colliding input.
  pub sha1: [u8; DIGEST_LEN],
}

/// Streaming SHA-1 hasher with Marc Stevens collision detection (`detect_collision = true`, `safe_hash = false`).
///
/// Occupies 96 bytes on the stack (no heap allocation, no internal 80-word buffers retained across calls).
#[derive(Clone)]
pub struct Hasher {
  state: State,
  total_bytes: u64,
  tail: [u8; BLOCK_LEN],
  tail_len: u8,
  found_collision: bool,
  #[cfg(test)]
  fast_blocks: u64,
  #[cfg(test)]
  recompressed_blocks: u64,
  #[cfg(test)]
  octet_batches: u64,
}

impl Default for Hasher {
  fn default() -> Self {
    Self::new()
  }
}

impl Hasher {
  /// A fresh collision-detecting SHA-1 hasher with safe-hash mitigation disabled.
  #[inline]
  pub const fn new() -> Self {
    Self {
      state: INITIAL_STATE,
      total_bytes: 0,
      tail: [0; BLOCK_LEN],
      tail_len: 0,
      found_collision: false,
      #[cfg(test)]
      fast_blocks: 0,
      #[cfg(test)]
      recompressed_blocks: 0,
      #[cfg(test)]
      octet_batches: 0,
    }
  }

  /// Absorbs `bytes` into the running hash and collision detector.
  #[inline]
  pub fn update(&mut self, mut bytes: &[u8]) {
    let added = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
    self.total_bytes = self.total_bytes.wrapping_add(added);

    let used = usize::from(self.tail_len);
    if used > 0 {
      let need = BLOCK_LEN.saturating_sub(used);
      if bytes.len() < need {
        if let Some(dst) = self.tail.get_mut(used..used.saturating_add(bytes.len())) {
          dst.copy_from_slice(bytes);
        }
        self.tail_len = u8::try_from(used.saturating_add(bytes.len())).unwrap_or(0);
        return;
      }
      if let (Some(dst), Some(head)) = (self.tail.get_mut(used..BLOCK_LEN), bytes.get(..need)) {
        dst.copy_from_slice(head);
      }
      let full = self.tail;
      self.tail_len = 0;
      self.process_one(&full);
      bytes = bytes.get(need..).unwrap_or_default();
    }

    let (blocks, remainder) = bytes.as_chunks::<BLOCK_LEN>();
    if !blocks.is_empty() {
      self.process_blocks(blocks);
    }
    if !remainder.is_empty() {
      if let Some(dst) = self.tail.get_mut(..remainder.len()) {
        dst.copy_from_slice(remainder);
      }
      self.tail_len = u8::try_from(remainder.len()).unwrap_or(0);
    }
  }

  /// Finalizes the hash, returning the 20-byte digest or [`CollisionAttack`] if any block triggered a collision.
  #[inline]
  pub fn finish(mut self) -> Result<[u8; DIGEST_LEN], CollisionAttack> {
    let bit_len = self.total_bytes.wrapping_mul(BITS_PER_BYTE);
    let used = usize::from(self.tail_len);
    let mut pad_block = [0u8; BLOCK_LEN];
    if let (Some(dst), Some(src)) = (pad_block.get_mut(..used), self.tail.get(..used)) {
      dst.copy_from_slice(src);
    }
    if let Some(slot) = pad_block.get_mut(used) {
      *slot = PAD_LEAD_BYTE;
    }
    if used >= LENGTH_TRAILER_START {
      self.process_one(&pad_block);
      pad_block = [0u8; BLOCK_LEN];
    }
    if let Some(trailer) = pad_block.get_mut(LENGTH_TRAILER_START..BLOCK_LEN) {
      trailer.copy_from_slice(&bit_len.to_be_bytes());
    }
    self.process_one(&pad_block);

    let sha1 = encode_state(&self.state);
    if self.found_collision {
      Err(CollisionAttack { sha1 })
    } else {
      Ok(sha1)
    }
  }

  /// Processes a slice of complete 64-byte blocks: eight-block NEON/SSE SIMD UBC filtering when at least
  /// [`OCTET_BLOCKS`] blocks are present, routing contiguous zero-mask runs directly to hardware SHA-1 compression
  /// and passing already-expanded `W[0..57]` schedules straight to exact single-block recompression for triggered lanes.
  fn process_blocks(&mut self, blocks: &[[u8; BLOCK_LEN]]) {
    let (octets, trailing) = blocks.as_chunks::<OCTET_BLOCKS>();
    if !octets.is_empty() {
      self.process_octets(blocks, octets);
    }
    if !trailing.is_empty() {
      self.process_trailing(trailing);
    }
  }

  /// Processes one or more full eight-block octets via zero-spill 4-lane SIMD UBC, reusing one 352-byte
  /// `OctetScratch` across every octet in the call and flushing contiguous zero-mask runs straight to hardware SHA-1.
  #[inline(never)]
  fn process_octets(
    &mut self,
    blocks: &[[u8; BLOCK_LEN]],
    octets: &[[[u8; BLOCK_LEN]; OCTET_BLOCKS]],
  ) {
    let mut clean_start: usize = 0;
    let mut scratch = ubc::OctetScratch::new();

    for (octet_index, octet) in octets.iter().enumerate() {
      #[cfg(test)]
      {
        self.octet_batches = self.octet_batches.saturating_add(1);
      }
      let masks = ubc::check_octet(octet, &mut scratch);
      let any =
        masks[0] | masks[1] | masks[2] | masks[3] | masks[4] | masks[5] | masks[6] | masks[7];
      if any == 0 {
        continue;
      }
      let octet_block_start = octet_index.saturating_mul(OCTET_BLOCKS);
      self.flush_clean_run(blocks, clean_start, octet_block_start);
      self.process_octet_mixed(octet, &masks);
      clean_start = octet_block_start.saturating_add(OCTET_BLOCKS);
    }

    let octets_end = octets.len().saturating_mul(OCTET_BLOCKS);
    self.flush_clean_run(blocks, clean_start, octets_end);
  }

  /// Processes a single octet where at least one lane triggered a DV bit, batching adjacent clean lanes into hardware
  /// SHA-1 and running exact single-block recompression for triggered lanes.
  fn process_octet_mixed(
    &mut self,
    octet: &[[u8; BLOCK_LEN]; OCTET_BLOCKS],
    masks: &[u32; OCTET_BLOCKS],
  ) {
    let mut clean_start: usize = 0;
    for (lane, (&block, &mask)) in octet.iter().zip(masks).enumerate() {
      if mask == 0 {
        continue;
      }
      self.flush_clean_run(octet, clean_start, lane);
      self.process_triggered(&block, mask);
      clean_start = lane.saturating_add(1);
    }
    self.flush_clean_run(octet, clean_start, octet.len());
  }

  /// Processes `1..OCTET_BLOCKS` trailing blocks with single-block UBC filtering without allocating batch scratch.
  fn process_trailing(&mut self, trailing: &[[u8; BLOCK_LEN]]) {
    let mut tail_clean_start: usize = 0;
    for (index, block) in trailing.iter().enumerate() {
      let mask = ubc::check_one(block);
      if mask == 0 {
        continue;
      }
      self.flush_clean_run(trailing, tail_clean_start, index);
      self.process_triggered(block, mask);
      tail_clean_start = index.saturating_add(1);
    }
    self.flush_clean_run(trailing, tail_clean_start, trailing.len());
  }

  /// Processes one standalone 64-byte block (the boundary stitch block or a padding block).
  #[inline]
  fn process_one(&mut self, block: &[u8; BLOCK_LEN]) {
    let mask = ubc::check_one(block);
    if mask == 0 {
      self.compress_fast(core::slice::from_ref(block));
    } else {
      self.process_triggered(block, mask);
    }
  }

  /// Feeds a contiguous run of zero-UBC-mask blocks `blocks[start..end]` to hardware SHA-1 compression.
  #[inline]
  fn flush_clean_run(&mut self, blocks: &[[u8; BLOCK_LEN]], start: usize, end: usize) {
    if start >= end {
      return;
    }
    if let Some(run) = blocks.get(start..end) {
      self.compress_fast(run);
    }
  }

  /// Runs hardware-accelerated SHA-1 compression over blocks known to have `ubc_mask == 0`.
  #[inline]
  fn compress_fast(&mut self, blocks: &[[u8; BLOCK_LEN]]) {
    compress_clean_blocks(&mut self.state, blocks);
    #[cfg(test)]
    {
      self.fast_blocks = self
        .fast_blocks
        .saturating_add(u64::try_from(blocks.len()).unwrap_or(u64::MAX));
    }
  }

  /// Runs single-block SHA-1 compression with intermediate states and Stevens recompression for `mask != 0`.
  #[cold]
  #[inline(never)]
  fn process_triggered(&mut self, block: &[u8; BLOCK_LEN], mask: u32) {
    if recompress::compress_and_check(&mut self.state, block, mask) {
      self.found_collision = true;
    }
    #[cfg(test)]
    {
      self.recompressed_blocks = self.recompressed_blocks.saturating_add(1);
    }
  }

  /// Non-vacuity test counter: blocks compressed through hardware SHA-1 (`ubc_mask == 0`).
  #[cfg(test)]
  pub(crate) fn fast_blocks(&self) -> u64 {
    self.fast_blocks
  }

  /// Non-vacuity test counter: blocks checked through Stevens recompression (`ubc_mask != 0`).
  #[cfg(test)]
  pub(crate) fn recompressed_blocks(&self) -> u64 {
    self.recompressed_blocks
  }

  /// Non-vacuity test counter: full eight-block SIMD octets processed by [`Self::process_octets`].
  #[cfg(test)]
  pub(crate) fn octet_batches(&self) -> u64 {
    self.octet_batches
  }
}

/// Compresses zero-UBC-mask blocks through hardware-accelerated SHA-1 (`sha1::block_api::compress`: ARMv8 SHA, x86
/// SHA-NI, or scalar fallback).
#[cfg(not(miri))]
#[inline]
fn compress_clean_blocks(state: &mut State, blocks: &[[u8; BLOCK_LEN]]) {
  sha1::block_api::compress(state, blocks);
}

/// Compresses zero-UBC-mask blocks through canonical scalar SHA-1 under Miri, because `sha1 0.11.0`'s ARMv8 crypto
/// backend invokes `llvm.aarch64.crypto.sha1h`, which Miri does not emulate.
#[cfg(miri)]
#[inline]
fn compress_clean_blocks(state: &mut State, blocks: &[[u8; BLOCK_LEN]]) {
  for block in blocks {
    recompress::compress_block(state, block);
  }
}

/// One-shot collision-detecting SHA-1 of `bytes`.
#[inline]
pub fn hash(bytes: &[u8]) -> Result<[u8; DIGEST_LEN], CollisionAttack> {
  let mut hasher = Hasher::new();
  hasher.update(bytes);
  hasher.finish()
}

/// Encodes the five big-endian SHA-1 state words into a 20-byte digest.
#[inline]
fn encode_state(state: &State) -> [u8; DIGEST_LEN] {
  let [h0, h1, h2, h3, h4] = *state;
  let pieces = [
    h0.to_be_bytes(),
    h1.to_be_bytes(),
    h2.to_be_bytes(),
    h3.to_be_bytes(),
    h4.to_be_bytes(),
  ];
  let mut out = [0u8; DIGEST_LEN];
  for (dst, src) in out.as_chunks_mut::<WORD_BYTES>().0.iter_mut().zip(pieces) {
    *dst = src;
  }
  out
}

#[cfg(test)]
mod oracle;
#[cfg(test)]
mod tests;
