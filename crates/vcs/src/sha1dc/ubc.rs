//! Marc Stevens unavoidable bit-condition (UBC) filter for SHA-1 collision detection (§4.17.2, §4.17.3; A-949).
//!
//! Translates the 156 bit-relation equations from `cr-marcstevens/sha1collisiondetection` (`lib/ubc_check.c`,
//! generated from `tools/data/3565`) into a zero-`unsafe`, zero-bounds-check, zero-spill two-stage SIMD filter:
//! 1. **Four-lane 128-bit NEON/SSE schedule expansion to `W[56]` (`expand_57_x4`)**: processes four 64-byte blocks
//!    per 128-bit vector register (`Quad([u32; 4])`, aligned 16 bytes) so the entire 16-word SHA-1 sliding window
//!    fits in 16 vector registers (zero spill/reload of `W[0..35]`) and only the 22 tail words `W[35..57]` (352 B)
//!    are written to a reusable caller-owned [`OctetScratch`]. Expanding to `W[56]` (41 steps instead of 49) defers
//!    `W[57..65]` to the rare Stage 2 path.
//! 2. **Sliding-window zero-spill 4-lane SIMD Stage 1 (`stage1_b0_x4`, `stage1_b2_x4`)**: evaluates the 43
//!    high-leverage `b = 0` equations (shifts 29 & 4) and all 44 `b = 2` equations over `W[35..57]` (shifts 6 & 1,
//!    collapsed to 29 mask updates) in strict sliding-window index order (`W[35..=56]`) so peak live register
//!    pressure stays well under 16 NEON registers — eliminating the 77 + 65 vector stack spills measured on 8-lane
//!    256-bit `OctetVec` on AArch64 (`16` regs vs `32` regs). Prunes ~87.8% of uniform random blocks to zero mask.
//! 3. **Deferred scalar Stage 2 (`refine_lane_x4`, `refine_tail57`)**: runs only on individual surviving lanes
//!    (~12.2% of blocks), checking the 40 residual `W[35..57]` equations first and expanding `W[57..65]` purely from
//!    `W[41..57]` only when a surviving DV bit depends on `W[57..65]`.
//! 4. **Single-block fast path (`check_one`)**: uses `W[t] = (W[t-6] ^ W[t-16] ^ W[t-28] ^ W[t-32]).rotate_left(2)`
//!    for 4-wide NEON expansion of `W[32..56]`, then the same sliding-window Stage 1 and deferred Stage 2.
//!
//! Because every UBC equation clears bits with bitwise AND, partitioning equations between Stage 1 and Stage 2 and
//! deferring `W[57..65]` produces the bit-for-bit identical 32-bit `ubc_mask` on every possible 64-byte block.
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

use super::{BLOCK_LEN, OCTET_BLOCKS};

/// Shape: four-block native 128-bit NEON/SSE SIMD width (`u32x4`), sized so the 16-word SHA-1 sliding window and
/// sliding-window Stage 1 filters stay 100% in vector registers with zero stack spills.
const QUAD_BLOCKS: usize = 4;

/// Four-lane SOA word vector (one 128-bit NEON/SSE register per schedule word).
#[repr(align(16))]
#[derive(Clone, Copy)]
struct Quad([u32; QUAD_BLOCKS]);

impl Quad {
  /// All-zero four-lane vector.
  const ZERO: Self = Self([0; QUAD_BLOCKS]);

  /// Lane-wise XOR (`eor.16b`).
  #[inline(always)]
  fn xor(self, rhs: Self) -> Self {
    Self([
      self.0[0] ^ rhs.0[0],
      self.0[1] ^ rhs.0[1],
      self.0[2] ^ rhs.0[2],
      self.0[3] ^ rhs.0[3],
    ])
  }

  /// Lane-wise OR (`orr.16b`).
  #[inline(always)]
  fn or(self, rhs: Self) -> Self {
    Self([
      self.0[0] | rhs.0[0],
      self.0[1] | rhs.0[1],
      self.0[2] | rhs.0[2],
      self.0[3] | rhs.0[3],
    ])
  }

  /// Lane-wise AND (`and.16b`).
  #[inline(always)]
  fn and(self, rhs: Self) -> Self {
    Self([
      self.0[0] & rhs.0[0],
      self.0[1] & rhs.0[1],
      self.0[2] & rhs.0[2],
      self.0[3] & rhs.0[3],
    ])
  }

  /// Lane-wise bitwise NOT (`not.16b`).
  #[inline(always)]
  fn not(self) -> Self {
    Self([!self.0[0], !self.0[1], !self.0[2], !self.0[3]])
  }

  /// Lane-wise left shift by compile-time `SH` (`shl.4s`).
  #[inline(always)]
  fn shl<const SH: u32>(self) -> Self {
    Self([
      self.0[0] << SH,
      self.0[1] << SH,
      self.0[2] << SH,
      self.0[3] << SH,
    ])
  }

  /// Lane-wise 4-way XOR + rotate-left-1 (`eor3.16b` + `eor.16b` + `add.4s` + `usra.4s`).
  #[inline(always)]
  fn sha1_step(a: Self, b: Self, c: Self, d: Self) -> Self {
    Self([
      (a.0[0] ^ b.0[0] ^ c.0[0] ^ d.0[0]).rotate_left(1),
      (a.0[1] ^ b.0[1] ^ c.0[1] ^ d.0[1]).rotate_left(1),
      (a.0[2] ^ b.0[2] ^ c.0[2] ^ d.0[2]).rotate_left(1),
      (a.0[3] ^ b.0[3] ^ c.0[3] ^ d.0[3]).rotate_left(1),
    ])
  }

  /// Rejects `bits` in every lane whose sign bit of `diff` is 1 (`cmlt.4s #0` + `and.16b` + `orr.16b`).
  #[inline(always)]
  fn rej_sign(&mut self, diff: Self, bits: u32) {
    self.0[0] |= (diff.0[0].cast_signed() >> SIGN_FANOUT_SHIFT).cast_unsigned() & bits;
    self.0[1] |= (diff.0[1].cast_signed() >> SIGN_FANOUT_SHIFT).cast_unsigned() & bits;
    self.0[2] |= (diff.0[2].cast_signed() >> SIGN_FANOUT_SHIFT).cast_unsigned() & bits;
    self.0[3] |= (diff.0[3].cast_signed() >> SIGN_FANOUT_SHIFT).cast_unsigned() & bits;
  }

  /// Rejects `bits` in every lane where sign bit of `left ^ right` is 1 (`eq` failure).
  #[inline(always)]
  fn rej_eq(&mut self, left: Self, right: Self, bits: u32) {
    self.rej_sign(left.xor(right), bits);
  }

  /// Rejects `bits` in every lane where sign bit of `left ^ right` is 0 (`ne` failure -> `cmge.4s #0`).
  #[inline(always)]
  fn rej_ne(&mut self, left: Self, right: Self, bits: u32) {
    self.rej_sign(left.xor(right).not(), bits);
  }
}

/// Reusable 912-byte stack scratch holding `W[0..57]` across four blocks, reused across every quad in
/// `process_octets` so LLVM auto-vectorizes the 41-step expansion loop into 128-bit NEON `eor3.16b` + `usra.4s`.
#[repr(align(16))]
pub(super) struct OctetScratch {
  w: [Quad; EXPAND57_WORDS],
}

impl OctetScratch {
  /// Allocates a compact 912-byte scratch buffer reused across every batch in a `process_octets` call.
  #[inline]
  pub(super) const fn new() -> Self {
    Self {
      w: [Quad::ZERO; EXPAND57_WORDS],
    }
  }
}

/// Eight-lane result mask array covering one [`OCTET_BLOCKS`] batch.
type Octet = [u32; OCTET_BLOCKS];

/// Format: first SHA-1 schedule word read by any Stevens UBC equation (`W[35]`).
const FIRST_UBC_WORD: usize = 35;

/// Format: tail index of SHA-1 schedule word `W[35]` relative to `FIRST_UBC_WORD` (`35 - 35 = 0`).
const W35: usize = 35 - FIRST_UBC_WORD;
/// Format: tail index of SHA-1 schedule word `W[36]` relative to `FIRST_UBC_WORD` (`36 - 35 = 1`).
const W36: usize = 36 - FIRST_UBC_WORD;
/// Format: tail index of SHA-1 schedule word `W[37]` relative to `FIRST_UBC_WORD` (`37 - 35 = 2`).
const W37: usize = 37 - FIRST_UBC_WORD;
/// Format: tail index of SHA-1 schedule word `W[38]` relative to `FIRST_UBC_WORD` (`38 - 35 = 3`).
const W38: usize = 38 - FIRST_UBC_WORD;
/// Format: tail index of SHA-1 schedule word `W[39]` relative to `FIRST_UBC_WORD` (`39 - 35 = 4`).
const W39: usize = 39 - FIRST_UBC_WORD;
/// Format: tail index of SHA-1 schedule word `W[40]` relative to `FIRST_UBC_WORD` (`40 - 35 = 5`).
const W40: usize = 40 - FIRST_UBC_WORD;
/// Format: tail index of SHA-1 schedule word `W[41]` relative to `FIRST_UBC_WORD` (`41 - 35 = 6`).
const W41: usize = 41 - FIRST_UBC_WORD;
/// Format: tail index of SHA-1 schedule word `W[42]` relative to `FIRST_UBC_WORD` (`42 - 35 = 7`).
const W42: usize = 42 - FIRST_UBC_WORD;
/// Format: tail index of SHA-1 schedule word `W[43]` relative to `FIRST_UBC_WORD` (`43 - 35 = 8`).
const W43: usize = 43 - FIRST_UBC_WORD;
/// Format: tail index of SHA-1 schedule word `W[44]` relative to `FIRST_UBC_WORD` (`44 - 35 = 9`).
const W44: usize = 44 - FIRST_UBC_WORD;
/// Format: tail index of SHA-1 schedule word `W[45]` relative to `FIRST_UBC_WORD` (`45 - 35 = 10`).
const W45: usize = 45 - FIRST_UBC_WORD;
/// Format: tail index of SHA-1 schedule word `W[46]` relative to `FIRST_UBC_WORD` (`46 - 35 = 11`).
const W46: usize = 46 - FIRST_UBC_WORD;
/// Format: tail index of SHA-1 schedule word `W[47]` relative to `FIRST_UBC_WORD` (`47 - 35 = 12`).
const W47: usize = 47 - FIRST_UBC_WORD;
/// Format: tail index of SHA-1 schedule word `W[48]` relative to `FIRST_UBC_WORD` (`48 - 35 = 13`).
const W48: usize = 48 - FIRST_UBC_WORD;
/// Format: tail index of SHA-1 schedule word `W[49]` relative to `FIRST_UBC_WORD` (`49 - 35 = 14`).
const W49: usize = 49 - FIRST_UBC_WORD;
/// Format: tail index of SHA-1 schedule word `W[50]` relative to `FIRST_UBC_WORD` (`50 - 35 = 15`).
const W50: usize = 50 - FIRST_UBC_WORD;
/// Format: tail index of SHA-1 schedule word `W[51]` relative to `FIRST_UBC_WORD` (`51 - 35 = 16`).
const W51: usize = 51 - FIRST_UBC_WORD;
/// Format: tail index of SHA-1 schedule word `W[52]` relative to `FIRST_UBC_WORD` (`52 - 35 = 17`).
const W52: usize = 52 - FIRST_UBC_WORD;
/// Format: tail index of SHA-1 schedule word `W[53]` relative to `FIRST_UBC_WORD` (`53 - 35 = 18`).
const W53: usize = 53 - FIRST_UBC_WORD;
/// Format: tail index of SHA-1 schedule word `W[54]` relative to `FIRST_UBC_WORD` (`54 - 35 = 19`).
const W54: usize = 54 - FIRST_UBC_WORD;
/// Format: tail index of SHA-1 schedule word `W[55]` relative to `FIRST_UBC_WORD` (`55 - 35 = 20`).
const W55: usize = 55 - FIRST_UBC_WORD;
/// Format: tail index of SHA-1 schedule word `W[56]` relative to `FIRST_UBC_WORD` (`56 - 35 = 21`).
const W56: usize = 56 - FIRST_UBC_WORD;
/// Format: Stevens UBC bit position `0` (`tools/data/3565`).
const BIT_0: u32 = 0;
/// Format: Stevens UBC bit position `1` (`tools/data/3565`).
const BIT_1: u32 = 1;
/// Format: Stevens UBC bit position `2` (`tools/data/3565`).
const BIT_2: u32 = 2;
/// Format: Stevens UBC bit position `3` (`tools/data/3565`).
const BIT_3: u32 = 3;
/// Format: Stevens UBC bit position `4` (`tools/data/3565`).
const BIT_4: u32 = 4;
/// Format: Stevens UBC bit position `5` (`tools/data/3565`).
const BIT_5: u32 = 5;
/// Format: Stevens UBC bit position `6` (`tools/data/3565`).
const BIT_6: u32 = 6;
/// Format: Stevens UBC bit position `7` (`tools/data/3565`).
const BIT_7: u32 = 7;
/// Format: Stevens UBC bit position `28` (`tools/data/3565`).
const BIT_28: u32 = 28;
/// Format: Stevens UBC bit position `29` (`tools/data/3565`).
const BIT_29: u32 = 29;
/// Format: Stevens UBC bit position `30` (`tools/data/3565`).
const BIT_30: u32 = 30;

