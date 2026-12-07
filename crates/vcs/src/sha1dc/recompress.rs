//! Single-block SHA-1 compression with round-58/65 capture and Marc Stevens recompression (§4.17.2, §4.17.3; A-949).
//!
//! Invoked only on the 4.74% of uniform random 64-byte blocks where [`super::ubc`] returns a non-zero
//! disturbance-vector mask. Uses canonical FIPS 180-4 round state `[a, b, c, d, e]` for both forward compression and
//! Stevens's backward/forward recompression from `T58` or `T65`, and compresses the 32 Stevens disturbance-vector
//! `dm[80]` tables (10 KiB in `sha1-checked`) into four shifted base tables (1.4 KiB total, L1-resident) verified
//! bit-for-bit identical against the in-tree reference oracle.
//!
//! Translates the disturbance-vector tables and recompression algorithm from `cr-marcstevens/sha1collisiondetection`
//! (`lib/sha1.c`, `lib/ubc_check.c`):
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

use super::{BLOCK_LEN, State};

/// Format: SHA-1 round count and expanded message-schedule length (FIPS 180-4 §6.1.2).
const SCHEDULE_LEN: usize = 80;

/// Format: left rotation of `a` in each SHA-1 round step (FIPS 180-4 §6.1.2).
const ROT_A: u32 = 5;

/// Format: left rotation of `b` in each SHA-1 round step (FIPS 180-4 §6.1.2).
const ROT_B: u32 = 30;

/// Format: SHA-1 round 1 constant `K_0` (`0..20`, FIPS 180-4 §4.2.1).
const K0: u32 = 0x5a82_7999;

/// Format: SHA-1 round 2 constant `K_1` (`20..40`, FIPS 180-4 §4.2.1).
const K1: u32 = 0x6ed9_eba1;

/// Format: SHA-1 round 3 constant `K_2` (`40..60`, FIPS 180-4 §4.2.1).
const K2: u32 = 0x8f1b_bcdc;

/// Format: SHA-1 round 4 constant `K_3` (`60..80`, FIPS 180-4 §4.2.1).
const K3: u32 = 0xca62_c1d6;

/// Which intermediate step a disturbance vector recompresses from.
#[derive(Clone, Copy)]
enum TestStep {
  T58,
  T65,
}

/// Which of the four shifted base arrays holds a disturbance vector's 80-word XOR difference.
#[derive(Clone, Copy)]
enum Group {
  G1_0,
  G1_2,
  G2_0,
  G2_2,
}

/// Descriptor for one of Marc Stevens's 32 SHA-1 disturbance vectors (indexed by `ubc_mask` bit `0..32`).
#[derive(Clone, Copy)]
struct Dv {
  group: Group,
  offset: usize,
  test_step: TestStep,
}

impl Dv {
  /// Returns the exact 80-word XOR difference `dm` for this disturbance vector, verified in-bounds at compile time.
  #[inline]
  const fn dm_words(self) -> Option<&'static [u32; SCHEDULE_LEN]> {
    let base: &'static [u32] = match self.group {
      Group::G1_0 => &DM_1_0,
      Group::G1_2 => &DM_1_2,
      Group::G2_0 => &DM_2_0,
      Group::G2_2 => &DM_2_2,
    };
    let Some((_, tail)) = base.split_at_checked(self.offset) else {
      return None;
    };
    tail.first_chunk::<SCHEDULE_LEN>()
  }
}

/// Compresses one 64-byte block into `ihv` using canonical scalar FIPS 180-4 SHA-1 (used by the paired Miri path
/// where hardware crypto intrinsics are unsupported, and verified against hardware compression in tests).
#[cfg(any(miri, test))]
pub(super) fn compress_block(ihv: &mut State, block: &[u8; BLOCK_LEN]) {
  let w = expand_80(block);
  let _ = compress_with_states(ihv, &w);
}

/// Compresses `block` into `ihv` while capturing round-58 and round-65 states, then runs Marc Stevens's
/// recompression check for every disturbance-vector bit set in `ubc_mask`. Returns `true` if a collision attack
/// matches `ihv`.
pub(super) fn compress_and_check(ihv: &mut State, block: &[u8; BLOCK_LEN], ubc_mask: u32) -> bool {
  let w = expand_80(block);
  compress_and_check_schedule(ihv, &w, ubc_mask)
}

/// Compresses an already-expanded 80-word schedule `w` into `ihv` and runs Stevens recompression for every set DV bit.
#[inline(always)]
fn compress_and_check_schedule(ihv: &mut State, w: &[u32; SCHEDULE_LEN], ubc_mask: u32) -> bool {
  let (state_58, state_65) = compress_with_states(ihv, w);
  let mut remaining = ubc_mask;
  while remaining != 0 {
    let bit = remaining.trailing_zeros();
    remaining &= remaining.wrapping_sub(1);
    let Some(&dv) = usize::try_from(bit).ok().and_then(|index| DVS.get(index)) else {
      continue;
    };
    let Some(dm) = dv.dm_words() else {
      continue;
    };
    let candidate = match dv.test_step {
      TestStep::T58 => recompress_58(&state_58, w, dm),
      TestStep::T65 => recompress_65(&state_65, w, dm),
    };
    #[cfg(test)]
    record_dv_candidate(bit, candidate);
    if candidate == *ihv {
      return true;
    }
  }
  false
}

