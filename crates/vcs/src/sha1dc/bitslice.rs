//! 64-block bit-sliced Marc Stevens UBC filter for `>= 4 KiB` SHA-1 inputs (§4.17.2, §4.17.3; A-949).
//!
//! Processes 64 complete 64-byte SHA-1 blocks (`4,096 B`, one `u64` machine word per bit-plane) in a single
//! zero-`unsafe`, zero-bounds-check pass:
//! 1. **Hybrid NEON + 4-instruction SWAR bit-and-byte transpose (`transpose_64`)**: loads four 16-byte word tiles
//!    (`W[4q..4q+4]`) from 8 groups of 8 blocks, performs Stages 1–3 as a 128-bit NEON in-byte bit-select butterfly
//!    (`add.16b`/`shl.16b`/`ushr.16b` + `bif.16b` + `sli.16b`), and finishes Stages 4–6 as a zero-spill 4-instruction
//!    `u64` XOR-swap (`eor+lsr`, `and`, `eor+lsl`, `eor`), skipping dead input bit-planes (`be_byte 2` low nibble and
//!    `be_byte 3` bits `5..7`) with zero `ldrb` scalarization and zero stack spills (`887` insns, `3.95 ns/blk`).
//! 2. **17-word linearized rolling ring (`expand_rolling_64`)**: stores bit-planes in shifted linear order
//!    `p = (bit + 20) & 31` (`0..28`), eliminating bit-31 wrap-around and skipping the 4 never-referenced bit
//!    positions `{8, 9, 10, 11}` as well as dead per-step bit-planes (`843` vs `1,568` planes, a 46% reduction).
//!    Because `t % 17` is distinct from `(t - {3, 8, 14, 16}) % 17`, `get_disjoint_mut` gives LLVM five `noalias`
//!    compile-time-length slices that lower directly to 128-bit NEON `eor3.16b` + `eor.16b` inside a `3.7 KiB` ring.
//!    Words `W[35..=64]` write their 12 UBC-relevant bit-planes (`p = 16..28`, `2.8 KiB` total) straight to `tail`.
//! 3. **Exact 32-DV bit-sliced evaluation (`eval_all_32_dvs`)**: evaluates all 156 Stevens UBC equations across all
//!    64 blocks simultaneously in two register-resident branchless passes (`eval_b0_dvs` for the 22 `b = 0` DVs and
//!    `eval_b2_dvs` for the 10 `b = 2` DVs — zero shared equations, zero Stage 2 scalar refinement), returning the
//!    32 exact 64-bit survival masks and their union `any_triggered` so the caller extracts 32-bit masks only for
//!    the ~4.74% triggered lanes.
//!
//! Translates the 156 bit-relation equations from `cr-marcstevens/sha1collisiondetection` (`lib/ubc_check.c`,
//! generated from `tools/data/3565`):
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

use super::BLOCK_LEN;

/// Shape: 64-block bit-sliced batch width (`u64::BITS`), one machine-word bit per block (`4,096 B`).
pub(super) const BITSLICE_BLOCKS: usize = u64::BITS as usize;

/// Format: number of Marc Stevens SHA-1 disturbance vectors (`tools/data/3565`).
pub(super) const DV_COUNT: usize = 32;

/// Shape: 17-word rolling message-schedule ring (`16` history words + `1` non-aliasing output slot; `t % 17` is
/// pairwise distinct from `(t - {3, 8, 14, 16}) % 17`).
const RING_LEN: usize = 17;

/// Shape: live bit-planes per SHA-1 word in shifted linear order `p = (bit + 20) & 31` (`0..28`; bits `8..=11`
/// are never read by any Stevens UBC equation or any transitive predecessor in `W[0..65]`).
const PLANES: usize = 28;

/// Shape: UBC-relevant schedule words `W[35..=64]` (`65 - 35 = 30`).
const TAIL_WORDS: usize = 30;

/// Shape: UBC-relevant contiguous bit-plane window `p = 16..28` (`bits 28..=30` and `0..=7`, 12 planes = 96 B).
const TAIL_PLANES: usize = 12;

/// Shape: starting plane index `p = 16` (SHA-1 word bit `28`) of the 12-plane UBC tail window.
const TAIL_PLANE_BASE: usize = 16;

/// Shape: 16-byte tile width (4 SHA-1 big-endian words = one 128-bit NEON vector) for [`transpose_64`].
const TILE_BYTES: usize = 16;

/// Shape: 8-byte lane width (`u64`) splitting a 16-byte tile into two 64-bit word pairs.
const U64_BYTES: usize = 8;

/// Shape: 8 blocks per sub-group in the `8 × 8` two-level bit-and-byte transpose (`64 / 8 = 8`).
const GROUP_SIZE: usize = 8;

/// Format: bit-swap mask selecting even 1-bit positions within each byte (`0b0101_0101`).
const MASK_1BIT: u8 = 0x55;

/// Format: bit-swap mask selecting even 2-bit pairs within each byte (`0b0011_0011`).
const MASK_2BIT: u8 = 0x33;

/// Format: bit-swap mask selecting low 4-bit nibbles within each byte (`0b0000_1111`).
const MASK_4BIT: u8 = 0x0f;

/// Format: byte-swap mask selecting even 8-bit bytes across 64 bits (`0x00ff_00ff_00ff_00ff`).
const MASK_8BIT: u64 = 0x00ff_00ff_00ff_00ff;

/// Format: halfword-swap mask selecting even 16-bit lanes across 64 bits (`0x0000_ffff_0000_ffff`).
const MASK_16BIT: u64 = 0x0000_ffff_0000_ffff;

/// Format: word-swap mask selecting the low 32-bit lane across 64 bits (`0x0000_0000_ffff_ffff`).
const MASK_32BIT: u64 = 0x0000_0000_ffff_ffff;

/// Format: 1-bit shift for Stage 1 of the in-byte 8×8 NEON bit butterfly.
const SHIFT_1BIT: u32 = 1;

/// Format: 2-bit shift for Stage 2 of the in-byte 8×8 NEON bit butterfly.
const SHIFT_2BIT: u32 = 2;

/// Format: 4-bit shift for Stage 3 of the in-byte 8×8 NEON bit butterfly.
const SHIFT_4BIT: u32 = 4;

/// Format: 8-bit shift for Stage 4 of the 8×8 `u64` XOR-swap byte transpose.
const SHIFT_8BIT: u32 = 8;

/// Format: 16-bit shift for Stage 5 of the 8×8 `u64` XOR-swap halfword transpose.
const SHIFT_16BIT: u32 = 16;

/// Format: 32-bit shift for Stage 6 of the 8×8 `u64` XOR-swap word transpose.
const SHIFT_32BIT: u32 = 32;

/// Format: tail plane offset for SHA-1 word bit `28` (`p = 16 - 16 = 0`).
const TP_B28: usize = 0;
/// Format: tail plane offset for SHA-1 word bit `29` (`p = 17 - 16 = 1`).
const TP_B29: usize = 1;
/// Format: tail plane offset for SHA-1 word bit `30` (`p = 18 - 16 = 2`).
const TP_B30: usize = 2;
/// Format: tail plane offset for SHA-1 word bit `0` (`p = 20 - 16 = 4`).
const TP_B0: usize = 4;
/// Format: tail plane offset for SHA-1 word bit `1` (`p = 21 - 16 = 5`).
const TP_B1: usize = 5;
/// Format: tail plane offset for SHA-1 word bit `2` (`p = 22 - 16 = 6`).
const TP_B2: usize = 6;
/// Format: tail plane offset for SHA-1 word bit `3` (`p = 23 - 16 = 7`).
const TP_B3: usize = 7;
/// Format: tail plane offset for SHA-1 word bit `4` (`p = 24 - 16 = 8`).
const TP_B4: usize = 8;
/// Format: tail plane offset for SHA-1 word bit `5` (`p = 25 - 16 = 9`).
const TP_B5: usize = 9;
/// Format: tail plane offset for SHA-1 word bit `6` (`p = 26 - 16 = 10`).
const TP_B6: usize = 10;
/// Format: tail plane offset for SHA-1 word bit `7` (`p = 27 - 16 = 11`).
const TP_B7: usize = 11;