/// Format: schedule words `W[35..=56]` needed by Stage 1 and the `<= 56` Stage 2 equations (22 words).
const TAIL57_WORDS: usize = 22;

/// Format: schedule words through `W[56]` (`35 + 22 = 57`).
const EXPAND57_WORDS: usize = FIRST_UBC_WORD + TAIL57_WORDS;

/// Format: input 32-bit big-endian words in one 64-byte SHA-1 block (FIPS 180-4 §5.2.1).
const INPUT_WORDS: usize = 16;

/// Format: schedule expansion steps from `W[16]` through `W[56]` (`57 - 16 = 41`).
const EXPAND57_STEPS: usize = EXPAND57_WORDS - INPUT_WORDS;

/// Format: deferred tail schedule words `W[57..=64]` expanded on demand for surviving Stage 2 lanes (8 words).
const HI_WORDS: usize = 8;

/// Format: bit shift moving bit 29 to the sign bit (bit 31) for `cmlt`/`cmge` mask generation (`31 - 29 = 2`).
const SHL_TO_SIGN_29: u32 = 2;
/// Format: bit shift moving bit 4 to the sign bit (bit 31) (`31 - 4 = 27`).
const SHL_TO_SIGN_4: u32 = 27;
/// Format: bit shift moving bit 6 to the sign bit (bit 31) (`31 - 6 = 25`).
const SHL_TO_SIGN_6: u32 = 25;
/// Format: bit shift moving bit 1 to the sign bit (bit 31) (`31 - 1 = 30`).
const SHL_TO_SIGN_1: u32 = 30;
/// Format: arithmetic right shift fanning the sign bit (bit 31) across all 32 bits of a lane.
const SIGN_FANOUT_SHIFT: u32 = 31;

/// Format: Stevens disturbance-vector mask bit 0 for `I(43, 0)` (`lib/ubc_check.c`, `tools/data/3565`).
const DV_I_43_0: u32 = 1 << 0;
/// Format: Stevens disturbance-vector mask bit 1 for `I(44, 0)` (`lib/ubc_check.c`, `tools/data/3565`).
const DV_I_44_0: u32 = 1 << 1;
/// Format: Stevens disturbance-vector mask bit 2 for `I(45, 0)` (`lib/ubc_check.c`, `tools/data/3565`).
const DV_I_45_0: u32 = 1 << 2;
/// Format: Stevens disturbance-vector mask bit 3 for `I(46, 0)` (`lib/ubc_check.c`, `tools/data/3565`).
const DV_I_46_0: u32 = 1 << 3;
/// Format: Stevens disturbance-vector mask bit 4 for `I(46, 2)` (`lib/ubc_check.c`, `tools/data/3565`).
const DV_I_46_2: u32 = 1 << 4;
/// Format: Stevens disturbance-vector mask bit 5 for `I(47, 0)` (`lib/ubc_check.c`, `tools/data/3565`).
const DV_I_47_0: u32 = 1 << 5;
/// Format: Stevens disturbance-vector mask bit 6 for `I(47, 2)` (`lib/ubc_check.c`, `tools/data/3565`).
const DV_I_47_2: u32 = 1 << 6;
/// Format: Stevens disturbance-vector mask bit 7 for `I(48, 0)` (`lib/ubc_check.c`, `tools/data/3565`).
const DV_I_48_0: u32 = 1 << 7;
/// Format: Stevens disturbance-vector mask bit 8 for `I(48, 2)` (`lib/ubc_check.c`, `tools/data/3565`).
const DV_I_48_2: u32 = 1 << 8;
/// Format: Stevens disturbance-vector mask bit 9 for `I(49, 0)` (`lib/ubc_check.c`, `tools/data/3565`).
const DV_I_49_0: u32 = 1 << 9;
/// Format: Stevens disturbance-vector mask bit 10 for `I(49, 2)` (`lib/ubc_check.c`, `tools/data/3565`).
const DV_I_49_2: u32 = 1 << 10;
/// Format: Stevens disturbance-vector mask bit 11 for `I(50, 0)` (`lib/ubc_check.c`, `tools/data/3565`).
const DV_I_50_0: u32 = 1 << 11;
/// Format: Stevens disturbance-vector mask bit 12 for `I(50, 2)` (`lib/ubc_check.c`, `tools/data/3565`).
const DV_I_50_2: u32 = 1 << 12;
/// Format: Stevens disturbance-vector mask bit 13 for `I(51, 0)` (`lib/ubc_check.c`, `tools/data/3565`).
const DV_I_51_0: u32 = 1 << 13;
/// Format: Stevens disturbance-vector mask bit 14 for `I(51, 2)` (`lib/ubc_check.c`, `tools/data/3565`).
const DV_I_51_2: u32 = 1 << 14;
/// Format: Stevens disturbance-vector mask bit 15 for `I(52, 0)` (`lib/ubc_check.c`, `tools/data/3565`).
const DV_I_52_0: u32 = 1 << 15;
/// Format: Stevens disturbance-vector mask bit 16 for `II(45, 0)` (`lib/ubc_check.c`, `tools/data/3565`).
const DV_II_45_0: u32 = 1 << 16;
/// Format: Stevens disturbance-vector mask bit 17 for `II(46, 0)` (`lib/ubc_check.c`, `tools/data/3565`).
const DV_II_46_0: u32 = 1 << 17;
/// Format: Stevens disturbance-vector mask bit 18 for `II(46, 2)` (`lib/ubc_check.c`, `tools/data/3565`).
const DV_II_46_2: u32 = 1 << 18;
/// Format: Stevens disturbance-vector mask bit 19 for `II(47, 0)` (`lib/ubc_check.c`, `tools/data/3565`).
const DV_II_47_0: u32 = 1 << 19;
/// Format: Stevens disturbance-vector mask bit 20 for `II(48, 0)` (`lib/ubc_check.c`, `tools/data/3565`).
const DV_II_48_0: u32 = 1 << 20;
/// Format: Stevens disturbance-vector mask bit 21 for `II(49, 0)` (`lib/ubc_check.c`, `tools/data/3565`).
const DV_II_49_0: u32 = 1 << 21;
/// Format: Stevens disturbance-vector mask bit 22 for `II(49, 2)` (`lib/ubc_check.c`, `tools/data/3565`).
const DV_II_49_2: u32 = 1 << 22;
/// Format: Stevens disturbance-vector mask bit 23 for `II(50, 0)` (`lib/ubc_check.c`, `tools/data/3565`).
const DV_II_50_0: u32 = 1 << 23;
/// Format: Stevens disturbance-vector mask bit 24 for `II(50, 2)` (`lib/ubc_check.c`, `tools/data/3565`).
const DV_II_50_2: u32 = 1 << 24;
/// Format: Stevens disturbance-vector mask bit 25 for `II(51, 0)` (`lib/ubc_check.c`, `tools/data/3565`).
const DV_II_51_0: u32 = 1 << 25;
/// Format: Stevens disturbance-vector mask bit 26 for `II(51, 2)` (`lib/ubc_check.c`, `tools/data/3565`).
const DV_II_51_2: u32 = 1 << 26;
/// Format: Stevens disturbance-vector mask bit 27 for `II(52, 0)` (`lib/ubc_check.c`, `tools/data/3565`).
const DV_II_52_0: u32 = 1 << 27;
/// Format: Stevens disturbance-vector mask bit 28 for `II(53, 0)` (`lib/ubc_check.c`, `tools/data/3565`).
const DV_II_53_0: u32 = 1 << 28;
/// Format: Stevens disturbance-vector mask bit 29 for `II(54, 0)` (`lib/ubc_check.c`, `tools/data/3565`).
const DV_II_54_0: u32 = 1 << 29;
/// Format: Stevens disturbance-vector mask bit 30 for `II(55, 0)` (`lib/ubc_check.c`, `tools/data/3565`).
const DV_II_55_0: u32 = 1 << 30;
/// Format: Stevens disturbance-vector mask bit 31 for `II(56, 0)` (`lib/ubc_check.c`, `tools/data/3565`).
const DV_II_56_0: u32 = 1 << 31;

/// All `b = 0` type-I disturbance-vector bits with residual `W[35..57]` equations.
const LE56_B0_SINGLE_I: u32 = DV_I_50_0 | DV_I_51_0 | DV_I_52_0;

/// All `b = 0` type-II disturbance-vector bits (`48..=56`) with residual `W[35..57]` equations.
const LE56_B0_SINGLE_II: u32 = DV_II_48_0
  | DV_II_49_0
  | DV_II_50_0
  | DV_II_51_0
  | DV_II_52_0
  | DV_II_53_0
  | DV_II_54_0
  | DV_II_55_0
  | DV_II_56_0;

/// All `b = 0` disturbance-vector bits with residual `W[35..57]` equations.
const LE56_B0_ANY: u32 = DV_I_43_0
  | DV_I_44_0
  | DV_I_45_0
  | DV_I_46_0
  | DV_I_50_0
  | DV_I_51_0
  | DV_I_52_0
  | DV_II_47_0
  | LE56_B0_SINGLE_II;

/// All `b = 2` disturbance-vector bits with residual `W[35..57]` equations.
const LE56_B2_ANY: u32 = DV_I_51_2 | DV_II_49_2 | DV_II_50_2 | DV_II_51_2;