/// Test accessor exposing the exact 80-word XOR difference `dm` and test step (`58` or `65`) for `DVS[bit]`.
#[cfg(test)]
pub(super) fn dv_entry(bit: usize) -> Option<(&'static [u32; SCHEDULE_LEN], u32)> {
  let dv = *DVS.get(bit)?;
  let dm = dv.dm_words()?;
  // Format: Marc Stevens disturbance-vector test step numbers (58 and 65).
  let step = match dv.test_step {
    TestStep::T58 => 58,
    TestStep::T65 => 65,
  };
  Some((dm, step))
}

/// Test probe verifying that unperturbed `recompress_58` and `recompress_65` both rebuild the post-compression state.
#[cfg(test)]
pub(super) fn probe_unperturbed_recompress(
  mut ihv: State,
  block: &[u8; BLOCK_LEN],
) -> (State, State, State) {
  let w = expand_80(block);
  let zero_dm = [0u32; SCHEDULE_LEN];
  let (state_58, state_65) = compress_with_states(&mut ihv, &w);
  (
    ihv,
    recompress_58(&state_58, &w, &zero_dm),
    recompress_65(&state_65, &w, &zero_dm),
  )
}

#[cfg(test)]
std::thread_local! {
  /// Test-only observer collecting `(bit, candidate)` pairs evaluated inside [`compress_and_check`].
  static DV_OBSERVER: core::cell::RefCell<Option<Vec<(u32, State)>>> =
    const { core::cell::RefCell::new(None) };
}

/// Records one `(bit, candidate)` evaluation inside [`compress_and_check`] when a test observer is active.
#[cfg(test)]
fn record_dv_candidate(bit: u32, candidate: State) {
  DV_OBSERVER.with(|slot| {
    if let Some(log) = slot.borrow_mut().as_mut() {
      log.push((bit, candidate));
    }
  });
}

/// Runs `f` while recording every `(bit, candidate)` pair evaluated inside [`compress_and_check`], clearing the
/// thread-local observer on exit or unwind.
#[cfg(test)]
pub(super) fn observe_dv_checks<R>(f: impl FnOnce() -> R) -> (R, Vec<(u32, State)>) {
  struct ResetObserver;
  impl Drop for ResetObserver {
    fn drop(&mut self) {
      DV_OBSERVER.with(|slot| {
        *slot.borrow_mut() = None;
      });
    }
  }
  DV_OBSERVER.with(|slot| {
    *slot.borrow_mut() = Some(Vec::new());
  });
  let _guard = ResetObserver;
  let result = f();
  let observed = DV_OBSERVER.with(|slot| slot.borrow_mut().take().unwrap_or_default());
  (result, observed)
}

/// Reads a big-endian `u32` at compile-time byte offset `$off` from a 64-byte block with zero bounds checks.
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

/// Scalar `W[t]` expansion step for `16 <= t < 32` (FIPS 180-4 §6.1.2).
macro_rules! step_rotl1 {
  ($w:expr, $t:expr) => {
    ($w[$t - 3] ^ $w[$t - 8] ^ $w[$t - 14] ^ $w[$t - 16]).rotate_left(1)
  };
}

/// Macro computing four consecutive schedule words `W[$t..$t+4]` (`$t >= 32`) via the 4-wide SHA-1 linear identity
/// `W[i] = (W[i-6] ^ W[i-16] ^ W[i-28] ^ W[i-32]).rotate_left(2)` with compile-time indices so LLVM eliminates every
/// bounds check and auto-vectorizes each quad into NEON `eor3` + `shl`/`usra`.
macro_rules! fill_quad_rotl2 {
  ($w:expr, $t:expr) => {{
    let a = [$w[$t - 6], $w[$t - 5], $w[$t - 4], $w[$t - 3]];
    let b = [$w[$t - 16], $w[$t - 15], $w[$t - 14], $w[$t - 13]];
    let c = [$w[$t - 28], $w[$t - 27], $w[$t - 26], $w[$t - 25]];
    let d = [$w[$t - 32], $w[$t - 31], $w[$t - 30], $w[$t - 29]];
    $w[$t] = (a[0] ^ b[0] ^ c[0] ^ d[0]).rotate_left(2);
    $w[$t + 1] = (a[1] ^ b[1] ^ c[1] ^ d[1]).rotate_left(2);
    $w[$t + 2] = (a[2] ^ b[2] ^ c[2] ^ d[2]).rotate_left(2);
    $w[$t + 3] = (a[3] ^ b[3] ^ c[3] ^ d[3]).rotate_left(2);
  }};
}