/// Format: 17-word rolling ring slot `0` (`t % 17`).
const R0: usize = 0;
/// Format: 17-word rolling ring slot `1` (`t % 17`).
const R1: usize = 1;
/// Format: 17-word rolling ring slot `2` (`t % 17`).
const R2: usize = 2;
/// Format: 17-word rolling ring slot `3` (`t % 17`).
const R3: usize = 3;
/// Format: 17-word rolling ring slot `4` (`t % 17`).
const R4: usize = 4;
/// Format: 17-word rolling ring slot `5` (`t % 17`).
const R5: usize = 5;
/// Format: 17-word rolling ring slot `6` (`t % 17`).
const R6: usize = 6;
/// Format: 17-word rolling ring slot `7` (`t % 17`).
const R7: usize = 7;
/// Format: 17-word rolling ring slot `8` (`t % 17`).
const R8: usize = 8;
/// Format: 17-word rolling ring slot `9` (`t % 17`).
const R9: usize = 9;
/// Format: 17-word rolling ring slot `10` (`t % 17`).
const R10: usize = 10;
/// Format: 17-word rolling ring slot `11` (`t % 17`).
const R11: usize = 11;
/// Format: 17-word rolling ring slot `12` (`t % 17`).
const R12: usize = 12;
/// Format: 17-word rolling ring slot `13` (`t % 17`).
const R13: usize = 13;
/// Format: 17-word rolling ring slot `14` (`t % 17`).
const R14: usize = 14;
/// Format: 17-word rolling ring slot `15` (`t % 17`).
const R15: usize = 15;
/// Format: 17-word rolling ring slot `16` (`t % 17`).
const R16: usize = 16;
/// Format: linearized bit-plane index `1` (`p = (bit + 20) & 31`, `0..28`).
const P1: usize = 1;
/// Format: linearized bit-plane index `2` (`p = (bit + 20) & 31`, `0..28`).
const P2: usize = 2;
/// Format: linearized bit-plane index `3` (`p = (bit + 20) & 31`, `0..28`).
const P3: usize = 3;
/// Format: linearized bit-plane index `4` (`p = (bit + 20) & 31`, `0..28`).
const P4: usize = 4;
/// Format: linearized bit-plane index `5` (`p = (bit + 20) & 31`, `0..28`).
const P5: usize = 5;
/// Format: linearized bit-plane index `6` (`p = (bit + 20) & 31`, `0..28`).
const P6: usize = 6;
/// Format: linearized bit-plane index `7` (`p = (bit + 20) & 31`, `0..28`).
const P7: usize = 7;
/// Format: linearized bit-plane index `8` (`p = (bit + 20) & 31`, `0..28`).
const P8: usize = 8;
/// Format: linearized bit-plane index `9` (`p = (bit + 20) & 31`, `0..28`).
const P9: usize = 9;
/// Format: linearized bit-plane index `10` (`p = (bit + 20) & 31`, `0..28`).
const P10: usize = 10;
/// Format: linearized bit-plane index `11` (`p = (bit + 20) & 31`, `0..28`).
const P11: usize = 11;
/// Format: linearized bit-plane index `12` (`p = (bit + 20) & 31`, `0..28`).
const P12: usize = 12;
/// Format: linearized bit-plane index `13` (`p = (bit + 20) & 31`, `0..28`).
const P13: usize = 13;
/// Format: linearized bit-plane index `14` (`p = (bit + 20) & 31`, `0..28`).
const P14: usize = 14;
/// Format: linearized bit-plane index `15` (`p = (bit + 20) & 31`, `0..28`).
const P15: usize = 15;
/// Format: linearized bit-plane index `16` (`p = (bit + 20) & 31`, `0..28`).
const P16: usize = 16;
/// Format: linearized bit-plane index `17` (`p = (bit + 20) & 31`, `0..28`).
const P17: usize = 17;
/// Format: linearized bit-plane index `20` (`p = (bit + 20) & 31`, `0..28`).
const P20: usize = 20;
/// Format: linearized bit-plane index `25` (`p = (bit + 20) & 31`, `0..28`).
const P25: usize = 25;
/// Format: linearized bit-plane index `26` (`p = (bit + 20) & 31`, `0..28`).
const P26: usize = 26;
/// Format: linearized bit-plane index `27` (`p = (bit + 20) & 31`, `0..28`).
const P27: usize = 27;
/// Format: exclusive upper bound (`PLANES = 28`) of the linearized bit-plane range `0..28` (`p = (bit + 20) & 31`).
const P28: usize = 28;
/// Format: UBC tail slot for `W[35]` (`35 - 35 = 0`).
const TW35: usize = 0;
/// Format: UBC tail slot for `W[36]` (`36 - 35 = 1`).
const TW36: usize = 1;
/// Format: UBC tail slot for `W[37]` (`37 - 35 = 2`).
const TW37: usize = 2;
/// Format: UBC tail slot for `W[38]` (`38 - 35 = 3`).
const TW38: usize = 3;
/// Format: UBC tail slot for `W[39]` (`39 - 35 = 4`).
const TW39: usize = 4;
/// Format: UBC tail slot for `W[40]` (`40 - 35 = 5`).
const TW40: usize = 5;
/// Format: UBC tail slot for `W[41]` (`41 - 35 = 6`).
const TW41: usize = 6;
/// Format: UBC tail slot for `W[42]` (`42 - 35 = 7`).
const TW42: usize = 7;
/// Format: UBC tail slot for `W[43]` (`43 - 35 = 8`).
const TW43: usize = 8;
/// Format: UBC tail slot for `W[44]` (`44 - 35 = 9`).
const TW44: usize = 9;
/// Format: UBC tail slot for `W[45]` (`45 - 35 = 10`).
const TW45: usize = 10;
/// Format: UBC tail slot for `W[46]` (`46 - 35 = 11`).
const TW46: usize = 11;
/// Format: UBC tail slot for `W[47]` (`47 - 35 = 12`).
const TW47: usize = 12;
/// Format: UBC tail slot for `W[48]` (`48 - 35 = 13`).
const TW48: usize = 13;
/// Format: UBC tail slot for `W[49]` (`49 - 35 = 14`).
const TW49: usize = 14;
/// Format: UBC tail slot for `W[50]` (`50 - 35 = 15`).
const TW50: usize = 15;
/// Format: UBC tail slot for `W[51]` (`51 - 35 = 16`).
const TW51: usize = 16;
/// Format: UBC tail slot for `W[52]` (`52 - 35 = 17`).
const TW52: usize = 17;
/// Format: UBC tail slot for `W[53]` (`53 - 35 = 18`).
const TW53: usize = 18;
/// Format: UBC tail slot for `W[54]` (`54 - 35 = 19`).
const TW54: usize = 19;
/// Format: UBC tail slot for `W[55]` (`55 - 35 = 20`).
const TW55: usize = 20;
/// Format: UBC tail slot for `W[56]` (`56 - 35 = 21`).
const TW56: usize = 21;
/// Format: UBC tail slot for `W[57]` (`57 - 35 = 22`).
const TW57: usize = 22;
/// Format: UBC tail slot for `W[58]` (`58 - 35 = 23`).
const TW58: usize = 23;
/// Format: UBC tail slot for `W[59]` (`59 - 35 = 24`).
const TW59: usize = 24;
/// Format: UBC tail slot for `W[60]` (`60 - 35 = 25`).
const TW60: usize = 25;
/// Format: UBC tail slot for `W[61]` (`61 - 35 = 26`).
const TW61: usize = 26;
/// Format: UBC tail slot for `W[62]` (`62 - 35 = 27`).
const TW62: usize = 27;
/// Format: UBC tail slot for `W[63]` (`63 - 35 = 28`).
const TW63: usize = 28;
/// Format: UBC tail slot for `W[64]` (`64 - 35 = 29`).
const TW64: usize = 29;
/// Format: Stevens disturbance-vector index `0` (`DV_I_43_0`).
const DV_00: usize = 0;
/// Format: Stevens disturbance-vector index `1` (`DV_I_44_0`).
const DV_01: usize = 1;
/// Format: Stevens disturbance-vector index `2` (`DV_I_45_0`).
const DV_02: usize = 2;
/// Format: Stevens disturbance-vector index `3` (`DV_I_46_0`).
const DV_03: usize = 3;
/// Format: Stevens disturbance-vector index `4` (`DV_I_46_2`).
const DV_04: usize = 4;
/// Format: Stevens disturbance-vector index `5` (`DV_I_47_0`).
const DV_05: usize = 5;
/// Format: Stevens disturbance-vector index `6` (`DV_I_47_2`).
const DV_06: usize = 6;
/// Format: Stevens disturbance-vector index `7` (`DV_I_48_0`).
const DV_07: usize = 7;
/// Format: Stevens disturbance-vector index `8` (`DV_I_48_2`).
const DV_08: usize = 8;
/// Format: Stevens disturbance-vector index `9` (`DV_I_49_0`).
const DV_09: usize = 9;
/// Format: Stevens disturbance-vector index `10` (`DV_I_49_2`).
const DV_10: usize = 10;
/// Format: Stevens disturbance-vector index `11` (`DV_I_50_0`).
const DV_11: usize = 11;
/// Format: Stevens disturbance-vector index `12` (`DV_I_50_2`).
const DV_12: usize = 12;
/// Format: Stevens disturbance-vector index `13` (`DV_I_51_0`).
const DV_13: usize = 13;
/// Format: Stevens disturbance-vector index `14` (`DV_I_51_2`).
const DV_14: usize = 14;
/// Format: Stevens disturbance-vector index `15` (`DV_I_52_0`).
const DV_15: usize = 15;
/// Format: Stevens disturbance-vector index `16` (`DV_II_45_0`).
const DV_16: usize = 16;
/// Format: Stevens disturbance-vector index `17` (`DV_II_46_0`).
const DV_17: usize = 17;
/// Format: Stevens disturbance-vector index `18` (`DV_II_46_2`).
const DV_18: usize = 18;
/// Format: Stevens disturbance-vector index `19` (`DV_II_47_0`).
const DV_19: usize = 19;
/// Format: Stevens disturbance-vector index `20` (`DV_II_48_0`).
const DV_20: usize = 20;
/// Format: Stevens disturbance-vector index `21` (`DV_II_49_0`).
const DV_21: usize = 21;
/// Format: Stevens disturbance-vector index `22` (`DV_II_49_2`).
const DV_22: usize = 22;
/// Format: Stevens disturbance-vector index `23` (`DV_II_50_0`).
const DV_23: usize = 23;
/// Format: Stevens disturbance-vector index `24` (`DV_II_50_2`).
const DV_24: usize = 24;
/// Format: Stevens disturbance-vector index `25` (`DV_II_51_0`).
const DV_25: usize = 25;
/// Format: Stevens disturbance-vector index `26` (`DV_II_51_2`).
const DV_26: usize = 26;
/// Format: Stevens disturbance-vector index `27` (`DV_II_52_0`).
const DV_27: usize = 27;
/// Format: Stevens disturbance-vector index `28` (`DV_II_53_0`).
const DV_28: usize = 28;
/// Format: Stevens disturbance-vector index `29` (`DV_II_54_0`).
const DV_29: usize = 29;
/// Format: Stevens disturbance-vector index `30` (`DV_II_55_0`).
const DV_30: usize = 30;
/// Format: Stevens disturbance-vector index `31` (`DV_II_56_0`).
const DV_31: usize = 31;