/// All `b = 0` disturbance-vector bits whose residual equations read `W[57..65]`.
const GT56_B0_ANY: u32 = DV_I_43_0
  | DV_I_44_0
  | DV_I_45_0
  | DV_I_46_0
  | DV_I_47_0
  | DV_I_48_0
  | DV_II_45_0
  | DV_II_46_0
  | DV_II_47_0
  | DV_II_48_0
  | DV_II_49_0
  | DV_II_50_0
  | DV_II_51_0
  | DV_II_52_0
  | DV_II_53_0
  | DV_II_54_0
  | DV_II_55_0
  | DV_II_56_0;

/// All `b = 2` disturbance-vector bits whose residual equations read `W[57..65]`.
const GT56_B2_ANY: u32 = DV_I_46_2 | DV_I_47_2 | DV_I_48_2 | DV_II_46_2;

/// Union of every disturbance-vector bit that reads any word in `W[57..65]`.
const GT56_ANY: u32 = GT56_B0_ANY | GT56_B2_ANY;

/// Reads a big-endian `u32` at a compile-time byte offset from a 64-byte block with zero bounds checks.
macro_rules! load_be {
  ($block:expr, $off:expr) => {
    u32::from_be_bytes([
      $block[$off],
      $block[$off + 1],
      $block[$off + 2],
      $block[$off + 3],
    ])
  };
}

/// Loads one 4×4 big-endian word tile from four blocks (`blocks[0..4]` at byte offset `$off..$off+16`) and
/// transposes it in registers via a 2-pass butterfly (`ldr q` + `rev32.16b` + `trn1`/`trn2`).
#[inline(always)]
fn load_transpose_4x4(
  b0: &[u8; BLOCK_LEN],
  b1: &[u8; BLOCK_LEN],
  b2: &[u8; BLOCK_LEN],
  b3: &[u8; BLOCK_LEN],
  off: usize,
) -> [Quad; 4] {
  // Format: 4-word contiguous big-endian loads (byte offsets `off + 0, 4, 8, 12`).
  let load_row = |b: &[u8; BLOCK_LEN]| -> [u32; 4] {
    let chunk = b
      .get(off..off.saturating_add(16))
      .and_then(|s| <&[u8; 16]>::try_from(s).ok())
      .unwrap_or(&[0; 16]);
    [
      // Format: 4-byte big-endian word offsets `0, 4, 8, 12` within a 16-byte tile.
      load_be!(chunk, 0),
      load_be!(chunk, 4),
      load_be!(chunk, 8),
      load_be!(chunk, 12),
    ]
  };
  let r0 = load_row(b0);
  let r1 = load_row(b1);
  let r2 = load_row(b2);
  let r3 = load_row(b3);
  // Format: 2-pass 4x4 butterfly transpose indices `0..4` (`trn1.4s`/`trn2.4s` then `trn1.2d`/`trn2.2d`).
  let t0 = [r0[0], r1[0], r0[2], r1[2]];
  let t1 = [r0[1], r1[1], r0[3], r1[3]];
  // Format: upper two rows `r2, r3` indices `0..4`.
  let t2 = [r2[0], r3[0], r2[2], r3[2]];
  let t3 = [r2[1], r3[1], r2[3], r3[3]];
  [
    Quad([t0[0], t0[1], t2[0], t2[1]]),
    Quad([t1[0], t1[1], t3[0], t3[1]]),
    Quad([t0[2], t0[3], t2[2], t2[3]]),
    Quad([t1[2], t1[3], t3[2], t3[3]]),
  ]
}

/// Rejects `$bits` in every lane whose sign bit of `$diff` is 1.
macro_rules! rej_sign_x4 {
  ($rej:expr, $diff:expr, $bits:expr) => {
    $rej.rej_sign($diff, $bits)
  };
}

/// Rejects `$bits` in every lane where sign bit of `$left ^ $right` is 1 (`eq` failure).
macro_rules! rej_eq_x4 {
  ($rej:expr, $left:expr, $right:expr, $bits:expr) => {
    $rej.rej_eq($left, $right, $bits)
  };
}

/// Rejects `$bits` in every lane where sign bit of `$left ^ $right` is 0 (`ne` failure -> `cmge.4s #0`).
macro_rules! rej_ne_x4 {
  ($rej:expr, $left:expr, $right:expr, $bits:expr) => {
    $rej.rej_ne($left, $right, $bits)
  };
}

/// Left-shifts every lane of a 4-lane word by compile-time `$sh`.
macro_rules! shl_x4 {
  ($v:expr, $sh:expr) => {
    ($v).shl::<$sh>()
  };
}

/// Bitwise XOR of two 4-lane words.
macro_rules! xor_x4 {
  ($a:expr, $b:expr) => {
    ($a).xor($b)
  };
}

/// Bitwise OR of two 4-lane words.
macro_rules! or_x4 {
  ($a:expr, $b:expr) => {
    ($a).or($b)
  };
}

/// Bitwise AND of two 4-lane words.
macro_rules! and_x4 {
  ($a:expr, $b:expr) => {
    ($a).and($b)
  };
}

/// Bitwise NOT of a 4-lane word.
macro_rules! not_x4 {
  ($a:expr) => {
    ($a).not()
  };
}

/// Scalar sign-bit rejection helper for `check_one`.
macro_rules! rej_sign_1 {
  ($rej:expr, $diff:expr, $bits:expr) => {{
    $rej |= (($diff).cast_signed() >> SIGN_FANOUT_SHIFT).cast_unsigned() & ($bits);
  }};
}

/// Computes the exact 32-bit Stevens UBC mask for eight 64-byte blocks as two zero-spill 4-lane 128-bit NEON/SSE
/// quads reusing a single 912-byte [`OctetScratch`].
#[inline]
pub(super) fn check_octet(
  blocks: &[[u8; BLOCK_LEN]; OCTET_BLOCKS],
  scratch: &mut OctetScratch,
) -> Octet {
  let (quads, _) = blocks.as_chunks::<QUAD_BLOCKS>();
  let lo = quads
    .first()
    .map(|q| check_quad(q, &mut scratch.w))
    .unwrap_or([0; QUAD_BLOCKS]);
  let hi = quads
    .get(1)
    .map(|q| check_quad(q, &mut scratch.w))
    .unwrap_or([0; QUAD_BLOCKS]);
  [lo[0], lo[1], lo[2], lo[3], hi[0], hi[1], hi[2], hi[3]]
}

/// Computes the exact 32-bit Stevens UBC mask for four 64-byte blocks in parallel using native 128-bit NEON/SSE.
#[inline]
fn check_quad(
  blocks: &[[u8; BLOCK_LEN]; QUAD_BLOCKS],
  w: &mut [Quad; EXPAND57_WORDS],
) -> [u32; QUAD_BLOCKS] {
  expand_57_x4(blocks, w);
  let Some(tail) = w
    .get(FIRST_UBC_WORD..EXPAND57_WORDS)
    .and_then(|s| <&[Quad; TAIL57_WORDS]>::try_from(s).ok())
  else {
    return [0; QUAD_BLOCKS];
  };
  let mut rej = Quad::ZERO;
  stage1_b0_x4(tail, &mut rej);
  stage1_b2_x4(tail, &mut rej);

  let mut masks = [!rej.0[0], !rej.0[1], !rej.0[2], !rej.0[3]];
  if (masks[0] | masks[1] | masks[2] | masks[3]) == 0 {
    return [0; QUAD_BLOCKS];
  }
  for (lane, slot) in masks.iter_mut().enumerate() {
    if *slot != 0 {
      *slot = refine_lane_x4(*slot, tail, lane);
    }
  }
  masks
}

/// Computes the exact 32-bit Stevens UBC mask for one 64-byte block.
#[inline]
pub(super) fn check_one(block: &[u8; BLOCK_LEN]) -> u32 {
  let tail = expand_57_one(block);
  let rej = stage1_b0_one(&tail) | stage1_b2_one(&tail);
  let mask = !rej;
  if mask == 0 {
    return 0;
  }
  refine_tail57(mask, &tail)
}

/// Loads four 64-byte big-endian blocks into SOA `[Quad; 16]` via four 4×4 butterfly tiles and expands `W[16..57]`
/// through a 41-step NEON/SSE vector loop (`eor3.16b` + `eor.16b` + `add.4s` + `usra.4s`).
#[inline(never)]
fn expand_57_x4(blocks: &[[u8; BLOCK_LEN]; QUAD_BLOCKS], w: &mut [Quad; EXPAND57_WORDS]) {
  // Format: four 4×4 big-endian input tiles covering byte offsets `0, 16, 32, 48` (`W[0..16]`).
  let t0 = load_transpose_4x4(&blocks[0], &blocks[1], &blocks[2], &blocks[3], 0);
  let t1 = load_transpose_4x4(&blocks[0], &blocks[1], &blocks[2], &blocks[3], 16);
  let t2 = load_transpose_4x4(&blocks[0], &blocks[1], &blocks[2], &blocks[3], 32);
  let t3 = load_transpose_4x4(&blocks[0], &blocks[1], &blocks[2], &blocks[3], 48);

  // Format: write transposed `W[0..16]` directly into `w[0..16]`.
  w[0] = t0[0];
  w[1] = t0[1];
  w[2] = t0[2];
  w[3] = t0[3];
  w[4] = t1[0];
  w[5] = t1[1];
  w[6] = t1[2];
  w[7] = t1[3];
  // Format: `W[8..16]`.
  w[8] = t2[0];
  w[9] = t2[1];
  w[10] = t2[2];
  w[11] = t2[3];
  // Format: final tile `W[12..16]` indices `0..4`.
  w[12] = t3[0];
  w[13] = t3[1];
  w[14] = t3[2];
  w[15] = t3[3];

  for step in 0..EXPAND57_STEPS {
    if let Some([a0, _, a2, _, _, _, _, _, a8, _, _, _, _, a13, _, _, dst, ..]) = w.get_mut(step..)
    {
      *dst = Quad::sha1_step(*a13, *a8, *a2, *a0);
    }
  }
}