/// Expands one 64-byte big-endian block into the full 80-word SHA-1 schedule using 4-wide `rotl2` for `W[32..80]`.
fn expand_80(block: &[u8; BLOCK_LEN]) -> [u32; SCHEDULE_LEN] {
  let mut w = [0u32; SCHEDULE_LEN];
  // Format: 16 big-endian input words at 4-byte offsets (`0..=60`).
  w[0] = load_be!(block, 0);
  w[1] = load_be!(block, 4);
  w[2] = load_be!(block, 8);
  w[3] = load_be!(block, 12);
  // Format: input words `W[4..8]` (offsets `16..=28`).
  w[4] = load_be!(block, 16);
  w[5] = load_be!(block, 20);
  w[6] = load_be!(block, 24);
  w[7] = load_be!(block, 28);
  // Format: input words `W[8..12]` (offsets `32..=44`).
  w[8] = load_be!(block, 32);
  w[9] = load_be!(block, 36);
  w[10] = load_be!(block, 40);
  w[11] = load_be!(block, 44);
  // Format: input words `W[12..16]` (offsets `48..=60`).
  w[12] = load_be!(block, 48);
  w[13] = load_be!(block, 52);
  w[14] = load_be!(block, 56);
  w[15] = load_be!(block, 60);

  // Format: scalar schedule steps `W[16..32]` (FIPS 180-4 §6.1.2).
  w[16] = step_rotl1!(w, 16);
  w[17] = step_rotl1!(w, 17);
  w[18] = step_rotl1!(w, 18);
  w[19] = step_rotl1!(w, 19);
  // Format: `W[20..24]`.
  w[20] = step_rotl1!(w, 20);
  w[21] = step_rotl1!(w, 21);
  w[22] = step_rotl1!(w, 22);
  w[23] = step_rotl1!(w, 23);
  // Format: `W[24..28]`.
  w[24] = step_rotl1!(w, 24);
  w[25] = step_rotl1!(w, 25);
  w[26] = step_rotl1!(w, 26);
  w[27] = step_rotl1!(w, 27);
  // Format: `W[28..32]`.
  w[28] = step_rotl1!(w, 28);
  w[29] = step_rotl1!(w, 29);
  w[30] = step_rotl1!(w, 30);
  w[31] = step_rotl1!(w, 31);

  // Format: 4-wide `rotl2` schedule expansion `W[32..80]` (12 quads).
  fill_quad_rotl2!(w, 32);
  fill_quad_rotl2!(w, 36);
  fill_quad_rotl2!(w, 40);
  fill_quad_rotl2!(w, 44);
  // Format: `W[48..64]`.
  fill_quad_rotl2!(w, 48);
  fill_quad_rotl2!(w, 52);
  fill_quad_rotl2!(w, 56);
  fill_quad_rotl2!(w, 60);
  // Format: `W[64..80]`.
  fill_quad_rotl2!(w, 64);
  fill_quad_rotl2!(w, 68);
  fill_quad_rotl2!(w, 72);
  fill_quad_rotl2!(w, 76);
  w
}

/// SHA-1 round 1 boolean function `Ch(b, c, d)` (FIPS 180-4 §4.1.1); depth 2 after `b` arrives.
#[inline(always)]
fn f1(b: u32, c: u32, d: u32) -> u32 {
  (b & c) | (!b & d)
}

/// SHA-1 rounds 2 and 4 boolean function `Parity(b, c, d)` (FIPS 180-4 §4.1.1); depth 1 after `b` arrives.
#[inline(always)]
fn f2(b: u32, c: u32, d: u32) -> u32 {
  b ^ (c ^ d)
}

/// SHA-1 round 3 boolean function `Maj(b, c, d)` (FIPS 180-4 §4.1.1); depth 2 after `b` arrives.
#[inline(always)]
fn f3(b: u32, c: u32, d: u32) -> u32 {
  (b & (c | d)) | (c & d)
}

/// Single forward SHA-1 round updating `$e` in place with minimum 2-cycle critical path on `$a`.
macro_rules! fwd_step {
  ($a:ident, $b:ident, $c:ident, $d:ident, $e:ident, $f:ident, $k:expr, $word:expr) => {
    $e = $e
      .wrapping_add($word)
      .wrapping_add($k)
      .wrapping_add($f($b, $c, $d))
      .wrapping_add($a.rotate_left(ROT_A));
    $b = $b.rotate_left(ROT_B);
  };
}

/// Five consecutive forward SHA-1 rounds (`w[$base..$base+5]`) with zero state-register copies.
macro_rules! fwd_5_at {
  ($a:ident, $b:ident, $c:ident, $d:ident, $e:ident, $f:ident, $k:expr, $w:expr, $base:expr) => {
    fwd_step!($a, $b, $c, $d, $e, $f, $k, $w[$base]);
    fwd_step!($e, $a, $b, $c, $d, $f, $k, $w[$base + 1]);
    fwd_step!($d, $e, $a, $b, $c, $f, $k, $w[$base + 2]);
    // Format: FIPS 180-4 5-round group offsets `+ 3` and `+ 4`.
    fwd_step!($c, $d, $e, $a, $b, $f, $k, $w[$base + 3]);
    fwd_step!($b, $c, $d, $e, $a, $f, $k, $w[$base + 4]);
  };
}

/// Five consecutive forward SHA-1 rounds under perturbed words `w[i] ^ dm[i]` (`i = $base..$base+5`).
macro_rules! fwd_5_xor {
  ($a:ident, $b:ident, $c:ident, $d:ident, $e:ident, $f:ident, $k:expr, $w:expr, $dm:expr, $base:expr) => {
    fwd_step!($a, $b, $c, $d, $e, $f, $k, $w[$base] ^ $dm[$base]);
    fwd_step!($e, $a, $b, $c, $d, $f, $k, $w[$base + 1] ^ $dm[$base + 1]);
    fwd_step!($d, $e, $a, $b, $c, $f, $k, $w[$base + 2] ^ $dm[$base + 2]);
    // Format: FIPS 180-4 5-round group offsets `+ 3` and `+ 4`.
    fwd_step!($c, $d, $e, $a, $b, $f, $k, $w[$base + 3] ^ $dm[$base + 3]);
    fwd_step!($b, $c, $d, $e, $a, $f, $k, $w[$base + 4] ^ $dm[$base + 4]);
  };
}

/// Single backward SHA-1 round reversing `[a_next, prev_a, b_rot, prev_c, prev_d]` into `[prev_a, prev_b, prev_c, prev_d, prev_e]`.
macro_rules! back_step {
  ($an:ident, $pa:ident, $br:ident, $pc:ident, $pd:ident, $f:ident, $k:expr, $word:expr) => {
    $br = $br.rotate_right(ROT_B);
    $an = $an.wrapping_sub(
      $word
        .wrapping_add($k)
        .wrapping_add($f($br, $pc, $pd))
        .wrapping_add($pa.rotate_left(ROT_A)),
    );
  };
}