/// 28 live bit-planes of one SHA-1 schedule word across 64 blocks (224 B, 16-byte aligned for NEON `ldr q`).
#[repr(align(16))]
#[derive(Clone, Copy)]
struct PlaneWord([u64; PLANES]);

impl PlaneWord {
  /// All-zero bit-plane word.
  const ZERO: Self = Self([0; PLANES]);
}

/// 12 UBC-relevant bit-planes (`p = 16..28`) of one word `W[35..=64]` across 64 blocks (96 B, 16-byte aligned within `BitSliceScratch`).
type TailPlanes = [u64; TAIL_PLANES];

/// 16-byte 128-bit NEON vector for Stages 1–3 (`u8x16`).
#[repr(align(16))]
#[derive(Clone, Copy)]
struct Bytes16([u8; TILE_BYTES]);

impl Bytes16 {
  /// All-zero 16-byte vector.
  const ZERO: Self = Self([0; TILE_BYTES]);
}

/// Reusable 7.5 KiB stack scratch (`3.7 KiB` 17-word rolling ring + `2.8 KiB` UBC tail planes + `1 KiB` tile
/// transpose staging), allocated once per `process_bitsliced` call and reused across every 64-block chunk.
#[repr(align(16))]
pub(super) struct BitSliceScratch {
  ring: [PlaneWord; RING_LEN],
  tail: [TailPlanes; TAIL_WORDS],
  tile: [[Bytes16; GROUP_SIZE]; GROUP_SIZE],
}

impl BitSliceScratch {
  /// Allocates a compact L1D-resident scratch buffer reused across every 64-block chunk.
  #[inline]
  pub(super) const fn new() -> Self {
    Self {
      ring: [PlaneWord::ZERO; RING_LEN],
      tail: [[0; TAIL_PLANES]; TAIL_WORDS],
      tile: [[Bytes16::ZERO; GROUP_SIZE]; GROUP_SIZE],
    }
  }
}

/// Computes the exact 32-DV survival bitmasks across 64 complete 64-byte blocks and returns `(dv, any_triggered)`,
/// where bit `lane` of `dv[bit]` is `1` iff block `lane` satisfies every UBC condition of disturbance vector `bit`,
/// and `any_triggered` is the bitwise OR of all 32 `dv` words.
#[inline]
pub(super) fn check_64(
  blocks: &[[u8; BLOCK_LEN]; BITSLICE_BLOCKS],
  scratch: &mut BitSliceScratch,
) -> ([u64; DV_COUNT], u64) {
  transpose_64(blocks, &mut scratch.ring, &mut scratch.tile);
  expand_rolling_64(&mut scratch.ring, &mut scratch.tail);
  eval_all_32_dvs(&scratch.tail)
}

/// Reconstructs the 32-bit Stevens UBC mask for one triggered block `lane` (`0..64`) from the 32 bit-sliced DV
/// survival masks. Called only for the ~4.74% of blocks whose bit is set in `any_triggered`.
#[inline]
pub(super) fn lane_mask(dv: &[u64; DV_COUNT], lane: u32) -> u32 {
  let mut mask = 0u32;
  let mut bit = 1u32;
  for &lanes in dv {
    if ((lanes >> lane) & 1) != 0 {
      mask |= bit;
    }
    bit = bit.wrapping_shl(1);
  }
  mask
}

/// Swaps `SHIFT`-bit stripes inside every byte of two 16-byte NEON vectors (`shl.16b`/`ushr.16b` + `bif.16b`).
#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline)]
fn swap_u8x16<const SHIFT: u32, const MASK: u8>(a: Bytes16, b: Bytes16) -> (Bytes16, Bytes16) {
  let inv = !MASK;
  let mut lo = [0u8; TILE_BYTES];
  let mut hi = [0u8; TILE_BYTES];
  for (((dl, dh), &va), &vb) in lo.iter_mut().zip(&mut hi).zip(&a.0).zip(&b.0) {
    *dl = (va & MASK) | ((vb << SHIFT) & inv);
    *dh = ((va >> SHIFT) & MASK) | (vb & inv);
  }
  (Bytes16(lo), Bytes16(hi))
}

/// 4-instruction AArch64 XOR-swap (`eor+lsr`, `and #imm`, `eor+lsl`, `eor`) for Stages 4–6 of the 8×8 byte matrix.
#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline)]
fn xor_swap_u64<const SHIFT: u32, const MASK: u64>(mut a: u64, mut b: u64) -> (u64, u64) {
  let t = ((a >> SHIFT) ^ b) & MASK;
  a ^= t << SHIFT;
  b ^= t;
  (a, b)
}

/// Reads the low or high `u64` (`HALF = 0` for bytes `0..8`, `HALF = 8` for bytes `8..16`) of a `Bytes16` row.
#[inline(always)]
fn half_u64<const HALF: usize>(row: &Bytes16) -> u64 {
  row
    .0
    .get(HALF..HALF.saturating_add(U64_BYTES))
    .and_then(|s| <[u8; U64_BYTES]>::try_from(s).ok())
    .map_or(0, u64::from_le_bytes)
}

/// Writes one pair of transposed bit-planes into `even` and `odd` at plane index `plane`.
#[inline(always)]
fn store_plane_pair(even: &mut PlaneWord, odd: &mut PlaneWord, plane: usize, lo: u64, hi: u64) {
  if let Some(slot) = even.0.get_mut(plane) {
    *slot = lo;
  }
  if let Some(slot) = odd.0.get_mut(plane) {
    *slot = hi;
  }
}

/// Transposes an 8×8 byte matrix packed in 8 `u64` words (Stages 4–6 via 4-instruction XOR-swap, zero stack spills,
/// zero `ldrb`), storing the live planes of SHA-1 words `W_EVEN` and `W_ODD` into `ring`.
#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline)]
fn transpose_8x8_bytes_store<const W_EVEN: usize, const W_ODD: usize, const HALF: usize>(
  rows: &[Bytes16; GROUP_SIZE],
  bit_j: usize,
  ring: &mut [PlaneWord; RING_LEN],
) {
  let Ok([even, odd]) = ring.get_disjoint_mut([W_EVEN, W_ODD]) else {
    return;
  };
  // Format: load 8 × `u64` rows for block groups `0..8`.
  let r0 = half_u64::<HALF>(&rows[0]);
  let r1 = half_u64::<HALF>(&rows[1]);
  let r2 = half_u64::<HALF>(&rows[2]);
  let r3 = half_u64::<HALF>(&rows[3]);
  // Format: upper four block groups `4..8`.
  let r4 = half_u64::<HALF>(&rows[4]);
  let r5 = half_u64::<HALF>(&rows[5]);
  let r6 = half_u64::<HALF>(&rows[6]);
  let r7 = half_u64::<HALF>(&rows[7]);

  let (t0, t1) = xor_swap_u64::<SHIFT_8BIT, MASK_8BIT>(r0, r1);
  let (t2, t3) = xor_swap_u64::<SHIFT_8BIT, MASK_8BIT>(r2, r3);
  let (t4, t5) = xor_swap_u64::<SHIFT_8BIT, MASK_8BIT>(r4, r5);
  let (t6, t7) = xor_swap_u64::<SHIFT_8BIT, MASK_8BIT>(r6, r7);

  let (u0, u2) = xor_swap_u64::<SHIFT_16BIT, MASK_16BIT>(t0, t2);
  let (u4, u6) = xor_swap_u64::<SHIFT_16BIT, MASK_16BIT>(t4, t6);
  let (o0, o4) = xor_swap_u64::<SHIFT_32BIT, MASK_32BIT>(u0, u4);
  store_plane_pair(even, odd, P12.saturating_add(bit_j), o0, o4);

  let (u1, u3) = xor_swap_u64::<SHIFT_16BIT, MASK_16BIT>(t1, t3);
  let (u5, u7) = xor_swap_u64::<SHIFT_16BIT, MASK_16BIT>(t5, t7);
  let (o1, o5) = xor_swap_u64::<SHIFT_32BIT, MASK_32BIT>(u1, u5);
  store_plane_pair(even, odd, P4.saturating_add(bit_j), o1, o5);

  if bit_j >= P4 {
    let (o2, o6) = xor_swap_u64::<SHIFT_32BIT, MASK_32BIT>(u2, u6);
    store_plane_pair(even, odd, bit_j.saturating_sub(P4), o2, o6);
  }

  if bit_j < P5 {
    let (o3, o7) = xor_swap_u64::<SHIFT_32BIT, MASK_32BIT>(u3, u7);
    store_plane_pair(even, odd, P20.saturating_add(bit_j), o3, o7);
  }
}