/// Evaluates all 43 Stage 1 `b = 0` equations (shifts 29 and 4 over `W[35..=56]`) across four lanes in strict
/// sliding-window order (`s39..=s56`, peak <= 8 NEON registers, zero stack spills).
#[inline(never)]
fn stage1_b0_x4(t: &[Quad; TAIL57_WORDS], out: &mut Quad) {
  let mut rej = Quad::ZERO;

  // Format: window `W[39..=41]`.
  let s39 = shl_x4!(t[W39], SHL_TO_SIGN_29);
  rej_eq_x4!(
    rej,
    shl_x4!(t[W35], SHL_TO_SIGN_4),
    s39,
    DV_I_45_0 | DV_I_48_0 | DV_II_47_0
  );

  let s40 = shl_x4!(t[W40], SHL_TO_SIGN_29);
  rej_eq_x4!(
    rej,
    shl_x4!(t[W36], SHL_TO_SIGN_4),
    s40,
    DV_I_46_0 | DV_I_49_0 | DV_II_45_0 | DV_II_48_0
  );
  rej_eq_x4!(
    rej,
    shl_x4!(t[W37], SHL_TO_SIGN_4),
    s40,
    DV_I_43_0 | DV_I_47_0 | DV_II_46_0 | DV_II_53_0 | DV_II_55_0
  );

  let s41 = shl_x4!(t[W41], SHL_TO_SIGN_29);
  rej_eq_x4!(
    rej,
    s40,
    s41,
    DV_I_44_0 | DV_I_47_0 | DV_I_48_0 | DV_II_46_0 | DV_II_47_0 | DV_II_56_0
  );
  rej_eq_x4!(
    rej,
    shl_x4!(t[W38], SHL_TO_SIGN_4),
    s41,
    DV_I_44_0 | DV_I_48_0 | DV_II_47_0 | DV_II_54_0 | DV_II_56_0
  );

  // Format: window `W[42..=45]`.
  let s42 = shl_x4!(t[W42], SHL_TO_SIGN_29);
  rej_eq_x4!(
    rej,
    s41,
    s42,
    DV_I_45_0 | DV_I_48_0 | DV_I_49_0 | DV_II_47_0 | DV_II_48_0
  );
  rej_eq_x4!(
    rej,
    shl_x4!(t[W39], SHL_TO_SIGN_4),
    s42,
    DV_I_43_0 | DV_I_45_0 | DV_I_49_0 | DV_II_48_0 | DV_II_55_0
  );

  let s43 = shl_x4!(t[W43], SHL_TO_SIGN_29);
  rej_eq_x4!(
    rej,
    s42,
    s43,
    DV_I_46_0 | DV_I_49_0 | DV_I_50_0 | DV_II_48_0 | DV_II_49_0
  );
  rej_eq_x4!(
    rej,
    shl_x4!(t[W40], SHL_TO_SIGN_4),
    s43,
    DV_I_44_0 | DV_I_46_0 | DV_I_50_0 | DV_II_49_0 | DV_II_56_0
  );

  let s44 = shl_x4!(t[W44], SHL_TO_SIGN_29);
  rej_eq_x4!(
    rej,
    s43,
    s44,
    DV_I_47_0 | DV_I_50_0 | DV_I_51_0 | DV_II_45_0 | DV_II_49_0 | DV_II_50_0
  );
  rej_eq_x4!(
    rej,
    shl_x4!(t[W41], SHL_TO_SIGN_4),
    s44,
    DV_I_43_0 | DV_I_45_0 | DV_I_47_0 | DV_I_51_0 | DV_II_45_0 | DV_II_50_0
  );

  let s45 = shl_x4!(t[W45], SHL_TO_SIGN_29);
  rej_eq_x4!(
    rej,
    s44,
    s45,
    DV_I_48_0 | DV_I_51_0 | DV_I_52_0 | DV_II_45_0 | DV_II_46_0 | DV_II_50_0 | DV_II_51_0
  );
  rej_eq_x4!(
    rej,
    shl_x4!(t[W42], SHL_TO_SIGN_4),
    s45,
    DV_I_44_0 | DV_I_46_0 | DV_I_48_0 | DV_I_52_0 | DV_II_46_0 | DV_II_51_0
  );

  // Format: window `W[46..=49]`.
  let s46 = shl_x4!(t[W46], SHL_TO_SIGN_29);
  rej_eq_x4!(
    rej,
    s45,
    s46,
    DV_I_49_0 | DV_I_52_0 | DV_II_46_0 | DV_II_47_0 | DV_II_51_0 | DV_II_52_0
  );
  rej_ne_x4!(rej, s44, s46, DV_I_43_0 | DV_I_45_0 | DV_I_47_0);
  rej_eq_x4!(
    rej,
    shl_x4!(t[W43], SHL_TO_SIGN_4),
    s46,
    DV_I_43_0 | DV_I_45_0 | DV_I_47_0 | DV_I_49_0 | DV_II_47_0 | DV_II_52_0
  );

  let s47 = shl_x4!(t[W47], SHL_TO_SIGN_29);
  rej_eq_x4!(
    rej,
    s46,
    s47,
    DV_I_43_0 | DV_I_50_0 | DV_II_47_0 | DV_II_48_0 | DV_II_52_0 | DV_II_53_0
  );
  rej_ne_x4!(rej, s45, s47, DV_I_44_0 | DV_I_46_0 | DV_I_48_0);
  rej_eq_x4!(
    rej,
    shl_x4!(t[W44], SHL_TO_SIGN_4),
    s47,
    DV_I_44_0 | DV_I_46_0 | DV_I_48_0 | DV_I_50_0 | DV_II_48_0 | DV_II_53_0
  );

  let s48 = shl_x4!(t[W48], SHL_TO_SIGN_29);
  rej_eq_x4!(
    rej,
    s47,
    s48,
    DV_I_44_0 | DV_I_51_0 | DV_II_48_0 | DV_II_49_0 | DV_II_53_0 | DV_II_54_0
  );
  rej_ne_x4!(rej, s46, s48, DV_I_45_0 | DV_I_47_0 | DV_I_49_0);
  rej_eq_x4!(
    rej,
    shl_x4!(t[W45], SHL_TO_SIGN_4),
    s48,
    DV_I_45_0 | DV_I_47_0 | DV_I_49_0 | DV_I_51_0 | DV_II_49_0 | DV_II_54_0
  );

  let s49 = shl_x4!(t[W49], SHL_TO_SIGN_29);
  rej_eq_x4!(
    rej,
    s48,
    s49,
    DV_I_45_0 | DV_I_52_0 | DV_II_49_0 | DV_II_50_0 | DV_II_54_0 | DV_II_55_0
  );
  rej_ne_x4!(rej, s47, s49, DV_I_46_0 | DV_I_48_0 | DV_I_50_0);
  rej_eq_x4!(
    rej,
    shl_x4!(t[W46], SHL_TO_SIGN_4),
    s49,
    DV_I_46_0 | DV_I_48_0 | DV_I_50_0 | DV_I_52_0 | DV_II_50_0 | DV_II_55_0
  );

  // Format: window `W[50..=53]`.
  let s50 = shl_x4!(t[W50], SHL_TO_SIGN_29);
  rej_eq_x4!(
    rej,
    s49,
    s50,
    DV_I_46_0 | DV_II_45_0 | DV_II_50_0 | DV_II_51_0 | DV_II_55_0 | DV_II_56_0
  );
  rej_ne_x4!(rej, s48, s50, DV_I_47_0 | DV_I_49_0 | DV_I_51_0);
  rej_eq_x4!(
    rej,
    shl_x4!(t[W47], SHL_TO_SIGN_4),
    s50,
    DV_I_47_0 | DV_I_49_0 | DV_I_51_0 | DV_II_45_0 | DV_II_51_0 | DV_II_56_0
  );

  let s51 = shl_x4!(t[W51], SHL_TO_SIGN_29);
  rej_eq_x4!(
    rej,
    s50,
    s51,
    DV_I_47_0 | DV_II_46_0 | DV_II_51_0 | DV_II_52_0 | DV_II_56_0
  );
  rej_ne_x4!(rej, s49, s51, DV_I_48_0 | DV_I_50_0 | DV_I_52_0);
  rej_eq_x4!(
    rej,
    shl_x4!(t[W48], SHL_TO_SIGN_4),
    s51,
    DV_I_48_0 | DV_I_50_0 | DV_I_52_0 | DV_II_46_0 | DV_II_52_0
  );

  let s52 = shl_x4!(t[W52], SHL_TO_SIGN_29);
  rej_eq_x4!(
    rej,
    s51,
    s52,
    DV_I_48_0 | DV_II_47_0 | DV_II_52_0 | DV_II_53_0
  );
  rej_ne_x4!(rej, s50, s52, DV_I_49_0 | DV_I_51_0 | DV_II_45_0);
  rej_eq_x4!(
    rej,
    shl_x4!(t[W49], SHL_TO_SIGN_4),
    s52,
    DV_I_49_0 | DV_I_51_0 | DV_II_45_0 | DV_II_47_0 | DV_II_53_0
  );

  let s53 = shl_x4!(t[W53], SHL_TO_SIGN_29);
  rej_eq_x4!(
    rej,
    s52,
    s53,
    DV_I_49_0 | DV_II_45_0 | DV_II_48_0 | DV_II_53_0 | DV_II_54_0
  );
  rej_eq_x4!(
    rej,
    shl_x4!(t[W50], SHL_TO_SIGN_4),
    s53,
    DV_I_50_0 | DV_I_52_0 | DV_II_46_0 | DV_II_48_0 | DV_II_54_0
  );

  // Format: window `W[54..=56]`.
  let s54 = shl_x4!(t[W54], SHL_TO_SIGN_29);
  rej_eq_x4!(
    rej,
    s53,
    s54,
    DV_I_50_0 | DV_II_46_0 | DV_II_49_0 | DV_II_54_0 | DV_II_55_0
  );
  rej_ne_x4!(rej, s51, s54, DV_I_50_0 | DV_II_46_0 | DV_II_47_0);
  rej_eq_x4!(
    rej,
    shl_x4!(t[W51], SHL_TO_SIGN_4),
    s54,
    DV_I_51_0 | DV_II_47_0 | DV_II_49_0 | DV_II_55_0
  );

  let s55 = shl_x4!(t[W55], SHL_TO_SIGN_29);
  rej_eq_x4!(
    rej,
    s54,
    s55,
    DV_I_51_0 | DV_II_47_0 | DV_II_50_0 | DV_II_55_0 | DV_II_56_0
  );
  rej_eq_x4!(
    rej,
    shl_x4!(t[W52], SHL_TO_SIGN_4),
    s55,
    DV_I_52_0 | DV_II_48_0 | DV_II_50_0 | DV_II_56_0
  );

  let s56 = shl_x4!(t[W56], SHL_TO_SIGN_29);
  rej_eq_x4!(
    rej,
    s55,
    s56,
    DV_I_52_0 | DV_II_48_0 | DV_II_51_0 | DV_II_56_0
  );
  rej_ne_x4!(rej, s53, s56, DV_I_52_0 | DV_II_48_0 | DV_II_49_0);

  *out = rej;
}