/// Five consecutive backward SHA-1 rounds under perturbed words `w[i] ^ dm[i]` (`i = $base+4` down to `$base`).
macro_rules! back_5_xor {
  ($a:ident, $b:ident, $c:ident, $d:ident, $e:ident, $f:ident, $k:expr, $w:expr, $dm:expr, $base:expr) => {
    // Format: FIPS 180-4 5-round backward group offsets `+ 4` down to `+ 0`.
    back_step!($a, $b, $c, $d, $e, $f, $k, $w[$base + 4] ^ $dm[$base + 4]);
    back_step!($b, $c, $d, $e, $a, $f, $k, $w[$base + 3] ^ $dm[$base + 3]);
    back_step!($c, $d, $e, $a, $b, $f, $k, $w[$base + 2] ^ $dm[$base + 2]);
    back_step!($d, $e, $a, $b, $c, $f, $k, $w[$base + 1] ^ $dm[$base + 1]);
    back_step!($e, $a, $b, $c, $d, $f, $k, $w[$base] ^ $dm[$base]);
  };
}

/// Adds two 5-word SHA-1 chaining states modulo `2^32`.
#[inline(always)]
fn add_state(left: State, right: State) -> State {
  let [a0, b0, c0, d0, e0] = left;
  let [a1, b1, c1, d1, e1] = right;
  [
    a0.wrapping_add(a1),
    b0.wrapping_add(b1),
    c0.wrapping_add(c1),
    d0.wrapping_add(d1),
    e0.wrapping_add(e1),
  ]
}

/// Runs forward SHA-1 compression on `w` (unrolled in 5-round register-rotation groups with zero bounds checks),
/// updating `ihv` and returning canonical states at steps 58 and 65.
fn compress_with_states(ihv: &mut State, w: &[u32; SCHEDULE_LEN]) -> (State, State) {
  let [mut a, mut b, mut c, mut d, mut e] = *ihv;

  // Format: FIPS 180-4 round 1 (`0..20`).
  fwd_5_at!(a, b, c, d, e, f1, K0, w, 0);
  fwd_5_at!(a, b, c, d, e, f1, K0, w, 5);
  fwd_5_at!(a, b, c, d, e, f1, K0, w, 10);
  fwd_5_at!(a, b, c, d, e, f1, K0, w, 15);

  // Format: FIPS 180-4 round 2 (`20..40`).
  fwd_5_at!(a, b, c, d, e, f2, K1, w, 20);
  fwd_5_at!(a, b, c, d, e, f2, K1, w, 25);
  fwd_5_at!(a, b, c, d, e, f2, K1, w, 30);
  fwd_5_at!(a, b, c, d, e, f2, K1, w, 35);

  // Format: FIPS 180-4 round 3 (`40..55`).
  fwd_5_at!(a, b, c, d, e, f3, K2, w, 40);
  fwd_5_at!(a, b, c, d, e, f3, K2, w, 45);
  fwd_5_at!(a, b, c, d, e, f3, K2, w, 50);

  // Format: FIPS 180-4 round 3 (`55..60`), capturing Stevens `state_58` after round 57.
  fwd_step!(a, b, c, d, e, f3, K2, w[55]);
  fwd_step!(e, a, b, c, d, f3, K2, w[56]);
  fwd_step!(d, e, a, b, c, f3, K2, w[57]);
  let state_58 = [c, d, e, a, b];
  // Format: rounds `58..60`.
  fwd_step!(c, d, e, a, b, f3, K2, w[58]);
  fwd_step!(b, c, d, e, a, f3, K2, w[59]);

  // Format: FIPS 180-4 round 4 (`60..80`), capturing Stevens `state_65` after round 64.
  fwd_5_at!(a, b, c, d, e, f2, K3, w, 60);
  let state_65 = [a, b, c, d, e];
  fwd_5_at!(a, b, c, d, e, f2, K3, w, 65);
  fwd_5_at!(a, b, c, d, e, f2, K3, w, 70);
  // Format: final 5 rounds (`75..80`).
  fwd_5_at!(a, b, c, d, e, f2, K3, w, 75);

  *ihv = add_state(*ihv, [a, b, c, d, e]);
  (state_58, state_65)
}

