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
//! 1. [`bitslice`] processes full 64-block (`4 KiB`, `u64::BITS`) chunks on `>= 4 KiB` inputs using a hybrid
//!    128-bit NEON (`add`/`shl`/`ushr`/`bif`/`sli`) + 4-instruction `u64` XOR-swap transpose (`3.95 ns/blk`), a
//!    17-word linearized rolling bit-plane ring (`p = (bit + 20) & 31`, `3.7 KiB` ring + `2.8 KiB` UBC tail,
//!    evaluating only the `843` live planes instead of `1,568`, `2.96 ns/blk`), and exact branchless 32-DV
//!    bit-sliced evaluation (`0.42 ns/blk`, zero Stage 2 refinement) — cutting UBC from `21.85 ns/blk` to
//!    `7.37 ns/blk` and pushing `200 KiB` throughput from `1,390 MB/s` to `2,027 MB/s` (`+45.9%`).
//! 2. [`ubc`] handles `< 4 KiB` remainders via 4-lane 128-bit NEON (`Quad([u32; 4])`, `OCTET_BLOCKS = 8`, 0 stack
//!    spills in `expand_57_x4`/`stage1_b0_x4`, 3 NEON stack spills in `stage1_b2_x4` on arm64) and 4-wide `rotl2`
//!    single-block expansion (`check_one`), keeping `64 B` (`~941 MB/s`) and `512 B` (`~1,400–1,478 MB/s`)
//!    scratch-free and unregressed.
//! 3. Contiguous zero-mask runs (95.26% of blocks, coalesced across 64-block chunk boundaries) feed directly into
//!    `sha1::block_api::compress` (RustCrypto `sha1 0.11.0`), dispatching at run time to ARMv8 `vsha1c/p/m/su0/su1`,
//!    x86 SHA-NI, or scalar fallback (paired under `#[cfg(miri)]` via [`compress_clean_blocks`] with canonical scalar
//!    `recompress::compress_block` because Miri does not emulate `llvm.aarch64.crypto.sha1h`).
//! 4. Only the 4.74% of single blocks with `ubc_mask != 0` run [`recompress::compress_and_check`] starting from
//!    the exact incoming chaining state `ihv`, capturing rounds 58 and 65 and running Stevens's backward/forward
//!    recompression for each set bit in `ubc_mask`.
//!
//! **What was rejected.** Whole-object fallback (running hardware SHA-1 first and falling back to scalar `sha1-checked`
//! whenever any block in the object had `ubc_mask != 0`) was ruled out by probability before coding: at 4.74% per
//! block, an 80–150 KiB Mercurial manifest (1,300–2,400 blocks) triggers at least one block with probability > 99.999%,
//! giving zero speedup on large objects. Pure `[u64; 2]` scalarized 6-stage transpose (`12,032` insns, `10.1 ns/blk`),
//! unrolled `u16x8`/`u32x4` transpose (`16,103` insns/tile, `86.4 ns/blk`), byte-indexed `trn1_*` (`6,704` insns,
//! `5.39 ns/blk`), split `expand_lo`/`expand_hi` (`4.32` vs `2.96 ns/blk`), and raw NEON intrinsics without `unsafe`
//! (E0133) were also measured and rejected.
//!
//! **Oracle.** Held bit-for-bit against both `sha1-checked` and an in-tree 32-DV reference oracle across golden
//! vectors, SHAttered-1/2 (including `>= 512 B`, `>= 4 KiB`, and `>= 8 KiB` inputs driving the octet and 64-block
//! bit-sliced paths), boundary lengths (`256 B`, `512 B`, `4,096 B ± 64 B`, `8,192 B ± 64 B`), arbitrary streaming
//! chunk splits, all 32 disturbance vectors, all 32 UBC mask bits at every lane offset `0..64`, unperturbed
//! round-58/65 recompression, and proptest histories, with non-vacuity counters proving the 64-block bit-sliced,
//! 8-block octet, hardware fast, and recompression slow paths all execute.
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

mod bitslice;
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
  #[cfg(test)]
  bitslice_batches: u64,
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
      #[cfg(test)]
      bitslice_batches: 0,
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

  /// Processes a slice of complete 64-byte blocks: 64-block bit-sliced UBC filtering when at least
  /// [`bitslice::BITSLICE_BLOCKS`] (`4 KiB`) blocks are present, falling through to eight-block 4-lane SIMD octets
  /// and single-block trailing filtering for the `< 4 KiB` remainder.
  fn process_blocks(&mut self, blocks: &[[u8; BLOCK_LEN]]) {
    let (batches, rest) = blocks.as_chunks::<{ bitslice::BITSLICE_BLOCKS }>();
    if !batches.is_empty() {
      self.process_bitsliced(blocks, batches);
    }
    let (octets, trailing) = rest.as_chunks::<OCTET_BLOCKS>();
    if !octets.is_empty() {
      self.process_octets(rest, octets);
    }
    if !trailing.is_empty() {
      self.process_trailing(trailing);
    }
  }

  /// Processes one or more full 64-block (`4 KiB`) chunks via 64-lane `u64` bit-sliced UBC filtering, reusing one
  /// 7.5 KiB (7,712 B) L1D-resident [`bitslice::BitSliceScratch`] across every chunk and coalescing contiguous
  /// zero-mask runs directly across chunk boundaries into hardware SHA-1 compression.
  #[inline(never)]
  fn process_bitsliced(
    &mut self,
    blocks: &[[u8; BLOCK_LEN]],
    batches: &[[[u8; BLOCK_LEN]; bitslice::BITSLICE_BLOCKS]],
  ) {
    let mut clean_start: usize = 0;
    let mut scratch = bitslice::BitSliceScratch::new();

    for (batch_index, batch) in batches.iter().enumerate() {
      #[cfg(test)]
      {
        self.bitslice_batches = self.bitslice_batches.saturating_add(1);
      }
      let (dv, any) = bitslice::check_64(batch, &mut scratch);
      if any == 0 {
        continue;
      }
      let base = batch_index.saturating_mul(bitslice::BITSLICE_BLOCKS);
      let mut remaining = any;
      while remaining != 0 {
        let lane_u32 = remaining.trailing_zeros();
        remaining &= remaining.wrapping_sub(1);
        let Ok(lane) = usize::try_from(lane_u32) else {
          continue;
        };
        let block_index = base.saturating_add(lane);
        self.flush_clean_run(blocks, clean_start, block_index);
        if let Some(block) = batch.get(lane) {
          let mask = bitslice::lane_mask(&dv, lane_u32);
          self.process_triggered(block, mask);
        }
        clean_start = block_index.saturating_add(1);
      }
    }

    let covered = batches.len().saturating_mul(bitslice::BITSLICE_BLOCKS);
    self.flush_clean_run(blocks, clean_start, covered);
  }

  /// Processes one or more full eight-block octets via 4-lane SIMD UBC, reusing one 912-byte [`ubc::OctetScratch`]
  /// holding `W[0..57]` (`[Quad; 57]`) across every octet in the call and flushing contiguous zero-mask runs straight
  /// to hardware SHA-1.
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

  /// Non-vacuity test counter: full 64-block bit-sliced chunks processed by [`Self::process_bitsliced`].
  #[cfg(test)]
  pub(crate) fn bitslice_batches(&self) -> u64 {
    self.bitslice_batches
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