/// Loads one 16-byte contiguous stripe from `block` at compile-time byte offset `OFF`.
#[inline(always)]
fn load_tile16<const OFF: usize>(block: &[u8; BLOCK_LEN]) -> Bytes16 {
  let bytes = block
    .get(OFF..OFF.saturating_add(TILE_BYTES))
    .and_then(|s| <&[u8; TILE_BYTES]>::try_from(s).ok())
    .copied()
    .unwrap_or([0; TILE_BYTES]);
  Bytes16(bytes)
}

/// Runs Stages 1–3 of the 64×64 NEON bit butterfly on 8 blocks' 16-byte tiles, returning 8 `Bytes16` vectors where
/// vector `j` holds bit `j` of every byte across those 8 blocks in ascending lane order `0..8`.
#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline)]
fn bit_transpose_8x16<const OFF: usize>(
  group: &[[u8; BLOCK_LEN]; GROUP_SIZE],
) -> [Bytes16; GROUP_SIZE] {
  // Format: load 8 contiguous 16-byte tiles for group lanes `0..8`.
  let r0 = load_tile16::<OFF>(&group[0]);
  let r1 = load_tile16::<OFF>(&group[1]);
  let r2 = load_tile16::<OFF>(&group[2]);
  let r3 = load_tile16::<OFF>(&group[3]);
  // Format: upper four group lanes `4..8`.
  let r4 = load_tile16::<OFF>(&group[4]);
  let r5 = load_tile16::<OFF>(&group[5]);
  let r6 = load_tile16::<OFF>(&group[6]);
  let r7 = load_tile16::<OFF>(&group[7]);

  let (a0, a1) = swap_u8x16::<SHIFT_1BIT, MASK_1BIT>(r0, r1);
  let (a2, a3) = swap_u8x16::<SHIFT_1BIT, MASK_1BIT>(r2, r3);
  let (a4, a5) = swap_u8x16::<SHIFT_1BIT, MASK_1BIT>(r4, r5);
  let (a6, a7) = swap_u8x16::<SHIFT_1BIT, MASK_1BIT>(r6, r7);

  let (b0, b2) = swap_u8x16::<SHIFT_2BIT, MASK_2BIT>(a0, a2);
  let (b1, b3) = swap_u8x16::<SHIFT_2BIT, MASK_2BIT>(a1, a3);
  let (b4, b6) = swap_u8x16::<SHIFT_2BIT, MASK_2BIT>(a4, a6);
  let (b5, b7) = swap_u8x16::<SHIFT_2BIT, MASK_2BIT>(a5, a7);

  let (c0, c4) = swap_u8x16::<SHIFT_4BIT, MASK_4BIT>(b0, b4);
  let (c1, c5) = swap_u8x16::<SHIFT_4BIT, MASK_4BIT>(b1, b5);
  let (c2, c6) = swap_u8x16::<SHIFT_4BIT, MASK_4BIT>(b2, b6);
  let (c3, c7) = swap_u8x16::<SHIFT_4BIT, MASK_4BIT>(b3, b7);

  [c0, c1, c2, c3, c4, c5, c6, c7]
}

/// Transposes one 16-byte stripe (`W[W0..W0+4]` at byte offset `OFF`) across all 64 blocks into `ring[W0..W0+4]`
/// using pure 128-bit NEON Stages 1–3 (`add.16b`/`ushr.16b` + `bif.16b`) followed by compact zero-spill 4-instruction
/// `u64` XOR-swap Stages 4–6.
#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline)]
fn transpose_tile_16b<
  const W0: usize,
  const W1: usize,
  const W2: usize,
  const W3: usize,
  const OFF: usize,
>(
  groups: &[[[u8; BLOCK_LEN]; GROUP_SIZE]; GROUP_SIZE],
  ring: &mut [PlaneWord; RING_LEN],
  tile: &mut [[Bytes16; GROUP_SIZE]; GROUP_SIZE],
) {
  for (g, group) in groups.iter().enumerate() {
    let bits = bit_transpose_8x16::<OFF>(group);
    for (bit_rows, bit_vec) in tile.iter_mut().zip(bits) {
      if let Some(slot) = bit_rows.get_mut(g) {
        *slot = bit_vec;
      }
    }
  }
  for (bit_j, rows) in tile.iter().enumerate() {
    transpose_8x8_bytes_store::<W0, W1, 0>(rows, bit_j, ring);
    transpose_8x8_bytes_store::<W2, W3, U64_BYTES>(rows, bit_j, ring);
  }
}

/// Transposes 64 complete 64-byte SHA-1 blocks into the 16 input words `ring[0..16]` in linearized bit-plane order.
#[inline(never)]
fn transpose_64(
  blocks: &[[u8; BLOCK_LEN]; BITSLICE_BLOCKS],
  ring: &mut [PlaneWord; RING_LEN],
  tile: &mut [[Bytes16; GROUP_SIZE]; GROUP_SIZE],
) {
  let (groups_slice, _) = blocks.as_chunks::<GROUP_SIZE>();
  let Ok(groups) = <&[[[u8; BLOCK_LEN]; GROUP_SIZE]; GROUP_SIZE]>::try_from(groups_slice) else {
    return;
  };
  // Format: first two 16-byte stripes (`W[0..4]`, `W[4..8]`) at byte offsets `0` and `16`.
  transpose_tile_16b::<R0, R1, R2, R3, 0>(groups, ring, tile);
  transpose_tile_16b::<R4, R5, R6, R7, 16>(groups, ring, tile);
  // Format: upper two 16-byte stripes (`W[8..12]`, `W[12..16]`) at byte offsets `32` and `48`.
  transpose_tile_16b::<R8, R9, R10, R11, 32>(groups, ring, tile);
  transpose_tile_16b::<R12, R13, R14, R15, 48>(groups, ring, tile);
}

/// Returns `true` iff every rolling-ring slot in `remaining` is `< RING_LEN` and pairwise distinct.
const fn ring_indices_valid(mut remaining: &[usize]) -> bool {
  while let Some((&slot, rest)) = remaining.split_first() {
    if slot >= RING_LEN {
      return false;
    }
    let mut scan = rest;
    while let Some((&other, next)) = scan.split_first() {
      if slot == other {
        return false;
      }
      scan = next;
    }
    remaining = rest;
  }
  true
}

/// Computes `dst[i] = a[i] ^ b[i] ^ c[i] ^ d[i]` over equal-length compile-time-known slices (`eor3.16b` + `eor.16b`).
#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline)]
fn xor4_planes(dst: &mut [u64], a: &[u64], b: &[u64], c: &[u64], d: &[u64]) {
  for ((((o, &va), &vb), &vc), &vd) in dst.iter_mut().zip(a).zip(b).zip(c).zip(d) {
    *o = va ^ vb ^ vc ^ vd;
  }
}

/// Expands one SHA-1 schedule word `W[t]` (`16 <= t <= 34`) across 64 blocks over its exact live bit-plane window
/// `LO..HI`, storing into `ring[DST]`.
#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline)]
fn expand_ring_only<
  const DST: usize,
  const A: usize,
  const B: usize,
  const C: usize,
  const D: usize,
  const LO: usize,
  const HI: usize,
>(
  ring: &mut [PlaneWord; RING_LEN],
) {
  const {
    assert!(LO >= 1 && LO <= HI && HI <= PLANES);
    assert!(ring_indices_valid(&[DST, A, B, C, D]));
  }
  let Ok([dst, a, b, c, d]) = ring.get_disjoint_mut([DST, A, B, C, D]) else {
    return;
  };
  let src_lo = LO.saturating_sub(1);
  let src_hi = HI.saturating_sub(1);
  let (Some(dst_s), Some(a_s), Some(b_s), Some(c_s), Some(d_s)) = (
    dst.0.get_mut(LO..HI),
    a.0.get(src_lo..src_hi),
    b.0.get(src_lo..src_hi),
    c.0.get(src_lo..src_hi),
    d.0.get(src_lo..src_hi),
  ) else {
    return;
  };
  xor4_planes(dst_s, a_s, b_s, c_s, d_s);
}

/// Expands one SHA-1 schedule word `W[t]` (`35 <= t <= 61`) across 64 blocks over its live bit-plane window
/// `LO..HI` into `ring[DST]` and copies its UBC-relevant sub-window (`p = max(LO, 16)..HI`) directly into `tail_row`.
#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline)]
fn expand_ring_and_tail<
  const DST: usize,
  const A: usize,
  const B: usize,
  const C: usize,
  const D: usize,
  const LO: usize,
  const HI: usize,