/// Recompresses backward from step 58 to 0 and forward from step 58 to 80 under `w ^ dm`, interleaving the 22
/// independent forward rounds with the first 23 backward rounds so superscalar cores execute both chains in parallel.
fn recompress_58(state_58: &State, w: &[u32; SCHEDULE_LEN], dm: &[u32; SCHEDULE_LEN]) -> State {
  let [mut ba, mut bb, mut bc, mut bd, mut be] = *state_58;
  let [mut fa, mut fb, fc, mut fd, mut fe] = *state_58;

  // Format: align `fwd` (`58..60`) and `back` (`57..=55`) onto 5-round boundaries in parallel.
  fwd_step!(fa, fb, fc, fd, fe, f3, K2, w[58] ^ dm[58]);
  back_step!(ba, bb, bc, bd, be, f3, K2, w[57] ^ dm[57]);
  fwd_step!(fe, fa, fb, fc, fd, f3, K2, w[59] ^ dm[59]);
  back_step!(bb, bc, bd, be, ba, f3, K2, w[56] ^ dm[56]);
  // Format: backward round `55`.
  back_step!(bc, bd, be, ba, bb, f3, K2, w[55] ^ dm[55]);

  let (mut fa, mut fb, mut fc, mut fd, mut fe) = (fd, fe, fa, fb, fc);
  let (mut ba, mut bb, mut bc, mut bd, mut be) = (bd, be, ba, bb, bc);

  // Format: interleave `fwd` (`60..70`) with `back` (`54..=45`).
  fwd_5_xor!(fa, fb, fc, fd, fe, f2, K3, w, dm, 60);
  back_5_xor!(ba, bb, bc, bd, be, f3, K2, w, dm, 50);
  fwd_5_xor!(fa, fb, fc, fd, fe, f2, K3, w, dm, 65);
  back_5_xor!(ba, bb, bc, bd, be, f3, K2, w, dm, 45);
  // Format: interleave `fwd` (`70..80`) with `back` (`44..=35`).
  fwd_5_xor!(fa, fb, fc, fd, fe, f2, K3, w, dm, 70);
  back_5_xor!(ba, bb, bc, bd, be, f3, K2, w, dm, 40);
  fwd_5_xor!(fa, fb, fc, fd, fe, f2, K3, w, dm, 75);
  back_5_xor!(ba, bb, bc, bd, be, f2, K1, w, dm, 35);

  // Format: remaining backward round 2 (`34..=20`) and round 1 (`19..=0`).
  back_5_xor!(ba, bb, bc, bd, be, f2, K1, w, dm, 30);
  back_5_xor!(ba, bb, bc, bd, be, f2, K1, w, dm, 25);
  back_5_xor!(ba, bb, bc, bd, be, f2, K1, w, dm, 20);
  back_5_xor!(ba, bb, bc, bd, be, f1, K0, w, dm, 15);
  // Format: backward round 1 (`14..=0`).
  back_5_xor!(ba, bb, bc, bd, be, f1, K0, w, dm, 10);
  back_5_xor!(ba, bb, bc, bd, be, f1, K0, w, dm, 5);
  back_5_xor!(ba, bb, bc, bd, be, f1, K0, w, dm, 0);

  add_state([ba, bb, bc, bd, be], [fa, fb, fc, fd, fe])
}

/// Recompresses backward from step 65 to 0 and forward from step 65 to 80 under `w ^ dm`, interleaving the 15
/// independent forward rounds with the first 15 backward rounds in 5-round register-rotation blocks.
fn recompress_65(state_65: &State, w: &[u32; SCHEDULE_LEN], dm: &[u32; SCHEDULE_LEN]) -> State {
  let [mut ba, mut bb, mut bc, mut bd, mut be] = *state_65;
  let [mut fa, mut fb, mut fc, mut fd, mut fe] = *state_65;

  // Format: interleave `fwd` (`65..75`) with `back` (`64..=55`).
  fwd_5_xor!(fa, fb, fc, fd, fe, f2, K3, w, dm, 65);
  back_5_xor!(ba, bb, bc, bd, be, f2, K3, w, dm, 60);
  fwd_5_xor!(fa, fb, fc, fd, fe, f2, K3, w, dm, 70);
  back_5_xor!(ba, bb, bc, bd, be, f3, K2, w, dm, 55);
  // Format: interleave `fwd` (`75..80`) with `back` (`54..=45`).
  fwd_5_xor!(fa, fb, fc, fd, fe, f2, K3, w, dm, 75);
  back_5_xor!(ba, bb, bc, bd, be, f3, K2, w, dm, 50);
  back_5_xor!(ba, bb, bc, bd, be, f3, K2, w, dm, 45);
  back_5_xor!(ba, bb, bc, bd, be, f3, K2, w, dm, 40);

  // Format: remaining backward round 2 (`39..=20`).
  back_5_xor!(ba, bb, bc, bd, be, f2, K1, w, dm, 35);
  back_5_xor!(ba, bb, bc, bd, be, f2, K1, w, dm, 30);
  back_5_xor!(ba, bb, bc, bd, be, f2, K1, w, dm, 25);
  back_5_xor!(ba, bb, bc, bd, be, f2, K1, w, dm, 20);

  // Format: remaining backward round 1 (`19..=0`).
  back_5_xor!(ba, bb, bc, bd, be, f1, K0, w, dm, 15);
  back_5_xor!(ba, bb, bc, bd, be, f1, K0, w, dm, 10);
  back_5_xor!(ba, bb, bc, bd, be, f1, K0, w, dm, 5);
  back_5_xor!(ba, bb, bc, bd, be, f1, K0, w, dm, 0);

  add_state([ba, bb, bc, bd, be], [fa, fb, fc, fd, fe])
}