/// Evaluates all 44 Stage 1 `b = 2` equations (shifts 6 and 1 over `W[35..=56]`, collapsed into 29 mask updates)
/// across four lanes in sliding-window order (`W[35..=56]`, peak <= 12 NEON registers, zero stack spills).
#[inline(never)]
fn stage1_b2_x4(t: &[Quad; TAIL57_WORDS], out: &mut Quad) {
  let mut rej = Quad::ZERO;

  // Format: early window `W[35..=40]`.
  let g36 = shl_x4!(t[W36], SHL_TO_SIGN_6);
  rej_ne_x4!(
    rej,
    shl_x4!(t[W35], SHL_TO_SIGN_1),
    g36,
    DV_I_46_2 | DV_I_49_2
  );

  let g37 = shl_x4!(t[W37], SHL_TO_SIGN_6);
  rej_ne_x4!(
    rej,
    shl_x4!(t[W36], SHL_TO_SIGN_1),
    g37,
    DV_I_47_2 | DV_I_50_2 | DV_II_46_2
  );

  let o37 = shl_x4!(t[W37], SHL_TO_SIGN_1);
  let g38 = shl_x4!(t[W38], SHL_TO_SIGN_6);
  rej_ne_x4!(rej, o37, g38, DV_I_48_2 | DV_I_51_2);
  let o37_g37 = xor_x4!(o37, g37);

  let g40 = shl_x4!(t[W40], SHL_TO_SIGN_6);
  rej_ne_x4!(
    rej,
    shl_x4!(t[W39], SHL_TO_SIGN_1),
    g40,
    DV_I_46_2 | DV_I_50_2 | DV_II_49_2
  );

  // Format: middle window `W[40..=45]`.
  let g41 = shl_x4!(t[W41], SHL_TO_SIGN_6);
  let o40 = shl_x4!(t[W40], SHL_TO_SIGN_1);
  rej_ne_x4!(rej, o40, g41, DV_I_47_2 | DV_I_51_2 | DV_II_50_2);
  let f_i49_lo = or_x4!(
    xor_x4!(o40, shl_x4!(t[W39], SHL_TO_SIGN_6)),
    not_x4!(and_x4!(
      xor_x4!(
        shl_x4!(t[W42], SHL_TO_SIGN_1),
        shl_x4!(t[W50], SHL_TO_SIGN_1)
      ),
      xor_x4!(shl_x4!(t[W38], SHL_TO_SIGN_1), o40)
    ))
  );

  let o41 = shl_x4!(t[W41], SHL_TO_SIGN_1);
  let g42 = shl_x4!(t[W42], SHL_TO_SIGN_6);
  rej_eq_x4!(rej, o41, g40, DV_I_50_2 | DV_II_49_2);
  rej_ne_x4!(rej, o41, g42, DV_I_48_2 | DV_II_46_2 | DV_II_51_2);
  rej_eq_x4!(rej, g40, g42, DV_I_46_2);

  let g43 = shl_x4!(t[W43], SHL_TO_SIGN_6);
  rej_eq_x4!(
    rej,
    shl_x4!(t[W42], SHL_TO_SIGN_1),
    g41,
    DV_I_51_2 | DV_II_50_2
  );
  rej_eq_x4!(rej, g41, g43, DV_I_47_2);

  let o43 = shl_x4!(t[W43], SHL_TO_SIGN_1);
  let g44 = shl_x4!(t[W44], SHL_TO_SIGN_6);
  rej_eq_x4!(rej, o43, g42, DV_II_46_2 | DV_II_51_2);
  rej_eq_x4!(rej, g42, g44, DV_I_46_2 | DV_I_48_2);

  let g45 = shl_x4!(t[W45], SHL_TO_SIGN_6);
  rej_eq_x4!(rej, g43, g45, DV_I_47_2 | DV_I_49_2);
  rej_ne_x4!(
    rej,
    shl_x4!(t[W44], SHL_TO_SIGN_1),
    g45,
    DV_I_51_2 | DV_II_49_2
  );

  // Format: upper window `W[46..=51]`.
  let g46 = shl_x4!(t[W46], SHL_TO_SIGN_6);
  rej_eq_x4!(rej, g44, g46, DV_I_46_2 | DV_I_48_2 | DV_I_50_2);

  let g47 = shl_x4!(t[W47], SHL_TO_SIGN_6);
  let o47 = shl_x4!(t[W47], SHL_TO_SIGN_1);
  rej_eq_x4!(rej, g45, g47, DV_I_47_2 | DV_I_49_2 | DV_I_51_2);
  rej_eq_x4!(rej, o47, g46, DV_I_46_2 | DV_II_50_2);

  let g48 = shl_x4!(t[W48], SHL_TO_SIGN_6);
  let o48 = shl_x4!(t[W48], SHL_TO_SIGN_1);
  rej_eq_x4!(rej, g46, g48, DV_I_48_2 | DV_I_50_2);
  rej_eq_x4!(rej, o48, g47, DV_I_47_2 | DV_II_51_2);

  let g49 = shl_x4!(t[W49], SHL_TO_SIGN_6);
  rej_eq_x4!(rej, g47, g49, DV_I_49_2 | DV_I_51_2);
  rej_eq_x4!(rej, shl_x4!(t[W49], SHL_TO_SIGN_1), g48, DV_I_48_2);

  let g50 = shl_x4!(t[W50], SHL_TO_SIGN_6);
  let o50 = shl_x4!(t[W50], SHL_TO_SIGN_1);
  rej_sign_x4!(rej, or_x4!(f_i49_lo, xor_x4!(o50, g49)), DV_I_49_2);

  let o51 = shl_x4!(t[W51], SHL_TO_SIGN_1);
  rej_sign_x4!(
    rej,
    or_x4!(xor_x4!(g48, g50), xor_x4!(o51, g50)),
    DV_I_50_2 | DV_II_46_2
  );
  rej_ne_x4!(rej, o43, o51, DV_I_50_2);
  rej_ne_x4!(rej, o47, o51, DV_II_46_2);

  // Format: final window `W[51..=56]`.
  let g51 = shl_x4!(t[W51], SHL_TO_SIGN_6);
  let o52 = shl_x4!(t[W52], SHL_TO_SIGN_1);
  rej_sign_x4!(
    rej,
    or_x4!(or_x4!(xor_x4!(g49, g51), xor_x4!(o52, g51)), o37_g37),
    DV_I_51_2
  );

  let g53 = shl_x4!(t[W53], SHL_TO_SIGN_6);
  let o54 = shl_x4!(t[W54], SHL_TO_SIGN_1);
  let o46 = shl_x4!(t[W46], SHL_TO_SIGN_1);
  let f_ii49 = or_x4!(
    or_x4!(xor_x4!(g51, g53), xor_x4!(o54, g53)),
    or_x4!(xor_x4!(o46, g45), not_x4!(xor_x4!(o50, o54)))
  );
  rej_sign_x4!(rej, f_ii49, DV_II_49_2);

  let g54 = shl_x4!(t[W54], SHL_TO_SIGN_6);
  let o55 = shl_x4!(t[W55], SHL_TO_SIGN_1);
  let f_ii50 = or_x4!(
    or_x4!(
      xor_x4!(shl_x4!(t[W52], SHL_TO_SIGN_6), g54),
      xor_x4!(o55, g54)
    ),
    not_x4!(and_x4!(
      xor_x4!(o51, o55),
      xor_x4!(shl_x4!(t[W45], SHL_TO_SIGN_1), o47)
    ))
  );
  rej_sign_x4!(rej, f_ii50, DV_II_50_2);

  let g55 = shl_x4!(t[W55], SHL_TO_SIGN_6);
  let o56 = shl_x4!(t[W56], SHL_TO_SIGN_1);
  let f_ii51 = or_x4!(
    or_x4!(xor_x4!(g53, g55), xor_x4!(o56, g55)),
    not_x4!(and_x4!(xor_x4!(o52, o56), xor_x4!(o46, o48)))
  );
  rej_sign_x4!(rej, f_ii51, DV_II_51_2);

  *out = out.or(rej);
}

/// Computes four consecutive SHA-1 schedule words `W[t..t+4]` (`t >= 32`) via the 4-wide linear identity
/// `W[i] = (W[i-6] ^ W[i-16] ^ W[i-28] ^ W[i-32]).rotate_left(2)`.
#[inline(always)]
fn expand_quad_rotl2(a: [u32; 4], b: [u32; 4], c: [u32; 4], d: [u32; 4]) -> [u32; 4] {
  [
    (a[0] ^ b[0] ^ c[0] ^ d[0]).rotate_left(2),
    (a[1] ^ b[1] ^ c[1] ^ d[1]).rotate_left(2),
    (a[2] ^ b[2] ^ c[2] ^ d[2]).rotate_left(2),
    (a[3] ^ b[3] ^ c[3] ^ d[3]).rotate_left(2),
  ]
}

/// Scalar `W[t]` step for `t in 16..32` during single-block expansion.
macro_rules! step_one {
  ($w:expr, $t:expr) => {
    ($w[$t - 3] ^ $w[$t - 8] ^ $w[$t - 14] ^ $w[$t - 16]).rotate_left(1)
  };
}

/// Expands one 64-byte big-endian block through `W[56]` and returns `W[35..57]` (22 words) with zero bounds checks
/// and 4-wide NEON vectorization across `W[32..56]`.
#[inline(always)]
fn expand_57_one(block: &[u8; BLOCK_LEN]) -> [u32; TAIL57_WORDS] {
  let mut lo = [
    // Format: input words `W[0..4]` (byte offsets `0, 4, 8, 12`, FIPS 180-4 §5.2.1).
    load_be!(block, 0),
    load_be!(block, 4),
    load_be!(block, 8),
    load_be!(block, 12),
    // Format: input words `W[4..8]` (byte offsets `16..=28`).
    load_be!(block, 16),
    load_be!(block, 20),
    load_be!(block, 24),
    load_be!(block, 28),
    // Format: input words `W[8..12]` (byte offsets `32..=44`).
    load_be!(block, 32),
    load_be!(block, 36),
    load_be!(block, 40),
    load_be!(block, 44),
    // Format: input words `W[12..16]` (byte offsets `48..=60`).
    load_be!(block, 48),
    load_be!(block, 52),
    load_be!(block, 56),
    load_be!(block, 60),
    // Format: 16 slots for `W[16..32]` filled immediately below.
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
  ];
  // Format: scalar expansion `W[16..=31]` (FIPS 180-4 §6.1.2).
  lo[16] = step_one!(lo, 16);
  lo[17] = step_one!(lo, 17);
  lo[18] = step_one!(lo, 18);
  lo[19] = step_one!(lo, 19);
  // Format: `W[20..=23]`.
  lo[20] = step_one!(lo, 20);
  lo[21] = step_one!(lo, 21);
  lo[22] = step_one!(lo, 22);
  lo[23] = step_one!(lo, 23);
  // Format: `W[24..=27]`.
  lo[24] = step_one!(lo, 24);
  lo[25] = step_one!(lo, 25);
  lo[26] = step_one!(lo, 26);
  lo[27] = step_one!(lo, 27);
  // Format: `W[28..=31]`.
  lo[28] = step_one!(lo, 28);
  lo[29] = step_one!(lo, 29);
  lo[30] = step_one!(lo, 30);
  lo[31] = step_one!(lo, 31);

  // Format: 4-wide NEON expansion of `W[32..=55]` via `rotl2(W[t-6] ^ W[t-16] ^ W[t-28] ^ W[t-32])`.
  let q32 = expand_quad_rotl2(
    [lo[26], lo[27], lo[28], lo[29]],
    [lo[16], lo[17], lo[18], lo[19]],
    [lo[4], lo[5], lo[6], lo[7]],
    [lo[0], lo[1], lo[2], lo[3]],
  );
  // Format: `W[36..=39]`.
  let q36 = expand_quad_rotl2(
    [lo[30], lo[31], q32[0], q32[1]],
    [lo[20], lo[21], lo[22], lo[23]],
    [lo[8], lo[9], lo[10], lo[11]],
    [lo[4], lo[5], lo[6], lo[7]],
  );
  // Format: `W[40..=43]`.
  let q40 = expand_quad_rotl2(
    [q32[2], q32[3], q36[0], q36[1]],
    [lo[24], lo[25], lo[26], lo[27]],
    [lo[12], lo[13], lo[14], lo[15]],
    [lo[8], lo[9], lo[10], lo[11]],
  );
  // Format: `W[44..=47]`.
  let q44 = expand_quad_rotl2(
    [q36[2], q36[3], q40[0], q40[1]],
    [lo[28], lo[29], lo[30], lo[31]],
    [lo[16], lo[17], lo[18], lo[19]],
    [lo[12], lo[13], lo[14], lo[15]],
  );
  // Format: `W[48..=51]`.
  let q48 = expand_quad_rotl2(
    [q40[2], q40[3], q44[0], q44[1]],
    q32,
    [lo[20], lo[21], lo[22], lo[23]],
    [lo[16], lo[17], lo[18], lo[19]],
  );
  // Format: `W[52..=55]`.
  let q52 = expand_quad_rotl2(
    [q44[2], q44[3], q48[0], q48[1]],
    q36,
    [lo[24], lo[25], lo[26], lo[27]],
    [lo[20], lo[21], lo[22], lo[23]],
  );
  // Format: `W[56]` from `W[53] ^ W[48] ^ W[42] ^ W[40]`.
  let w56 = (q52[1] ^ q48[0] ^ q40[2] ^ q40[0]).rotate_left(1);
  // Format: return exact 22-word tail `W[35..=56]` (`q32[3]` = `W[35]`).
  [
    q32[3], q36[0], q36[1], q36[2], q36[3], q40[0], q40[1], q40[2], q40[3], q44[0], q44[1], q44[2],
    q44[3], q48[0], q48[1], q48[2], q48[3], q52[0], q52[1], q52[2], q52[3], w56,
  ]
}