>(
  ring: &mut [PlaneWord; RING_LEN],
  tail_row: &mut TailPlanes,
) {
  const {
    assert!(LO >= 1 && LO <= HI && HI <= PLANES);
    assert!(HI >= TAIL_PLANE_BASE && HI - TAIL_PLANE_BASE <= TAIL_PLANES);
    assert!(ring_indices_valid(&[DST, A, B, C, D]));
  }
  let Ok([dst, a, b, c, d]) = ring.get_disjoint_mut([DST, A, B, C, D]) else {
    return;
  };
  if LO < TAIL_PLANE_BASE {
    let mid = TAIL_PLANE_BASE;
    let src_lo = LO.saturating_sub(1);
    let src_mid = mid.saturating_sub(1);
    if let (Some(dst_lo), Some(a_lo), Some(b_lo), Some(c_lo), Some(d_lo)) = (
      dst.0.get_mut(LO..mid),
      a.0.get(src_lo..src_mid),
      b.0.get(src_lo..src_mid),
      c.0.get(src_lo..src_mid),
      d.0.get(src_lo..src_mid),
    ) {
      xor4_planes(dst_lo, a_lo, b_lo, c_lo, d_lo);
    }
  }
  let hi_start = if LO > TAIL_PLANE_BASE {
    LO
  } else {
    TAIL_PLANE_BASE
  };
  let t_lo = hi_start.saturating_sub(TAIL_PLANE_BASE);
  let t_hi = HI.saturating_sub(TAIL_PLANE_BASE);
  let src_hi_start = hi_start.saturating_sub(1);
  let src_hi = HI.saturating_sub(1);
  if let (Some(dst_hi), Some(tail_hi), Some(a_hi), Some(b_hi), Some(c_hi), Some(d_hi)) = (
    dst.0.get_mut(hi_start..HI),
    tail_row.get_mut(t_lo..t_hi),
    a.0.get(src_hi_start..src_hi),
    b.0.get(src_hi_start..src_hi),
    c.0.get(src_hi_start..src_hi),
    d.0.get(src_hi_start..src_hi),
  ) {
    for (((((dr, dt), &va), &vb), &vc), &vd) in dst_hi
      .iter_mut()
      .zip(tail_hi)
      .zip(a_hi)
      .zip(b_hi)
      .zip(c_hi)
      .zip(d_hi)
    {
      let val = va ^ vb ^ vc ^ vd;
      *dr = val;
      *dt = val;
    }
  }
}

/// Expands one terminal SHA-1 schedule word `W[t]` (`62 <= t <= 64`, never read by later expansion steps) directly
/// into `tail_row` without writing back to `ring`.
#[cfg_attr(not(debug_assertions), inline(always))]
#[cfg_attr(debug_assertions, inline)]
fn expand_tail_only<
  const A: usize,
  const B: usize,
  const C: usize,
  const D: usize,
  const LO: usize,
  const HI: usize,
>(
  ring: &[PlaneWord; RING_LEN],
  tail_row: &mut TailPlanes,
) {
  const {
    assert!(LO >= 1 && LO <= HI && HI <= PLANES);
    assert!(LO >= TAIL_PLANE_BASE && HI - TAIL_PLANE_BASE <= TAIL_PLANES);
    assert!(ring_indices_valid(&[A, B, C, D]));
  }
  let t_lo = LO.saturating_sub(TAIL_PLANE_BASE);
  let t_hi = HI.saturating_sub(TAIL_PLANE_BASE);
  let src_lo = LO.saturating_sub(1);
  let src_hi = HI.saturating_sub(1);
  let (Some(a), Some(b), Some(c), Some(d)) = (ring.get(A), ring.get(B), ring.get(C), ring.get(D))
  else {
    return;
  };
  if let (Some(dst), Some(a_s), Some(b_s), Some(c_s), Some(d_s)) = (
    tail_row.get_mut(t_lo..t_hi),
    a.0.get(src_lo..src_hi),
    b.0.get(src_lo..src_hi),
    c.0.get(src_lo..src_hi),
    d.0.get(src_lo..src_hi),
  ) {
    xor4_planes(dst, a_s, b_s, c_s, d_s);
  }
}

/// Expands `W[16..=64]` across 64 blocks inside the 17-word rolling ring over each step's exact live bit-plane
/// window (`843` vs `1,568` planes), writing `W[35..=64]`'s 12 UBC-relevant bit-planes to `tail`.
#[inline(never)]
fn expand_rolling_64(ring: &mut [PlaneWord; RING_LEN], tail: &mut [TailPlanes; TAIL_WORDS]) {
  expand_ring_only::<R16, R13, R8, R2, R0, P1, P25>(ring);
  expand_ring_only::<R0, R14, R9, R3, R1, P2, P25>(ring);
  expand_ring_only::<R1, R15, R10, R4, R2, P2, P25>(ring);
  expand_ring_only::<R2, R16, R11, R5, R3, P2, P25>(ring);
  expand_ring_only::<R3, R0, R12, R6, R4, P3, P26>(ring);
  expand_ring_only::<R4, R1, R13, R7, R5, P3, P26>(ring);
  expand_ring_only::<R5, R2, R14, R8, R6, P3, P26>(ring);
  expand_ring_only::<R6, R3, R15, R9, R7, P4, P26>(ring);
  expand_ring_only::<R7, R4, R16, R10, R8, P4, P26>(ring);
  expand_ring_only::<R8, R5, R0, R11, R9, P4, P26>(ring);
  expand_ring_only::<R9, R6, R1, R12, R10, P5, P26>(ring);
  expand_ring_only::<R10, R7, R2, R13, R11, P5, P26>(ring);
  expand_ring_only::<R11, R8, R3, R14, R12, P5, P26>(ring);
  expand_ring_only::<R12, R9, R4, R15, R13, P6, P26>(ring);
  expand_ring_only::<R13, R10, R5, R16, R14, P6, P26>(ring);
  expand_ring_only::<R14, R11, R6, R0, R15, P6, P26>(ring);
  expand_ring_only::<R15, R12, R7, R1, R16, P7, P26>(ring);
  expand_ring_only::<R16, R13, R8, R2, R0, P7, P26>(ring);
  expand_ring_only::<R0, R14, R9, R3, R1, P7, P26>(ring);
  expand_ring_and_tail::<R1, R15, R10, R4, R2, P8, P26>(ring, &mut tail[TW35]);
  expand_ring_and_tail::<R2, R16, R11, R5, R3, P8, P27>(ring, &mut tail[TW36]);
  expand_ring_and_tail::<R3, R0, R12, R6, R4, P8, P27>(ring, &mut tail[TW37]);
  expand_ring_and_tail::<R4, R1, R13, R7, R5, P9, P27>(ring, &mut tail[TW38]);
  expand_ring_and_tail::<R5, R2, R14, R8, R6, P9, P27>(ring, &mut tail[TW39]);
  expand_ring_and_tail::<R6, R3, R15, R9, R7, P9, P27>(ring, &mut tail[TW40]);
  expand_ring_and_tail::<R7, R4, R16, R10, R8, P10, P27>(ring, &mut tail[TW41]);
  expand_ring_and_tail::<R8, R5, R0, R11, R9, P10, P27>(ring, &mut tail[TW42]);
  expand_ring_and_tail::<R9, R6, R1, R12, R10, P10, P27>(ring, &mut tail[TW43]);
  expand_ring_and_tail::<R10, R7, R2, R13, R11, P11, P27>(ring, &mut tail[TW44]);
  expand_ring_and_tail::<R11, R8, R3, R14, R12, P11, P27>(ring, &mut tail[TW45]);
  expand_ring_and_tail::<R12, R9, R4, R15, R13, P11, P27>(ring, &mut tail[TW46]);
  expand_ring_and_tail::<R13, R10, R5, R16, R14, P12, P27>(ring, &mut tail[TW47]);
  expand_ring_and_tail::<R14, R11, R6, R0, R15, P12, P27>(ring, &mut tail[TW48]);
  expand_ring_and_tail::<R15, R12, R7, R1, R16, P12, P27>(ring, &mut tail[TW49]);
  expand_ring_and_tail::<R16, R13, R8, R2, R0, P13, P27>(ring, &mut tail[TW50]);
  expand_ring_and_tail::<R0, R14, R9, R3, R1, P13, P27>(ring, &mut tail[TW51]);
  expand_ring_and_tail::<R1, R15, R10, R4, R2, P13, P27>(ring, &mut tail[TW52]);
  expand_ring_and_tail::<R2, R16, R11, R5, R3, P14, P27>(ring, &mut tail[TW53]);
  expand_ring_and_tail::<R3, R0, R12, R6, R4, P14, P27>(ring, &mut tail[TW54]);
  expand_ring_and_tail::<R4, R1, R13, R7, R5, P14, P27>(ring, &mut tail[TW55]);
  expand_ring_and_tail::<R5, R2, R14, R8, R6, P15, P27>(ring, &mut tail[TW56]);
  expand_ring_and_tail::<R6, R3, R15, R9, R7, P15, P26>(ring, &mut tail[TW57]);
  expand_ring_and_tail::<R7, R4, R16, R10, R8, P15, P26>(ring, &mut tail[TW58]);
  expand_ring_and_tail::<R8, R5, R0, R11, R9, P16, P27>(ring, &mut tail[TW59]);
  expand_ring_and_tail::<R9, R6, R1, R12, R10, P16, P27>(ring, &mut tail[TW60]);
  expand_ring_and_tail::<R10, R7, R2, R13, R11, P16, P27>(ring, &mut tail[TW61]);
  expand_tail_only::<R8, R3, R14, R12, P17, P28>(ring, &mut tail[TW62]);
  expand_tail_only::<R9, R4, R15, R13, P17, P28>(ring, &mut tail[TW63]);
  expand_tail_only::<R10, R5, R16, R14, P17, P28>(ring, &mut tail[TW64]);
}