/// Format: Stevens sha1collisiondetection disturbance-vector XOR words for type I, `b = 0` (`k = 43..=52`).
const DM_1_0: [u32; 89] = [
  // Format: Stevens DM_1_0[0..4].
  0x0400_0010,
  0xe800_0000,
  0x0800_000c,
  0x1800_0000,
  // Format: Stevens DM_1_0[4..8].
  0xb800_000a,
  0xc800_0010,
  0x2c00_0010,
  0xf400_0014,
  // Format: Stevens DM_1_0[8..12].
  0xb400_0008,
  0x0800_0000,
  0x9800_000c,
  0xd800_0010,
  // Format: Stevens DM_1_0[12..16].
  0x0800_0010,
  0xb800_0010,
  0x9800_0000,
  0x6000_0000,
  // Format: Stevens DM_1_0[16..20].
  0x0000_0008,
  0xc000_0000,
  0x9000_0014,
  0x1000_0010,
  // Format: Stevens DM_1_0[20..24].
  0xb800_0014,
  0x2800_0000,
  0x2000_0010,
  0x4800_0000,
  // Format: Stevens DM_1_0[24..28].
  0x0800_0018,
  0x6000_0000,
  0x9000_0010,
  0xf000_0010,
  // Format: Stevens DM_1_0[28..32].
  0x9000_0008,
  0xc000_0000,
  0x9000_0010,
  0xf000_0010,
  // Format: Stevens DM_1_0[32..36].
  0xb000_0008,
  0x4000_0000,
  0x9000_0000,
  0xf000_0010,
  // Format: Stevens DM_1_0[36..40].
  0x9000_0018,
  0x6000_0000,
  0x9000_0010,
  0x9000_0010,
  // Format: Stevens DM_1_0[40..44].
  0x9000_0000,
  0x8000_0000,
  0x0000_0010,
  0xa000_0000,
  // Format: Stevens DM_1_0[44..48].
  0x2000_0000,
  0xa000_0000,
  0x2000_0010,
  0x0000_0000,
  // Format: Stevens DM_1_0[48..52].
  0x2000_0010,
  0x2000_0000,
  0x0000_0010,
  0x2000_0000,
  // Format: Stevens DM_1_0[52..56].
  0x0000_0010,
  0xa000_0000,
  0x0000_0000,
  0x2000_0000,
  // Format: Stevens DM_1_0[56..60].
  0x2000_0000,
  0x0000_0000,
  0x0000_0000,
  0x0000_0000,
  // Format: Stevens DM_1_0[60..64].
  0x0000_0000,
  0x0000_0000,
  0x0000_0000,
  0x0000_0000,
  // Format: Stevens DM_1_0[64..68].
  0x0000_0000,
  0x0000_0000,
  0x0000_0000,
  0x0000_0001,
  // Format: Stevens DM_1_0[68..72].
  0x0000_0020,
  0x0000_0001,
  0x4000_0002,
  0x4000_0040,
  // Format: Stevens DM_1_0[72..76].
  0x4000_0002,
  0x8000_0004,
  0x8000_0080,
  0x8000_0006,
  // Format: Stevens DM_1_0[76..80].
  0x0000_0049,
  0x0000_0103,
  0x8000_0009,
  0x8000_0012,
  // Format: Stevens DM_1_0[80..84].
  0x8000_0202,
  0x0000_0018,
  0x0000_0164,
  0x0000_0408,
  // Format: Stevens DM_1_0[84..88].
  0x8000_00e6,
  0x8000_004c,
  0x0000_0803,
  0x8000_0161,
  // Format: Stevens DM_1_0[88..89].
  0x8000_0599,
];

/// Format: Stevens sha1collisiondetection disturbance-vector XOR words for type I, `b = 2` (`k = 46..=51`).
const DM_1_2: [u32; 85] = [
  // Format: Stevens DM_1_2[0..4].
  0xa000_0003,
  0x2000_0030,
  0x6000_0000,
  0xe000_002a,
  // Format: Stevens DM_1_2[4..8].
  0x2000_0043,
  0xb000_0040,
  0xd000_0053,
  0xd000_0022,
  // Format: Stevens DM_1_2[8..12].
  0x2000_0000,
  0x6000_0032,
  0x6000_0043,
  0x2000_0040,
  // Format: Stevens DM_1_2[12..16].
  0xe000_0042,
  0x6000_0002,
  0x8000_0001,
  0x0000_0020,
  // Format: Stevens DM_1_2[16..20].
  0x0000_0003,
  0x4000_0052,
  0x4000_0040,
  0xe000_0052,
  // Format: Stevens DM_1_2[20..24].
  0xa000_0000,
  0x8000_0040,
  0x2000_0001,
  0x2000_0060,
  // Format: Stevens DM_1_2[24..28].
  0x8000_0001,
  0x4000_0042,
  0xc000_0043,
  0x4000_0022,
  // Format: Stevens DM_1_2[28..32].
  0x0000_0003,
  0x4000_0042,
  0xc000_0043,
  0xc000_0022,
  // Format: Stevens DM_1_2[32..36].
  0x0000_0001,
  0x4000_0002,
  0xc000_0043,
  0x4000_0062,
  // Format: Stevens DM_1_2[36..40].
  0x8000_0001,
  0x4000_0042,
  0x4000_0042,
  0x4000_0002,
  // Format: Stevens DM_1_2[40..44].
  0x0000_0002,
  0x0000_0040,
  0x8000_0002,
  0x8000_0000,
  // Format: Stevens DM_1_2[44..48].
  0x8000_0002,
  0x8000_0040,
  0x0000_0000,
  0x8000_0040,
  // Format: Stevens DM_1_2[48..52].
  0x8000_0000,
  0x0000_0040,
  0x8000_0000,
  0x0000_0040,
  // Format: Stevens DM_1_2[52..56].
  0x8000_0002,
  0x0000_0000,
  0x8000_0000,
  0x8000_0000,
  // Format: Stevens DM_1_2[56..60].
  0x0000_0000,
  0x0000_0000,
  0x0000_0000,
  0x0000_0000,
  // Format: Stevens DM_1_2[60..64].
  0x0000_0000,
  0x0000_0000,
  0x0000_0000,
  0x0000_0000,
  // Format: Stevens DM_1_2[64..68].
  0x0000_0000,
  0x0000_0000,
  0x0000_0004,
  0x0000_0080,
  // Format: Stevens DM_1_2[68..72].
  0x0000_0004,
  0x0000_0009,
  0x0000_0101,
  0x0000_0009,
  // Format: Stevens DM_1_2[72..76].
  0x0000_0012,
  0x0000_0202,
  0x0000_001a,
  0x0000_0124,
  // Format: Stevens DM_1_2[76..80].
  0x0000_040c,
  0x0000_0026,
  0x0000_004a,
  0x0000_080a,
  // Format: Stevens DM_1_2[80..84].
  0x0000_0060,
  0x0000_0590,
  0x0000_1020,
  0x0000_039a,
  // Format: Stevens DM_1_2[84..85].
  0x0000_0132,
];