/// Scalar Stage 1 `b = 0` filter over `W[35..=56]` in sliding-window order, mirroring [`stage1_b0_x4`].
#[inline(always)]
fn stage1_b0_one(t: &[u32; TAIL57_WORDS]) -> u32 {
  let mut rej = 0u32;

  // Format: window `W[39..=41]`.
  let s39 = t[W39] << SHL_TO_SIGN_29;
  rej_sign_1!(
    rej,
    (t[W35] << SHL_TO_SIGN_4) ^ s39,
    DV_I_45_0 | DV_I_48_0 | DV_II_47_0
  );

  let s40 = t[W40] << SHL_TO_SIGN_29;
  rej_sign_1!(
    rej,
    (t[W36] << SHL_TO_SIGN_4) ^ s40,
    DV_I_46_0 | DV_I_49_0 | DV_II_45_0 | DV_II_48_0
  );
  rej_sign_1!(
    rej,
    (t[W37] << SHL_TO_SIGN_4) ^ s40,
    DV_I_43_0 | DV_I_47_0 | DV_II_46_0 | DV_II_53_0 | DV_II_55_0
  );

  let s41 = t[W41] << SHL_TO_SIGN_29;
  rej_sign_1!(
    rej,
    s40 ^ s41,
    DV_I_44_0 | DV_I_47_0 | DV_I_48_0 | DV_II_46_0 | DV_II_47_0 | DV_II_56_0
  );
  rej_sign_1!(
    rej,
    (t[W38] << SHL_TO_SIGN_4) ^ s41,
    DV_I_44_0 | DV_I_48_0 | DV_II_47_0 | DV_II_54_0 | DV_II_56_0
  );

  // Format: window `W[42..=45]`.
  let s42 = t[W42] << SHL_TO_SIGN_29;
  rej_sign_1!(
    rej,
    s41 ^ s42,
    DV_I_45_0 | DV_I_48_0 | DV_I_49_0 | DV_II_47_0 | DV_II_48_0
  );
  rej_sign_1!(
    rej,
    (t[W39] << SHL_TO_SIGN_4) ^ s42,
    DV_I_43_0 | DV_I_45_0 | DV_I_49_0 | DV_II_48_0 | DV_II_55_0
  );

  let s43 = t[W43] << SHL_TO_SIGN_29;
  rej_sign_1!(
    rej,
    s42 ^ s43,
    DV_I_46_0 | DV_I_49_0 | DV_I_50_0 | DV_II_48_0 | DV_II_49_0
  );
  rej_sign_1!(
    rej,
    (t[W40] << SHL_TO_SIGN_4) ^ s43,
    DV_I_44_0 | DV_I_46_0 | DV_I_50_0 | DV_II_49_0 | DV_II_56_0
  );

  let s44 = t[W44] << SHL_TO_SIGN_29;
  rej_sign_1!(
    rej,
    s43 ^ s44,
    DV_I_47_0 | DV_I_50_0 | DV_I_51_0 | DV_II_45_0 | DV_II_49_0 | DV_II_50_0
  );
  rej_sign_1!(
    rej,
    (t[W41] << SHL_TO_SIGN_4) ^ s44,
    DV_I_43_0 | DV_I_45_0 | DV_I_47_0 | DV_I_51_0 | DV_II_45_0 | DV_II_50_0
  );

  let s45 = t[W45] << SHL_TO_SIGN_29;
  rej_sign_1!(
    rej,
    s44 ^ s45,
    DV_I_48_0 | DV_I_51_0 | DV_I_52_0 | DV_II_45_0 | DV_II_46_0 | DV_II_50_0 | DV_II_51_0
  );
  rej_sign_1!(
    rej,
    (t[W42] << SHL_TO_SIGN_4) ^ s45,
    DV_I_44_0 | DV_I_46_0 | DV_I_48_0 | DV_I_52_0 | DV_II_46_0 | DV_II_51_0
  );

  // Format: window `W[46..=49]`.
  let s46 = t[W46] << SHL_TO_SIGN_29;
  rej_sign_1!(
    rej,
    s45 ^ s46,
    DV_I_49_0 | DV_I_52_0 | DV_II_46_0 | DV_II_47_0 | DV_II_51_0 | DV_II_52_0
  );
  rej_sign_1!(rej, !(s44 ^ s46), DV_I_43_0 | DV_I_45_0 | DV_I_47_0);
  rej_sign_1!(
    rej,
    (t[W43] << SHL_TO_SIGN_4) ^ s46,
    DV_I_43_0 | DV_I_45_0 | DV_I_47_0 | DV_I_49_0 | DV_II_47_0 | DV_II_52_0
  );

  let s47 = t[W47] << SHL_TO_SIGN_29;
  rej_sign_1!(
    rej,
    s46 ^ s47,
    DV_I_43_0 | DV_I_50_0 | DV_II_47_0 | DV_II_48_0 | DV_II_52_0 | DV_II_53_0
  );
  rej_sign_1!(rej, !(s45 ^ s47), DV_I_44_0 | DV_I_46_0 | DV_I_48_0);
  rej_sign_1!(
    rej,
    (t[W44] << SHL_TO_SIGN_4) ^ s47,
    DV_I_44_0 | DV_I_46_0 | DV_I_48_0 | DV_I_50_0 | DV_II_48_0 | DV_II_53_0
  );

  let s48 = t[W48] << SHL_TO_SIGN_29;
  rej_sign_1!(
    rej,
    s47 ^ s48,
    DV_I_44_0 | DV_I_51_0 | DV_II_48_0 | DV_II_49_0 | DV_II_53_0 | DV_II_54_0
  );
  rej_sign_1!(rej, !(s46 ^ s48), DV_I_45_0 | DV_I_47_0 | DV_I_49_0);
  rej_sign_1!(
    rej,
    (t[W45] << SHL_TO_SIGN_4) ^ s48,
    DV_I_45_0 | DV_I_47_0 | DV_I_49_0 | DV_I_51_0 | DV_II_49_0 | DV_II_54_0
  );

  let s49 = t[W49] << SHL_TO_SIGN_29;
  rej_sign_1!(
    rej,
    s48 ^ s49,
    DV_I_45_0 | DV_I_52_0 | DV_II_49_0 | DV_II_50_0 | DV_II_54_0 | DV_II_55_0
  );
  rej_sign_1!(rej, !(s47 ^ s49), DV_I_46_0 | DV_I_48_0 | DV_I_50_0);
  rej_sign_1!(
    rej,
    (t[W46] << SHL_TO_SIGN_4) ^ s49,
    DV_I_46_0 | DV_I_48_0 | DV_I_50_0 | DV_I_52_0 | DV_II_50_0 | DV_II_55_0
  );

  // Format: window `W[50..=53]`.
  let s50 = t[W50] << SHL_TO_SIGN_29;
  rej_sign_1!(
    rej,
    s49 ^ s50,
    DV_I_46_0 | DV_II_45_0 | DV_II_50_0 | DV_II_51_0 | DV_II_55_0 | DV_II_56_0
  );
  rej_sign_1!(rej, !(s48 ^ s50), DV_I_47_0 | DV_I_49_0 | DV_I_51_0);
  rej_sign_1!(
    rej,
    (t[W47] << SHL_TO_SIGN_4) ^ s50,
    DV_I_47_0 | DV_I_49_0 | DV_I_51_0 | DV_II_45_0 | DV_II_51_0 | DV_II_56_0
  );

  let s51 = t[W51] << SHL_TO_SIGN_29;
  rej_sign_1!(
    rej,
    s50 ^ s51,
    DV_I_47_0 | DV_II_46_0 | DV_II_51_0 | DV_II_52_0 | DV_II_56_0
  );
  rej_sign_1!(rej, !(s49 ^ s51), DV_I_48_0 | DV_I_50_0 | DV_I_52_0);
  rej_sign_1!(
    rej,
    (t[W48] << SHL_TO_SIGN_4) ^ s51,
    DV_I_48_0 | DV_I_50_0 | DV_I_52_0 | DV_II_46_0 | DV_II_52_0
  );

  let s52 = t[W52] << SHL_TO_SIGN_29;
  rej_sign_1!(
    rej,
    s51 ^ s52,
    DV_I_48_0 | DV_II_47_0 | DV_II_52_0 | DV_II_53_0
  );
  rej_sign_1!(rej, !(s50 ^ s52), DV_I_49_0 | DV_I_51_0 | DV_II_45_0);
  rej_sign_1!(
    rej,
    (t[W49] << SHL_TO_SIGN_4) ^ s52,
    DV_I_49_0 | DV_I_51_0 | DV_II_45_0 | DV_II_47_0 | DV_II_53_0
  );

  let s53 = t[W53] << SHL_TO_SIGN_29;
  rej_sign_1!(
    rej,
    s52 ^ s53,
    DV_I_49_0 | DV_II_45_0 | DV_II_48_0 | DV_II_53_0 | DV_II_54_0
  );
  rej_sign_1!(
    rej,
    (t[W50] << SHL_TO_SIGN_4) ^ s53,
    DV_I_50_0 | DV_I_52_0 | DV_II_46_0 | DV_II_48_0 | DV_II_54_0
  );

  // Format: window `W[54..=56]`.
  let s54 = t[W54] << SHL_TO_SIGN_29;
  rej_sign_1!(
    rej,
    s53 ^ s54,
    DV_I_50_0 | DV_II_46_0 | DV_II_49_0 | DV_II_54_0 | DV_II_55_0
  );
  rej_sign_1!(rej, !(s51 ^ s54), DV_I_50_0 | DV_II_46_0 | DV_II_47_0);
  rej_sign_1!(
    rej,
    (t[W51] << SHL_TO_SIGN_4) ^ s54,
    DV_I_51_0 | DV_II_47_0 | DV_II_49_0 | DV_II_55_0
  );

  let s55 = t[W55] << SHL_TO_SIGN_29;
  rej_sign_1!(
    rej,
    s54 ^ s55,
    DV_I_51_0 | DV_II_47_0 | DV_II_50_0 | DV_II_55_0 | DV_II_56_0
  );
  rej_sign_1!(
    rej,
    (t[W52] << SHL_TO_SIGN_4) ^ s55,
    DV_I_52_0 | DV_II_48_0 | DV_II_50_0 | DV_II_56_0
  );

  let s56 = t[W56] << SHL_TO_SIGN_29;
  rej_sign_1!(
    rej,
    s55 ^ s56,
    DV_I_52_0 | DV_II_48_0 | DV_II_51_0 | DV_II_56_0
  );
  rej_sign_1!(rej, !(s53 ^ s56), DV_I_52_0 | DV_II_48_0 | DV_II_49_0);

  rej
}