/// Evaluates all 32 Marc Stevens disturbance vectors simultaneously across 64 blocks from `tail`, returning the 32
/// exact survival bitmasks and their union `any_triggered`.
#[inline]
fn eval_all_32_dvs(tail: &[TailPlanes; TAIL_WORDS]) -> ([u64; DV_COUNT], u64) {
  let mut dv = [0u64; DV_COUNT];
  let any_b0 = eval_b0_dvs(tail, &mut dv);
  let any_b2 = eval_b2_dvs(tail, &mut dv);
  (dv, any_b0 | any_b2)
}

/// Evaluates all 22 `b = 0` Stevens disturbance vectors (102 equations) across 64 blocks with zero Stage 2 refinement.
#[inline(never)]
fn eval_b0_dvs(tail: &[TailPlanes; TAIL_WORDS], dv: &mut [u64; DV_COUNT]) -> u64 {
  let mut d00: u64;
  let mut d01: u64;
  let mut d02: u64;
  let mut d03: u64;
  let mut d05: u64;
  let mut d07: u64;
  let mut d09: u64;
  let mut d11: u64;
  let mut d13: u64;
  let mut d15: u64;
  let mut d16: u64;
  let mut d17: u64;
  let mut d19: u64;
  let mut d20: u64;
  let mut d21: u64;
  let mut d23: u64;
  let mut d25: u64;
  let mut d27: u64;
  let mut d28: u64;
  let mut d29: u64;
  let mut d30: u64;
  let mut d31: u64;
  d11 = tail[TW36][TP_B4] ^ tail[TW37][TP_B4];
  {
    let diff = tail[TW36][TP_B4] ^ tail[TW38][TP_B4];
    d27 = diff;
    d29 = diff;
  }
  d13 = tail[TW37][TP_B4] ^ tail[TW38][TP_B4];
  {
    let diff = tail[TW35][TP_B3] ^ tail[TW39][TP_B28];
    d13 &= !diff;
    d19 = !diff;
  }
  {
    let diff = tail[TW35][TP_B4] ^ tail[TW39][TP_B29];
    d02 = !diff;
    d07 = !diff;
    d19 &= !diff;
  }
  {
    let diff = tail[TW37][TP_B4] ^ tail[TW39][TP_B4];
    d00 = diff;
    d28 = diff;
    d30 = diff;
  }
  d15 = tail[TW38][TP_B4] ^ tail[TW39][TP_B4];
  d20 = tail[TW35][TP_B30] ^ tail[TW40][TP_B28];
  d20 &= !(tail[TW36][TP_B3] ^ tail[TW40][TP_B28]);
  {
    let diff = tail[TW36][TP_B4] ^ tail[TW40][TP_B29];
    d03 = !diff;
    d09 = !diff;
    d16 = !diff;
    d20 &= !diff;
  }
  {
    let diff = tail[TW37][TP_B4] ^ tail[TW40][TP_B29];
    d00 &= !diff;
    d05 = !diff;
    d17 = !diff;
    d28 &= !diff;
    d30 &= !diff;
  }
  {
    let diff = tail[TW38][TP_B4] ^ tail[TW40][TP_B4];
    d01 = diff;
    d29 &= diff;
    d31 = diff;
  }
  d21 = tail[TW36][TP_B30] ^ tail[TW41][TP_B28];
  d21 &= !(tail[TW37][TP_B3] ^ tail[TW41][TP_B28]);
  {
    let diff = tail[TW37][TP_B4] ^ tail[TW41][TP_B29];
    d11 &= !diff;
    d21 &= !diff;
  }
  {
    let diff = tail[TW38][TP_B4] ^ tail[TW41][TP_B29];
    d01 &= !diff;
    d07 &= !diff;
    d19 &= !diff;
    d29 &= !diff;
    d31 &= !diff;
  }
  {
    let diff = tail[TW39][TP_B4] ^ tail[TW41][TP_B4];
    d00 &= diff;
    d02 &= diff;
    d30 &= diff;
  }
  {
    let diff = tail[TW40][TP_B29] ^ tail[TW41][TP_B29];
    d01 &= !diff;
    d05 &= !diff;
    d07 &= !diff;
    d17 &= !diff;
    d19 &= !diff;
    d31 &= !diff;
  }
  d23 = tail[TW37][TP_B30] ^ tail[TW42][TP_B28];
  d23 &= !(tail[TW38][TP_B3] ^ tail[TW42][TP_B28]);
  {
    let diff = tail[TW38][TP_B4] ^ tail[TW42][TP_B29];
    d13 &= !diff;
    d23 &= !diff;
  }
  {
    let diff = tail[TW39][TP_B4] ^ tail[TW42][TP_B29];
    d00 &= !diff;
    d02 &= !diff;
    d09 &= !diff;
    d20 &= !diff;
    d30 &= !diff;
  }
  {
    let diff = tail[TW40][TP_B4] ^ tail[TW42][TP_B4];
    d01 &= diff;
    d03 &= diff;
    d31 &= diff;
  }
  {
    let diff = tail[TW41][TP_B29] ^ tail[TW42][TP_B29];
    d02 &= !diff;
    d07 &= !diff;
    d09 &= !diff;
    d19 &= !diff;
    d20 &= !diff;
  }
  d25 = tail[TW38][TP_B30] ^ tail[TW43][TP_B28];
  d25 &= !(tail[TW39][TP_B3] ^ tail[TW43][TP_B28]);
  {
    let diff = tail[TW39][TP_B4] ^ tail[TW43][TP_B29];
    d15 &= !diff;
    d25 &= !diff;
  }
  {
    let diff = tail[TW40][TP_B4] ^ tail[TW43][TP_B29];
    d01 &= !diff;
    d03 &= !diff;
    d11 &= !diff;
    d21 &= !diff;
    d31 &= !diff;
  }
  {
    let diff = tail[TW42][TP_B29] ^ tail[TW43][TP_B29];
    d03 &= !diff;
    d09 &= !diff;
    d11 &= !diff;
    d20 &= !diff;
    d21 &= !diff;
  }
  d27 &= tail[TW39][TP_B30] ^ tail[TW44][TP_B28];
  d27 &= !(tail[TW40][TP_B3] ^ tail[TW44][TP_B28]);
  d27 &= !(tail[TW40][TP_B4] ^ tail[TW44][TP_B29]);
  {
    let diff = tail[TW41][TP_B4] ^ tail[TW44][TP_B29];
    d00 &= !diff;
    d02 &= !diff;
    d05 &= !diff;
    d13 &= !diff;
    d16 &= !diff;
    d23 &= !diff;
  }
  {
    let diff = tail[TW43][TP_B29] ^ tail[TW44][TP_B29];
    d05 &= !diff;
    d11 &= !diff;
    d13 &= !diff;
    d16 &= !diff;
    d21 &= !diff;
    d23 &= !diff;
  }
  d28 &= !(tail[TW41][TP_B3] ^ tail[TW45][TP_B28]);
  d28 &= !(tail[TW41][TP_B4] ^ tail[TW45][TP_B29]);
  {
    let diff = tail[TW42][TP_B4] ^ tail[TW45][TP_B29];
    d01 &= !diff;
    d03 &= !diff;
    d07 &= !diff;
    d15 &= !diff;
    d17 &= !diff;
    d25 &= !diff;
  }
  {
    let diff = tail[TW44][TP_B29] ^ tail[TW45][TP_B29];
    d07 &= !diff;
    d13 &= !diff;
    d15 &= !diff;
    d16 &= !diff;
    d17 &= !diff;
    d23 &= !diff;
    d25 &= !diff;
  }
  d29 &= !(tail[TW42][TP_B3] ^ tail[TW46][TP_B28]);
  d29 &= !(tail[TW42][TP_B4] ^ tail[TW46][TP_B29]);
  {
    let diff = tail[TW43][TP_B4] ^ tail[TW46][TP_B29];
    d00 &= !diff;
    d02 &= !diff;
    d05 &= !diff;
    d09 &= !diff;
    d19 &= !diff;
    d27 &= !diff;
  }
  {
    let diff = tail[TW44][TP_B29] ^ tail[TW46][TP_B29];
    d00 &= diff;
    d02 &= diff;
    d05 &= diff;
  }
  {
    let diff = tail[TW45][TP_B29] ^ tail[TW46][TP_B29];
    d09 &= !diff;
    d15 &= !diff;
    d17 &= !diff;
    d19 &= !diff;
    d25 &= !diff;
    d27 &= !diff;
  }
  d30 &= !(tail[TW43][TP_B3] ^ tail[TW47][TP_B28]);
  d30 &= !(tail[TW43][TP_B4] ^ tail[TW47][TP_B29]);
  {
    let diff = tail[TW44][TP_B4] ^ tail[TW47][TP_B29];
    d01 &= !diff;
    d03 &= !diff;
    d07 &= !diff;
    d11 &= !diff;
    d20 &= !diff;
    d28 &= !diff;
  }
  {
    let diff = tail[TW45][TP_B29] ^ tail[TW47][TP_B29];
    d01 &= diff;
    d03 &= diff;
    d07 &= diff;
  }
  {
    let diff = tail[TW46][TP_B29] ^ tail[TW47][TP_B29];
    d00 &= !diff;
    d11 &= !diff;
    d19 &= !diff;
    d20 &= !diff;
    d27 &= !diff;
    d28 &= !diff;
  }
  d31 &= !(tail[TW44][TP_B3] ^ tail[TW48][TP_B28]);
  d31 &= !(tail[TW44][TP_B4] ^ tail[TW48][TP_B29]);
  {
    let diff = tail[TW45][TP_B4] ^ tail[TW48][TP_B29];
    d02 &= !diff;
    d05 &= !diff;
    d09 &= !diff;
    d13 &= !diff;
    d21 &= !diff;
    d29 &= !diff;
  }
  {
    let diff = tail[TW46][TP_B29] ^ tail[TW48][TP_B29];
    d02 &= diff;
    d05 &= diff;
    d09 &= diff;
  }
  {
    let diff = tail[TW47][TP_B29] ^ tail[TW48][TP_B29];
    d01 &= !diff;
    d13 &= !diff;
    d20 &= !diff;
    d21 &= !diff;
    d28 &= !diff;
    d29 &= !diff;
  }
  {
    let diff = tail[TW46][TP_B4] ^ tail[TW49][TP_B29];
    d03 &= !diff;
    d07 &= !diff;
    d11 &= !diff;
    d15 &= !diff;
    d23 &= !diff;
    d30 &= !diff;
  }
  {
    let diff = tail[TW47][TP_B29] ^ tail[TW49][TP_B29];
    d03 &= diff;
    d07 &= diff;
    d11 &= diff;
  }
  {
    let diff = tail[TW48][TP_B29] ^ tail[TW49][TP_B29];
    d02 &= !diff;
    d15 &= !diff;
    d21 &= !diff;
    d23 &= !diff;
    d29 &= !diff;
    d30 &= !diff;
  }
  {
    let diff = tail[TW47][TP_B4] ^ tail[TW50][TP_B29];
    d05 &= !diff;
    d09 &= !diff;
    d13 &= !diff;
    d16 &= !diff;
    d25 &= !diff;
    d31 &= !diff;
  }
  {
    let diff = tail[TW48][TP_B29] ^ tail[TW50][TP_B29];
    d05 &= diff;
    d09 &= diff;
    d13 &= diff;
  }
  {
    let diff = tail[TW49][TP_B29] ^ tail[TW50][TP_B29];
    d03 &= !diff;
    d16 &= !diff;
    d23 &= !diff;
    d25 &= !diff;
    d30 &= !diff;
    d31 &= !diff;
  }
  {
    let diff = tail[TW48][TP_B4] ^ tail[TW51][TP_B29];
    d07 &= !diff;
    d11 &= !diff;
    d15 &= !diff;
    d17 &= !diff;
    d27 &= !diff;
  }
  {
    let diff = tail[TW49][TP_B29] ^ tail[TW51][TP_B29];
    d07 &= diff;
    d11 &= diff;
    d15 &= diff;
  }
  {
    let diff = tail[TW50][TP_B29] ^ tail[TW51][TP_B29];
    d05 &= !diff;
    d17 &= !diff;
    d25 &= !diff;
    d27 &= !diff;
    d31 &= !diff;
  }
  {
    let diff = tail[TW49][TP_B4] ^ tail[TW52][TP_B29];
    d09 &= !diff;
    d13 &= !diff;
    d16 &= !diff;
    d19 &= !diff;
    d28 &= !diff;
  }
  {
    let diff = tail[TW50][TP_B29] ^ tail[TW52][TP_B29];
    d09 &= diff;
    d13 &= diff;
    d16 &= diff;
  }
  {
    let diff = tail[TW51][TP_B29] ^ tail[TW52][TP_B29];
    d07 &= !diff;
    d19 &= !diff;
    d27 &= !diff;
    d28 &= !diff;
  }
  {
    let diff = tail[TW50][TP_B4] ^ tail[TW53][TP_B29];
    d11 &= !diff;
    d15 &= !diff;
    d17 &= !diff;
    d20 &= !diff;
    d29 &= !diff;
  }
  {
    let diff = tail[TW52][TP_B29] ^ tail[TW53][TP_B29];
    d09 &= !diff;
    d16 &= !diff;
    d20 &= !diff;
    d28 &= !diff;
    d29 &= !diff;
  }
  {
    let diff = tail[TW51][TP_B4] ^ tail[TW54][TP_B29];
    d13 &= !diff;
    d19 &= !diff;
    d21 &= !diff;
    d30 &= !diff;
  }
  {
    let diff = tail[TW51][TP_B29] ^ tail[TW54][TP_B29];
    d11 &= diff;
    d17 &= diff;
    d19 &= diff;
  }
  {
    let diff = tail[TW53][TP_B29] ^ tail[TW54][TP_B29];
    d11 &= !diff;
    d17 &= !diff;
    d21 &= !diff;
    d29 &= !diff;
    d30 &= !diff;
  }
  {
    let diff = tail[TW48][TP_B29] ^ tail[TW55][TP_B29];
    d13 &= diff;
    d15 &= diff;
  }
  {
    let diff = tail[TW52][TP_B4] ^ tail[TW55][TP_B29];
    d15 &= !diff;
    d20 &= !diff;
    d23 &= !diff;
    d31 &= !diff;
  }
  {
    let diff = tail[TW54][TP_B29] ^ tail[TW55][TP_B29];
    d13 &= !diff;
    d19 &= !diff;
    d23 &= !diff;
    d30 &= !diff;
    d31 &= !diff;
  }
  {
    let diff = tail[TW53][TP_B4] ^ tail[TW56][TP_B29];
    d21 &= !diff;
    d25 &= !diff;
  }
  {
    let diff = tail[TW53][TP_B29] ^ tail[TW56][TP_B29];
    d15 &= diff;
    d20 &= diff;
    d21 &= diff;
  }
  {
    let diff = tail[TW55][TP_B29] ^ tail[TW56][TP_B29];
    d15 &= !diff;
    d20 &= !diff;
    d25 &= !diff;
    d31 &= !diff;
  }
  {
    let diff = tail[TW54][TP_B4] ^ tail[TW57][TP_B29];
    d23 &= !diff;
    d27 &= !diff;
  }
  {
    let diff = tail[TW56][TP_B29] ^ tail[TW57][TP_B29];
    d21 &= !diff;
    d27 &= !diff;
  }
  {
    let diff = tail[TW55][TP_B4] ^ tail[TW58][TP_B29];
    d25 &= !diff;
    d28 &= !diff;
  }
  d23 &= tail[TW55][TP_B29] ^ tail[TW58][TP_B29];
  {
    let diff = tail[TW57][TP_B29] ^ tail[TW58][TP_B29];
    d23 &= !diff;
    d28 &= !diff;
  }
  {
    let diff = tail[TW56][TP_B4] ^ tail[TW59][TP_B29];
    d27 &= !diff;
    d29 &= !diff;
  }
  {
    let diff = tail[TW56][TP_B29] ^ tail[TW59][TP_B29];
    d25 &= diff;
    d27 &= diff;
  }
  d30 &= !(tail[TW57][TP_B4] ^ tail[TW59][TP_B29]);
  {
    let diff = tail[TW58][TP_B29] ^ tail[TW59][TP_B29];
    d25 &= !diff;
    d29 &= !diff;
  }
  d27 &= !(tail[TW59][TP_B29] ^ tail[TW60][TP_B29]);
  d28 &= !(tail[TW57][TP_B4] ^ tail[TW61][TP_B29]);
  d28 &= tail[TW58][TP_B29] ^ tail[TW61][TP_B29];
  {
    let diff = tail[TW60][TP_B0] ^ tail[TW61][TP_B5];
    d02 &= diff;
    d16 &= diff;
  }
  d29 &= !(tail[TW58][TP_B4] ^ tail[TW62][TP_B29]);
  {
    let diff = tail[TW61][TP_B0] ^ tail[TW62][TP_B5];
    d03 &= diff;
    d17 &= diff;
  }
  d00 &= tail[TW61][TP_B1] ^ tail[TW62][TP_B6];
  d00 &= tail[TW58][TP_B0] ^ tail[TW63][TP_B30];
  d30 &= !(tail[TW59][TP_B4] ^ tail[TW63][TP_B29]);
  d00 &= !(tail[TW59][TP_B5] ^ tail[TW63][TP_B30]);
  {
    let diff = tail[TW62][TP_B0] ^ tail[TW63][TP_B5];
    d05 &= diff;
    d19 &= diff;
  }
  d01 &= tail[TW62][TP_B1] ^ tail[TW63][TP_B6];
  d01 &= tail[TW59][TP_B0] ^ tail[TW64][TP_B30];
  d31 &= !(tail[TW60][TP_B4] ^ tail[TW64][TP_B29]);
  d01 &= !(tail[TW60][TP_B5] ^ tail[TW64][TP_B30]);
  {
    let diff = tail[TW63][TP_B0] ^ tail[TW64][TP_B5];
    d07 &= diff;
    d20 &= diff;
  }
  {
    let diff = tail[TW63][TP_B1] ^ tail[TW64][TP_B6];
    d02 &= diff;
    d16 &= diff;
  }
  dv[DV_00] = d00;
  dv[DV_01] = d01;
  dv[DV_02] = d02;
  dv[DV_03] = d03;
  dv[DV_05] = d05;
  dv[DV_07] = d07;
  dv[DV_09] = d09;
  dv[DV_11] = d11;
  dv[DV_13] = d13;
  dv[DV_15] = d15;
  dv[DV_16] = d16;
  dv[DV_17] = d17;
  dv[DV_19] = d19;
  dv[DV_20] = d20;
  dv[DV_21] = d21;
  dv[DV_23] = d23;
  dv[DV_25] = d25;
  dv[DV_27] = d27;
  dv[DV_28] = d28;
  dv[DV_29] = d29;
  dv[DV_30] = d30;
  dv[DV_31] = d31;
  d00
    | d01
    | d02
    | d03
    | d05
    | d07
    | d09
    | d11
    | d13
    | d15
    | d16
    | d17
    | d19
    | d20
    | d21
    | d23
    | d25
    | d27
    | d28
    | d29
    | d30
    | d31
}