/// Format: Stevens sha1collisiondetection disturbance-vector XOR words for type II, `b = 0` (`k = 45..=56`).
const DM_2_0: [u32; 91] = [
  // Format: Stevens DM_2_0[0..4].
  0x2600_001a,
  0x0000_0010,
  0x0400_001c,
  0xcc00_0014,
  // Format: Stevens DM_2_0[4..8].
  0x0c00_0002,
  0xc000_0010,
  0xb400_001c,
  0x3c00_0004,
  // Format: Stevens DM_2_0[8..12].
  0xbc00_001a,
  0x2000_0010,
  0x2400_001c,
  0xec00_0014,
  // Format: Stevens DM_2_0[12..16].
  0x0c00_0002,
  0xc000_0010,
  0xb400_001c,
  0x2c00_0004,
  // Format: Stevens DM_2_0[16..20].
  0xbc00_0018,
  0xb000_0010,
  0x0000_000c,
  0xb800_0010,
  // Format: Stevens DM_2_0[20..24].
  0x0800_0018,
  0x7800_0010,
  0x0800_0014,
  0x7000_0010,
  // Format: Stevens DM_2_0[24..28].
  0xb800_001c,
  0xe800_0000,
  0xb000_0004,
  0x5800_0010,
  // Format: Stevens DM_2_0[28..32].
  0xb000_000c,
  0x4800_0000,
  0xb000_0000,
  0xb800_0010,
  // Format: Stevens DM_2_0[32..36].
  0x9800_0010,
  0xa000_0000,
  0x0000_0000,
  0x0000_0000,
  // Format: Stevens DM_2_0[36..40].
  0x2000_0000,
  0x8000_0000,
  0x0000_0010,
  0x0000_0000,
  // Format: Stevens DM_2_0[40..44].
  0x2000_0010,
  0x2000_0000,
  0x0000_0010,
  0x6000_0000,
  // Format: Stevens DM_2_0[44..48].
  0x0000_0018,
  0xe000_0000,
  0x9000_0000,
  0x3000_0010,
  // Format: Stevens DM_2_0[48..52].
  0xb000_0000,
  0x2000_0000,
  0x2000_0000,
  0xa000_0000,
  // Format: Stevens DM_2_0[52..56].
  0x0000_0010,
  0x8000_0000,
  0x2000_0000,
  0x2000_0000,
  // Format: Stevens DM_2_0[56..60].
  0x2000_0000,
  0x8000_0000,
  0x0000_0010,
  0x0000_0000,
  // Format: Stevens DM_2_0[60..64].
  0x2000_0010,
  0xa000_0000,
  0x0000_0000,
  0x2000_0000,
  // Format: Stevens DM_2_0[64..68].
  0x2000_0000,
  0x0000_0000,
  0x0000_0000,
  0x0000_0000,
  // Format: Stevens DM_2_0[68..72].
  0x0000_0000,
  0x0000_0000,
  0x0000_0000,
  0x0000_0001,
  // Format: Stevens DM_2_0[72..76].
  0x0000_0020,
  0x0000_0001,
  0x4000_0002,
  0x4000_0041,
  // Format: Stevens DM_2_0[76..80].
  0x4000_0022,
  0x8000_0005,
  0xc000_0082,
  0xc000_0046,
  // Format: Stevens DM_2_0[80..84].
  0x4000_004b,
  0x8000_0107,
  0x0000_0089,
  0x0000_0014,
  // Format: Stevens DM_2_0[84..88].
  0x8000_024b,
  0x0000_011b,
  0x8000_016d,
  0x8000_041a,
  // Format: Stevens DM_2_0[88..91].
  0x0000_02e4,
  0x8000_0054,
  0x0000_0967,
];