/// Scalar Stage 1 `b = 2` filter over `W[35..=56]` in sliding-window order, mirroring [`stage1_b2_x4`].
#[inline(always)]
fn stage1_b2_one(t: &[u32; TAIL57_WORDS]) -> u32 {
  let mut rej = 0u32;

  // Format: early window `W[35..=40]`.
  let g36 = t[W36] << SHL_TO_SIGN_6;
  rej_sign_1!(
    rej,
    !((t[W35] << SHL_TO_SIGN_1) ^ g36),
    DV_I_46_2 | DV_I_49_2
  );

  let g37 = t[W37] << SHL_TO_SIGN_6;
  rej_sign_1!(
    rej,
    !((t[W36] << SHL_TO_SIGN_1) ^ g37),
    DV_I_47_2 | DV_I_50_2 | DV_II_46_2
  );

  let o37 = t[W37] << SHL_TO_SIGN_1;
  let g38 = t[W38] << SHL_TO_SIGN_6;
  rej_sign_1!(rej, !(o37 ^ g38), DV_I_48_2 | DV_I_51_2);
  let o37_g37 = o37 ^ g37;

  let g40 = t[W40] << SHL_TO_SIGN_6;
  rej_sign_1!(
    rej,
    !((t[W39] << SHL_TO_SIGN_1) ^ g40),
    DV_I_46_2 | DV_I_50_2 | DV_II_49_2
  );

  // Format: middle window `W[40..=45]`.
  let g41 = t[W41] << SHL_TO_SIGN_6;
  let o40 = t[W40] << SHL_TO_SIGN_1;
  rej_sign_1!(rej, !(o40 ^ g41), DV_I_47_2 | DV_I_51_2 | DV_II_50_2);
  let f_i49_lo = (o40 ^ (t[W39] << SHL_TO_SIGN_6))
    | !(((t[W42] << SHL_TO_SIGN_1) ^ (t[W50] << SHL_TO_SIGN_1))
      & ((t[W38] << SHL_TO_SIGN_1) ^ o40));

  let o41 = t[W41] << SHL_TO_SIGN_1;
  let g42 = t[W42] << SHL_TO_SIGN_6;
  rej_sign_1!(rej, o41 ^ g40, DV_I_50_2 | DV_II_49_2);
  rej_sign_1!(rej, !(o41 ^ g42), DV_I_48_2 | DV_II_46_2 | DV_II_51_2);
  rej_sign_1!(rej, g40 ^ g42, DV_I_46_2);

  let g43 = t[W43] << SHL_TO_SIGN_6;
  rej_sign_1!(rej, (t[W42] << SHL_TO_SIGN_1) ^ g41, DV_I_51_2 | DV_II_50_2);
  rej_sign_1!(rej, g41 ^ g43, DV_I_47_2);

  let o43 = t[W43] << SHL_TO_SIGN_1;
  let g44 = t[W44] << SHL_TO_SIGN_6;
  rej_sign_1!(rej, o43 ^ g42, DV_II_46_2 | DV_II_51_2);
  rej_sign_1!(rej, g42 ^ g44, DV_I_46_2 | DV_I_48_2);

  let g45 = t[W45] << SHL_TO_SIGN_6;
  rej_sign_1!(rej, g43 ^ g45, DV_I_47_2 | DV_I_49_2);
  rej_sign_1!(
    rej,
    !((t[W44] << SHL_TO_SIGN_1) ^ g45),
    DV_I_51_2 | DV_II_49_2
  );

  // Format: upper window `W[46..=51]`.
  let g46 = t[W46] << SHL_TO_SIGN_6;
  rej_sign_1!(rej, g44 ^ g46, DV_I_46_2 | DV_I_48_2 | DV_I_50_2);

  let g47 = t[W47] << SHL_TO_SIGN_6;
  let o47 = t[W47] << SHL_TO_SIGN_1;
  rej_sign_1!(rej, g45 ^ g47, DV_I_47_2 | DV_I_49_2 | DV_I_51_2);
  rej_sign_1!(rej, o47 ^ g46, DV_I_46_2 | DV_II_50_2);

  let g48 = t[W48] << SHL_TO_SIGN_6;
  let o48 = t[W48] << SHL_TO_SIGN_1;
  rej_sign_1!(rej, g46 ^ g48, DV_I_48_2 | DV_I_50_2);
  rej_sign_1!(rej, o48 ^ g47, DV_I_47_2 | DV_II_51_2);

  let g49 = t[W49] << SHL_TO_SIGN_6;
  rej_sign_1!(rej, g47 ^ g49, DV_I_49_2 | DV_I_51_2);
  rej_sign_1!(rej, (t[W49] << SHL_TO_SIGN_1) ^ g48, DV_I_48_2);

  let g50 = t[W50] << SHL_TO_SIGN_6;
  let o50 = t[W50] << SHL_TO_SIGN_1;
  rej_sign_1!(rej, f_i49_lo | (o50 ^ g49), DV_I_49_2);

  let o51 = t[W51] << SHL_TO_SIGN_1;
  rej_sign_1!(rej, (g48 ^ g50) | (o51 ^ g50), DV_I_50_2 | DV_II_46_2);
  rej_sign_1!(rej, !(o43 ^ o51), DV_I_50_2);
  rej_sign_1!(rej, !(o47 ^ o51), DV_II_46_2);

  // Format: final window `W[51..=56]`.
  let g51 = t[W51] << SHL_TO_SIGN_6;
  let o52 = t[W52] << SHL_TO_SIGN_1;
  rej_sign_1!(rej, (g49 ^ g51) | (o52 ^ g51) | o37_g37, DV_I_51_2);

  let g53 = t[W53] << SHL_TO_SIGN_6;
  let o54 = t[W54] << SHL_TO_SIGN_1;
  let o46 = t[W46] << SHL_TO_SIGN_1;
  rej_sign_1!(
    rej,
    (g51 ^ g53) | (o54 ^ g53) | (o46 ^ g45) | !(o50 ^ o54),
    DV_II_49_2
  );

  let g54 = t[W54] << SHL_TO_SIGN_6;
  let o55 = t[W55] << SHL_TO_SIGN_1;
  rej_sign_1!(
    rej,
    ((t[W52] << SHL_TO_SIGN_6) ^ g54)
      | (o55 ^ g54)
      | !((o51 ^ o55) & ((t[W45] << SHL_TO_SIGN_1) ^ o47)),
    DV_II_50_2
  );

  let g55 = t[W55] << SHL_TO_SIGN_6;
  let o56 = t[W56] << SHL_TO_SIGN_1;
  rej_sign_1!(
    rej,
    (g53 ^ g55) | (o56 ^ g55) | !((o52 ^ o56) & (o46 ^ o48)),
    DV_II_51_2
  );

  rej
}

/// Scalar `eq_same` check over compile-time indexed words for Stage 2 refinement.
#[inline(always)]
fn eq_same_w(mask: u32, left: u32, right: u32, shift: u32, bits: u32) -> u32 {
  if ((left ^ right) & 1u32.wrapping_shl(shift)) != 0 {
    mask & !bits
  } else {
    mask
  }
}

/// Scalar `ne_same` check over compile-time indexed words for Stage 2 refinement.
#[inline(always)]
fn ne_same_w(mask: u32, left: u32, right: u32, shift: u32, bits: u32) -> u32 {
  if ((left ^ right) & 1u32.wrapping_shl(shift)) == 0 {
    mask & !bits
  } else {
    mask
  }
}

/// Scalar `eq_diff` check (`shift_r >= shift_l`) over compile-time indexed words for Stage 2 refinement.
#[inline(always)]
fn eq_diff_w(mask: u32, left: u32, shift_l: u32, right: u32, shift_r: u32, bits: u32) -> u32 {
  let delta = shift_r.saturating_sub(shift_l);
  if ((left ^ right.wrapping_shr(delta)) & 1u32.wrapping_shl(shift_l)) != 0 {
    mask & !bits
  } else {
    mask
  }
}

/// Scalar `ne_diff` check (`shift_r >= shift_l`) over compile-time indexed words for Stage 2 refinement.
#[inline(always)]
fn ne_diff_w(mask: u32, left: u32, shift_l: u32, right: u32, shift_r: u32, bits: u32) -> u32 {
  let delta = shift_r.saturating_sub(shift_l);
  if ((left ^ right.wrapping_shr(delta)) & 1u32.wrapping_shl(shift_l)) == 0 {
    mask & !bits
  } else {
    mask
  }
}

/// Extracts `W[35..57]` of one surviving lane from a 4-lane tail and runs Stage 2 refinement.
#[inline(never)]
fn refine_lane_x4(mask: u32, tail: &[Quad; TAIL57_WORDS], lane: usize) -> u32 {
  let mut scalar = [0u32; TAIL57_WORDS];
  for (dst, words) in scalar.iter_mut().zip(tail.iter()) {
    *dst = words.0.get(lane).copied().unwrap_or(0);
  }
  refine_tail57(mask, &scalar)
}

/// Expands `W[57..=64]` (8 scalar words) purely from `W[41..=56]` inside `t: &[u32; 22]`.
#[inline(always)]
fn expand_hi8(t: &[u32; TAIL57_WORDS]) -> [u32; HI_WORDS] {
  // Format: `W[57..=60]` from `W[t-3] ^ W[t-8] ^ W[t-14] ^ W[t-16]` (`t - 35` indexes `t`).
  let w57 = (t[W54] ^ t[W49] ^ t[W43] ^ t[W41]).rotate_left(1);
  // Format: `W[58]`.
  let w58 = (t[W55] ^ t[W50] ^ t[W44] ^ t[W42]).rotate_left(1);
  // Format: `W[59]`.
  let w59 = (t[W56] ^ t[W51] ^ t[W45] ^ t[W43]).rotate_left(1);
  // Format: `W[60]`.
  let w60 = (w57 ^ t[W52] ^ t[W46] ^ t[W44]).rotate_left(1);
  // Format: `W[61..=64]`.
  let w61 = (w58 ^ t[W53] ^ t[W47] ^ t[W45]).rotate_left(1);
  // Format: `W[62]`.
  let w62 = (w59 ^ t[W54] ^ t[W48] ^ t[W46]).rotate_left(1);
  // Format: `W[63]`.
  let w63 = (w60 ^ t[W55] ^ t[W49] ^ t[W47]).rotate_left(1);
  // Format: `W[64]`.
  let w64 = (w61 ^ t[W56] ^ t[W50] ^ t[W48]).rotate_left(1);
  [w57, w58, w59, w60, w61, w62, w63, w64]
}

/// Guarded Stage 2 refinement over `W[35..57]`, expanding `W[57..65]` only when a surviving DV bit depends on it.
#[inline(never)]
fn refine_tail57(mut m: u32, t: &[u32; TAIL57_WORDS]) -> u32 {
  if (m & LE56_B0_ANY) != 0 {
    m = refine_le56_b0(m, t);
  }
  if (m & LE56_B2_ANY) != 0 {
    m = refine_le56_b2(m, t);
  }
  if (m & GT56_ANY) == 0 {
    return m;
  }
  let hi = expand_hi8(t);
  if (m & GT56_B0_ANY) != 0 {
    m = refine_gt56_b0(m, t, &hi);
  }
  if (m & GT56_B2_ANY) != 0 {
    m = refine_gt56_b2(m, &hi);
  }
  m
}