/// Evaluates all 10 `b = 2` Stevens disturbance vectors (54 equations) across 64 blocks with zero Stage 2 refinement.
#[inline(never)]
fn eval_b2_dvs(tail: &[TailPlanes; TAIL_WORDS], dv: &mut [u64; DV_COUNT]) -> u64 {
  let mut d04: u64;
  let mut d06: u64;
  let mut d08: u64;
  let mut d10: u64;
  let mut d12: u64;
  let mut d14: u64;
  let mut d18: u64;
  let mut d22: u64;
  let mut d24: u64;
  let mut d26: u64;
  {
    let diff = tail[TW35][TP_B1] ^ tail[TW36][TP_B6];
    d04 = diff;
    d10 = diff;
  }
  {
    let diff = tail[TW36][TP_B1] ^ tail[TW37][TP_B6];
    d06 = diff;
    d12 = diff;
    d18 = diff;
  }
  d14 = !(tail[TW37][TP_B1] ^ tail[TW37][TP_B6]);
  {
    let diff = tail[TW37][TP_B1] ^ tail[TW38][TP_B6];
    d08 = diff;
    d14 &= diff;
  }
  d14 &= !(tail[TW35][TP_B5] ^ tail[TW39][TP_B30]);
  d10 &= tail[TW38][TP_B1] ^ tail[TW40][TP_B1];
  {
    let diff = tail[TW39][TP_B1] ^ tail[TW40][TP_B6];
    d04 &= diff;
    d12 &= diff;
    d22 = diff;
  }
  d10 &= !(tail[TW39][TP_B6] ^ tail[TW40][TP_B1]);
  d22 &= tail[TW36][TP_B0] ^ tail[TW41][TP_B30];
  d22 &= !(tail[TW37][TP_B5] ^ tail[TW41][TP_B30]);
  {
    let diff = tail[TW40][TP_B1] ^ tail[TW41][TP_B6];
    d06 &= diff;
    d14 &= diff;
    d24 = diff;
  }
  {
    let diff = tail[TW40][TP_B6] ^ tail[TW41][TP_B1];
    d12 &= !diff;
    d22 &= !diff;
  }
  d24 &= tail[TW37][TP_B0] ^ tail[TW42][TP_B30];
  d24 &= !(tail[TW38][TP_B5] ^ tail[TW42][TP_B30]);
  d04 &= !(tail[TW40][TP_B6] ^ tail[TW42][TP_B6]);
  {
    let diff = tail[TW41][TP_B1] ^ tail[TW42][TP_B6];
    d08 &= diff;
    d18 &= diff;
    d26 = diff;
  }
  {
    let diff = tail[TW41][TP_B6] ^ tail[TW42][TP_B1];
    d14 &= !diff;
    d24 &= !diff;
  }
  d26 &= tail[TW38][TP_B0] ^ tail[TW43][TP_B30];
  d26 &= !(tail[TW39][TP_B5] ^ tail[TW43][TP_B30]);
  d06 &= !(tail[TW41][TP_B6] ^ tail[TW43][TP_B6]);
  {
    let diff = tail[TW42][TP_B6] ^ tail[TW43][TP_B1];
    d18 &= !diff;
    d26 &= !diff;
  }
  {
    let diff = tail[TW42][TP_B6] ^ tail[TW44][TP_B6];
    d04 &= !diff;
    d08 &= !diff;
  }
  {
    let diff = tail[TW43][TP_B6] ^ tail[TW45][TP_B6];
    d06 &= !diff;
    d10 &= !diff;
  }
  {
    let diff = tail[TW44][TP_B1] ^ tail[TW45][TP_B6];
    d14 &= diff;
    d22 &= diff;
  }
  {
    let diff = tail[TW44][TP_B6] ^ tail[TW46][TP_B6];
    d04 &= !diff;
    d08 &= !diff;
    d12 &= !diff;
  }
  d22 &= !(tail[TW45][TP_B6] ^ tail[TW46][TP_B1]);
  d24 &= tail[TW45][TP_B1] ^ tail[TW47][TP_B1];
  {
    let diff = tail[TW45][TP_B6] ^ tail[TW47][TP_B6];
    d06 &= !diff;
    d10 &= !diff;
    d14 &= !diff;
  }
  {
    let diff = tail[TW46][TP_B6] ^ tail[TW47][TP_B1];
    d04 &= !diff;
    d24 &= !diff;
  }
  d26 &= tail[TW46][TP_B1] ^ tail[TW48][TP_B1];
  {
    let diff = tail[TW46][TP_B6] ^ tail[TW48][TP_B6];
    d08 &= !diff;
    d12 &= !diff;
  }
  {
    let diff = tail[TW47][TP_B6] ^ tail[TW48][TP_B1];
    d06 &= !diff;
    d26 &= !diff;
  }
  {
    let diff = tail[TW47][TP_B6] ^ tail[TW49][TP_B6];
    d10 &= !diff;
    d14 &= !diff;
  }
  d08 &= !(tail[TW48][TP_B6] ^ tail[TW49][TP_B1]);
  d10 &= tail[TW42][TP_B1] ^ tail[TW50][TP_B1];
  {
    let diff = tail[TW48][TP_B6] ^ tail[TW50][TP_B6];
    d12 &= !diff;
    d18 &= !diff;
  }
  d10 &= !(tail[TW49][TP_B6] ^ tail[TW50][TP_B1]);
  d12 &= tail[TW43][TP_B1] ^ tail[TW51][TP_B1];
  d18 &= tail[TW47][TP_B1] ^ tail[TW51][TP_B1];
  d14 &= !(tail[TW49][TP_B6] ^ tail[TW51][TP_B6]);
  {
    let diff = tail[TW50][TP_B6] ^ tail[TW51][TP_B1];
    d12 &= !diff;
    d18 &= !diff;
  }
  d14 &= !(tail[TW51][TP_B6] ^ tail[TW52][TP_B1]);
  d22 &= !(tail[TW51][TP_B6] ^ tail[TW53][TP_B6]);
  d22 &= tail[TW50][TP_B1] ^ tail[TW54][TP_B1];
  d24 &= !(tail[TW52][TP_B6] ^ tail[TW54][TP_B6]);
  d22 &= !(tail[TW53][TP_B6] ^ tail[TW54][TP_B1]);
  d24 &= tail[TW51][TP_B1] ^ tail[TW55][TP_B1];
  d26 &= !(tail[TW53][TP_B6] ^ tail[TW55][TP_B6]);
  d24 &= !(tail[TW54][TP_B6] ^ tail[TW55][TP_B1]);
  d26 &= tail[TW52][TP_B1] ^ tail[TW56][TP_B1];
  d26 &= !(tail[TW55][TP_B6] ^ tail[TW56][TP_B1]);
  {
    let diff = tail[TW61][TP_B2] ^ tail[TW62][TP_B7];
    d04 &= diff;
    d18 &= diff;
  }
  d06 &= tail[TW62][TP_B2] ^ tail[TW63][TP_B7];
  d08 &= tail[TW63][TP_B2] ^ tail[TW64][TP_B7];
  dv[DV_04] = d04;
  dv[DV_06] = d06;
  dv[DV_08] = d08;
  dv[DV_10] = d10;
  dv[DV_12] = d12;
  dv[DV_14] = d14;
  dv[DV_18] = d18;
  dv[DV_22] = d22;
  dv[DV_24] = d24;
  dv[DV_26] = d26;
  d04 | d06 | d08 | d10 | d12 | d14 | d18 | d22 | d24 | d26
}