/// Format: Stevens sha1collisiondetection disturbance-vector XOR words for type II, `b = 2` (`k = 46, 49..=51`).
const DM_2_2: [u32; 85] = [
  // Format: Stevens DM_2_2[0..4].
  0x0000_0043,
  0xd000_0072,
  0xf000_0010,
  0xf000_006a,
  // Format: Stevens DM_2_2[4..8].
  0x8000_0040,
  0x9000_0070,
  0xb000_0053,
  0x3000_0008,
  // Format: Stevens DM_2_2[8..12].
  0x0000_0043,
  0xd000_0072,
  0xb000_0010,
  0xf000_0062,
  // Format: Stevens DM_2_2[12..16].
  0xc000_0042,
  0x0000_0030,
  0xe000_0042,
  0x2000_0060,
  // Format: Stevens DM_2_2[16..20].
  0xe000_0041,
  0x2000_0050,
  0xc000_0041,
  0xe000_0072,
  // Format: Stevens DM_2_2[20..24].
  0xa000_0003,
  0xc000_0012,
  0x6000_0041,
  0xc000_0032,
  // Format: Stevens DM_2_2[24..28].
  0x2000_0001,
  0xc000_0002,
  0xe000_0042,
  0x6000_0042,
  // Format: Stevens DM_2_2[28..32].
  0x8000_0002,
  0x0000_0000,
  0x0000_0000,
  0x8000_0000,
  // Format: Stevens DM_2_2[32..36].
  0x0000_0002,
  0x0000_0040,
  0x0000_0000,
  0x8000_0040,
  // Format: Stevens DM_2_2[36..40].
  0x8000_0000,
  0x0000_0040,
  0x8000_0001,
  0x0000_0060,
  // Format: Stevens DM_2_2[40..44].
  0x8000_0003,
  0x4000_0002,
  0xc000_0040,
  0xc000_0002,
  // Format: Stevens DM_2_2[44..48].
  0x8000_0000,
  0x8000_0000,
  0x8000_0002,
  0x0000_0040,
  // Format: Stevens DM_2_2[48..52].
  0x0000_0002,
  0x8000_0000,
  0x8000_0000,
  0x8000_0000,
  // Format: Stevens DM_2_2[52..56].
  0x0000_0002,
  0x0000_0040,
  0x0000_0000,
  0x8000_0040,
  // Format: Stevens DM_2_2[56..60].
  0x8000_0002,
  0x0000_0000,
  0x8000_0000,
  0x8000_0000,
  // Format: Stevens DM_2_2[60..64].
  0x0000_0000,
  0x0000_0000,
  0x0000_0000,
  0x0000_0000,
  // Format: Stevens DM_2_2[64..68].
  0x0000_0000,
  0x0000_0000,
  0x0000_0004,
  0x0000_0080,
  // Format: Stevens DM_2_2[68..72].
  0x0000_0004,
  0x0000_0009,
  0x0000_0105,
  0x0000_0089,
  // Format: Stevens DM_2_2[72..76].
  0x0000_0016,
  0x0000_020b,
  0x0000_011b,
  0x0000_012d,
  // Format: Stevens DM_2_2[76..80].
  0x0000_041e,
  0x0000_0224,
  0x0000_0050,
  0x0000_092e,
  // Format: Stevens DM_2_2[80..84].
  0x0000_046c,
  0x0000_05b6,
  0x0000_106a,
  0x0000_0b90,
  // Format: Stevens DM_2_2[84..85].
  0x0000_0152,
];

/// Constructs a [`Dv`] descriptor concisely so each table row fits on one formatted line.
const fn dv(group: Group, offset: usize, test_step: TestStep) -> Dv {
  Dv {
    group,
    offset,
    test_step,
  }
}

/// Format: Marc Stevens's 32 SHA-1 disturbance vectors, indexed by `ubc_mask` bit position (`0..32`).
const DVS: [Dv; 32] = [
  // Format: Stevens disturbance-vector table (bits 0..=3).
  dv(Group::G1_0, 9, TestStep::T58),
  dv(Group::G1_0, 8, TestStep::T58),
  dv(Group::G1_0, 7, TestStep::T58),
  dv(Group::G1_0, 6, TestStep::T58),
  // Format: Stevens disturbance-vector table (bits 4..=7).
  dv(Group::G1_2, 5, TestStep::T58),
  dv(Group::G1_0, 5, TestStep::T58),
  dv(Group::G1_2, 4, TestStep::T58),
  dv(Group::G1_0, 4, TestStep::T58),
  // Format: Stevens disturbance-vector table (bits 8..=11).
  dv(Group::G1_2, 3, TestStep::T58),
  dv(Group::G1_0, 3, TestStep::T58),
  dv(Group::G1_2, 2, TestStep::T58),
  dv(Group::G1_0, 2, TestStep::T65),
  // Format: Stevens disturbance-vector table (bits 12..=15).
  dv(Group::G1_2, 1, TestStep::T65),
  dv(Group::G1_0, 1, TestStep::T65),
  dv(Group::G1_2, 0, TestStep::T65),
  dv(Group::G1_0, 0, TestStep::T65),
  // Format: Stevens disturbance-vector table (bits 16..=19).
  dv(Group::G2_0, 11, TestStep::T58),
  dv(Group::G2_0, 10, TestStep::T58),
  dv(Group::G2_2, 5, TestStep::T58),
  dv(Group::G2_0, 9, TestStep::T58),
  // Format: Stevens disturbance-vector table (bits 20..=23).
  dv(Group::G2_0, 8, TestStep::T58),
  dv(Group::G2_0, 7, TestStep::T58),
  dv(Group::G2_2, 2, TestStep::T58),
  dv(Group::G2_0, 6, TestStep::T65),
  // Format: Stevens disturbance-vector table (bits 24..=27).
  dv(Group::G2_2, 1, TestStep::T65),
  dv(Group::G2_0, 5, TestStep::T65),
  dv(Group::G2_2, 0, TestStep::T65),
  dv(Group::G2_0, 4, TestStep::T65),
  // Format: Stevens disturbance-vector table (bits 28..=31).
  dv(Group::G2_0, 3, TestStep::T65),
  dv(Group::G2_0, 2, TestStep::T65),
  dv(Group::G2_0, 1, TestStep::T65),
  dv(Group::G2_0, 0, TestStep::T65),
];

/// Derived: compile-time proof that all 32 [`DVS`] entries yield exact 80-word [`Dv::dm_words`] windows.
const _ALL_DVS_IN_BOUNDS: [(); 1] = [(); {
  let mut remaining = DVS.as_slice();
  let mut ok = 1usize;
  while let Some((entry, rest)) = remaining.split_first() {
    if entry.dm_words().is_none() {
      ok = 0;
    }
    remaining = rest;
  }
  ok
}];