/// Residual `b = 0` equations reading only `W[35..=56]`.
fn refine_le56_b0(mut m: u32, t: &[u32; TAIL57_WORDS]) -> u32 {
  // Format: multi-DV residual `b = 0` equations over `W[35..=56]` (`tools/data/3565`).
  m = ne_same_w(m, t[W40], t[W42], BIT_4, DV_I_44_0 | DV_I_46_0 | DV_II_56_0);
  // Format: `ne_same(39, 41, 4)`.
  m = ne_same_w(m, t[W39], t[W41], BIT_4, DV_I_43_0 | DV_I_45_0 | DV_II_55_0);
  // Format: `ne_same(38, 40, 4)`.
  m = ne_same_w(
    m,
    t[W38],
    t[W40],
    BIT_4,
    DV_I_44_0 | DV_II_54_0 | DV_II_56_0,
  );
  // Format: `ne_same(37, 39, 4)`.
  m = ne_same_w(
    m,
    t[W37],
    t[W39],
    BIT_4,
    DV_I_43_0 | DV_II_53_0 | DV_II_55_0,
  );
  // Format: two-DV residual `b = 0` equations over `W[35..=56]`.
  m = ne_same_w(m, t[W48], t[W55], BIT_29, DV_I_51_0 | DV_I_52_0);
  // Format: `ne_same(36, 38, 4)`.
  m = ne_same_w(m, t[W36], t[W38], BIT_4, DV_II_52_0 | DV_II_54_0);
  // Format: `eq_diff(53, BIT_4, 56, 29)`.
  m = eq_diff_w(m, t[W53], BIT_4, t[W56], BIT_29, DV_II_49_0 | DV_II_51_0);
  // Format: `eq_diff(39, BIT_4, 43, 29)`.
  m = eq_diff_w(m, t[W39], BIT_4, t[W43], BIT_29, DV_I_52_0 | DV_II_51_0);
  // Format: `eq_diff(38, BIT_4, 42, 29)`.
  m = eq_diff_w(m, t[W38], BIT_4, t[W42], BIT_29, DV_I_51_0 | DV_II_50_0);
  // Format: `eq_diff(37, BIT_4, 41, 29)`.
  m = eq_diff_w(m, t[W37], BIT_4, t[W41], BIT_29, DV_I_50_0 | DV_II_49_0);
  // Format: `eq_diff(35, BIT_3, 39, 28)`.
  m = eq_diff_w(m, t[W35], BIT_3, t[W39], BIT_28, DV_I_51_0 | DV_II_47_0);

  if (m & LE56_B0_SINGLE_I) != 0 {
    // Format: single-DV type-I `b = 0` equations over `W[36..=39]`.
    m = ne_same_w(m, t[W36], t[W37], BIT_4, DV_I_50_0);
    m = ne_same_w(m, t[W37], t[W38], BIT_4, DV_I_51_0);
    m = ne_same_w(m, t[W38], t[W39], BIT_4, DV_I_52_0);
  }
  if (m & LE56_B0_SINGLE_II) != 0 {
    m = refine_le56_b0_single_ii(m, t);
  }
  m
}

/// Residual single-DV type-II `b = 0` equations reading only `W[35..=48]`.
fn refine_le56_b0_single_ii(mut m: u32, t: &[u32; TAIL57_WORDS]) -> u32 {
  // Format: `DV_II_48_0` equations (`W[35..=40]`).
  m = eq_diff_w(m, t[W36], BIT_3, t[W40], BIT_28, DV_II_48_0);
  m = ne_diff_w(m, t[W40], BIT_28, t[W35], BIT_30, DV_II_48_0);
  // Format: `DV_II_49_0` equations (`W[36..=41]`).
  m = eq_diff_w(m, t[W37], BIT_3, t[W41], BIT_28, DV_II_49_0);
  m = ne_diff_w(m, t[W41], BIT_28, t[W36], BIT_30, DV_II_49_0);
  // Format: `DV_II_50_0` equations (`W[37..=42]`).
  m = eq_diff_w(m, t[W38], BIT_3, t[W42], BIT_28, DV_II_50_0);
  m = ne_diff_w(m, t[W42], BIT_28, t[W37], BIT_30, DV_II_50_0);
  // Format: `DV_II_51_0` equations (`W[38..=43]`).
  m = eq_diff_w(m, t[W39], BIT_3, t[W43], BIT_28, DV_II_51_0);
  m = ne_diff_w(m, t[W43], BIT_28, t[W38], BIT_30, DV_II_51_0);
  // Format: `DV_II_52_0` equations (`W[39..=44]`).
  m = eq_diff_w(m, t[W40], BIT_3, t[W44], BIT_28, DV_II_52_0);
  m = eq_diff_w(m, t[W40], BIT_4, t[W44], BIT_29, DV_II_52_0);
  m = ne_diff_w(m, t[W44], BIT_28, t[W39], BIT_30, DV_II_52_0);
  // Format: `DV_II_53_0` equations (`W[41..=45]`).
  m = eq_diff_w(m, t[W41], BIT_3, t[W45], BIT_28, DV_II_53_0);
  m = eq_diff_w(m, t[W41], BIT_4, t[W45], BIT_29, DV_II_53_0);
  // Format: `DV_II_54_0` equations (`W[42..=46]`).
  m = eq_diff_w(m, t[W42], BIT_3, t[W46], BIT_28, DV_II_54_0);
  m = eq_diff_w(m, t[W42], BIT_4, t[W46], BIT_29, DV_II_54_0);
  // Format: `DV_II_55_0` equations (`W[43..=47]`).
  m = eq_diff_w(m, t[W43], BIT_3, t[W47], BIT_28, DV_II_55_0);
  m = eq_diff_w(m, t[W43], BIT_4, t[W47], BIT_29, DV_II_55_0);
  // Format: `DV_II_56_0` equations (`W[44..=48]`).
  m = eq_diff_w(m, t[W44], BIT_3, t[W48], BIT_28, DV_II_56_0);
  eq_diff_w(m, t[W44], BIT_4, t[W48], BIT_29, DV_II_56_0)
}

/// Residual `b = 2` equations reading only `W[35..=43]` (shifts 5/30 and 0/30).
fn refine_le56_b2(mut m: u32, t: &[u32; TAIL57_WORDS]) -> u32 {
  // Format: residual `b = 2` shift `(5, 30)` and `(0, 30)` equations (`tools/data/3565`).
  m = eq_diff_w(m, t[W35], BIT_5, t[W39], BIT_30, DV_I_51_2);
  m = eq_diff_w(m, t[W37], BIT_5, t[W41], BIT_30, DV_II_49_2);
  m = ne_diff_w(m, t[W36], BIT_0, t[W41], BIT_30, DV_II_49_2);
  // Format: `DV_II_50_2` and `DV_II_51_2` shift `(5, 30)` and `(0, 30)` equations.
  m = eq_diff_w(m, t[W38], BIT_5, t[W42], BIT_30, DV_II_50_2);
  m = ne_diff_w(m, t[W37], BIT_0, t[W42], BIT_30, DV_II_50_2);
  m = eq_diff_w(m, t[W39], BIT_5, t[W43], BIT_30, DV_II_51_2);
  ne_diff_w(m, t[W38], BIT_0, t[W43], BIT_30, DV_II_51_2)
}

/// Residual `b = 0` equations reading `W[57..=64]` (`hi[0..8]` holds `W[57..=64]`).
fn refine_gt56_b0(mut m: u32, t: &[u32; TAIL57_WORDS], hi: &[u32; HI_WORDS]) -> u32 {
  // Format: `hi[0..8]` = `W[57..=64]`; `t[54..=56]` = `W[54..=56]`.
  let [w57, w58, w59, w60, w61, w62, w63, w64] = *hi;
  let w54 = t[W54];
  let w55 = t[W55];
  let w56 = t[W56];

  // Format: multi-DV `b = 0` equations touching `W[57..=64]` (`tools/data/3565`).
  m = eq_same_w(m, w58, w59, BIT_29, DV_II_51_0 | DV_II_54_0);
  m = eq_same_w(m, w57, w58, BIT_29, DV_II_50_0 | DV_II_53_0);
  m = ne_same_w(m, w56, w59, BIT_29, DV_II_51_0 | DV_II_52_0);
  m = eq_same_w(m, w56, w57, BIT_29, DV_II_49_0 | DV_II_52_0);
  // Format: `ne_diff` multi-DV equations touching `W[60..=64]`.
  m = ne_diff_w(m, w63, BIT_0, w64, BIT_5, DV_I_48_0 | DV_II_48_0);
  m = ne_diff_w(m, w63, BIT_1, w64, BIT_6, DV_I_45_0 | DV_II_45_0);
  m = ne_diff_w(m, w62, BIT_0, w63, BIT_5, DV_I_47_0 | DV_II_47_0);
  m = ne_diff_w(m, w61, BIT_0, w62, BIT_5, DV_I_46_0 | DV_II_46_0);
  // Format: `ne_diff` / `eq_diff` multi-DV equations touching `W[57..=61]`.
  m = ne_diff_w(m, w60, BIT_0, w61, BIT_5, DV_I_45_0 | DV_II_45_0);
  m = eq_diff_w(m, w56, BIT_4, w59, BIT_29, DV_II_52_0 | DV_II_54_0);
  m = eq_diff_w(m, w55, BIT_4, w58, BIT_29, DV_II_51_0 | DV_II_53_0);
  m = eq_diff_w(m, w54, BIT_4, w57, BIT_29, DV_II_50_0 | DV_II_52_0);

  // Format: single-DV type-I `b = 0` equations touching `W[58..=64]`.
  m = ne_diff_w(m, w61, BIT_1, w62, BIT_6, DV_I_43_0);
  m = eq_diff_w(m, w59, BIT_5, w63, BIT_30, DV_I_43_0);
  m = ne_diff_w(m, w58, BIT_0, w63, BIT_30, DV_I_43_0);
  m = ne_diff_w(m, w62, BIT_1, w63, BIT_6, DV_I_44_0);
  // Format: `DV_I_44_0` equations touching `W[59..=64]`.
  m = eq_diff_w(m, w60, BIT_5, w64, BIT_30, DV_I_44_0);
  m = ne_diff_w(m, w59, BIT_0, w64, BIT_30, DV_I_44_0);

  // Format: single-DV type-II `b = 0` equations touching `W[57..=64]`.
  m = ne_same_w(m, w55, w58, BIT_29, DV_II_50_0);
  m = eq_same_w(m, w59, w60, BIT_29, DV_II_52_0);
  m = ne_same_w(m, w58, w61, BIT_29, DV_II_53_0);
  m = eq_diff_w(m, w57, BIT_4, w61, BIT_29, DV_II_53_0);
  // Format: `DV_II_54_0..=DV_II_56_0` equations touching `W[57..=64]`.
  m = eq_diff_w(m, w58, BIT_4, w62, BIT_29, DV_II_54_0);
  m = eq_diff_w(m, w59, BIT_4, w63, BIT_29, DV_II_55_0);
  m = eq_diff_w(m, w57, BIT_4, w59, BIT_29, DV_II_55_0);
  eq_diff_w(m, w60, BIT_4, w64, BIT_29, DV_II_56_0)
}

/// Residual `b = 2` equations reading `W[61..=64]` (`hi[4..8]` holds `W[61..=64]`).
fn refine_gt56_b2(mut m: u32, hi: &[u32; HI_WORDS]) -> u32 {
  // Format: `hi[4..8]` = `W[61..=64]`, three `ne_diff(2, 7)` equations (`tools/data/3565`).
  let [_, _, _, _, w61, w62, w63, w64] = *hi;
  m = ne_diff_w(m, w61, BIT_2, w62, BIT_7, DV_I_46_2 | DV_II_46_2);
  m = ne_diff_w(m, w63, BIT_2, w64, BIT_7, DV_I_48_2);
  ne_diff_w(m, w62, BIT_2, w63, BIT_7, DV_I_47_2)
}
