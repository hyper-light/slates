//! Differential oracle, 32-DV table/UBC/recompression verification, SHAttered attack vectors, boundary lengths,
//! and non-vacuity tests for [`super`] (A-949).

use proptest::prelude::*;
use sha1_checked::{Digest, Sha1};

use super::{
  BLOCK_LEN, CollisionAttack, DIGEST_LEN, Hasher, OCTET_BLOCKS, bitslice, hash, oracle, recompress,
  ubc,
};

/// Format: first 320 bytes of Google/CWI's SHAttered PDF #1 (`git` t0013 / `hg` sha1dc collision prefix).
const SHATTERED_1: &[u8] = include_bytes!("../../../hg/fixtures/sha1dc/shattered-1.prefix.bin");

/// Format: first 320 bytes of Google/CWI's SHAttered PDF #2 (differs at bytes `192..320`, same plain SHA-1).
const SHATTERED_2: &[u8] = include_bytes!("../../../hg/fixtures/sha1dc/shattered-2.prefix.bin");

/// Oracle: RustCrypto's `sha1-checked` configured identically to git (`sha1dc_git.c`) and Mercurial 7.2
/// (`thirdparty/sha1dc/cext.c`): detection on, safe hash off.
fn sha1_checked_oracle(bytes: &[u8]) -> Result<[u8; DIGEST_LEN], CollisionAttack> {
  let mut state = Sha1::builder()
    .detect_collision(true)
    .safe_hash(false)
    .build();
  Digest::update(&mut state, bytes);
  let result = state.try_finalize();
  let mut sha1 = [0u8; DIGEST_LEN];
  sha1.copy_from_slice(result.hash());
  if result.has_collision() {
    Err(CollisionAttack { sha1 })
  } else {
    Ok(sha1)
  }
}

/// Deterministic SplitMix64 generator for reproducible random blocks and states.
struct SplitMix64(u64);

impl SplitMix64 {
  /// Advances the generator and returns the next 64-bit word.
  fn next_u64(&mut self) -> u64 {
    self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = self.0;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
  }

  /// Returns the low 32 bits of the next word.
  fn next_u32(&mut self) -> u32 {
    u32::try_from(self.next_u64() & 0xffff_ffff).unwrap_or(0)
  }

  /// Returns one pseudorandom 64-byte SHA-1 block.
  fn next_block(&mut self) -> [u8; BLOCK_LEN] {
    let mut block = [0u8; BLOCK_LEN];
    for chunk in block.as_chunks_mut::<8>().0 {
      *chunk = self.next_u64().to_le_bytes();
    }
    block
  }
}

/// Deterministic LCG byte generator for test vectors without truncation casts.
fn next_byte(seed: &mut u64) -> u8 {
  *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
  u8::try_from((*seed >> 33) & 0xff).unwrap_or(0)
}

/// Formats a 20-byte digest as lower-case hexadecimal.
fn to_hex(bytes: &[u8; DIGEST_LEN]) -> String {
  let mut out = String::with_capacity(DIGEST_LEN * 2);
  for byte in bytes {
    out.push_str(&format!("{byte:02x}"));
  }
  out
}

/// Checks both one-shot and 17-byte streamed hashing of `slice` against `sha1-checked`.
fn assert_matches_oracle(slice: &[u8]) {
  let expected = sha1_checked_oracle(slice);
  assert_eq!(
    hash(slice),
    expected,
    "one-shot mismatch at len {}",
    slice.len()
  );
  let mut streamed = Hasher::new();
  for piece in slice.chunks(17) {
    streamed.update(piece);
  }
  assert_eq!(
    streamed.finish(),
    expected,
    "streamed mismatch at len {}",
    slice.len()
  );
}

/// A-949 (golden + boundary lengths): do hash empty, FIPS 180-4 `"abc"`, and every byte length `0..=600` (crossing
/// 55/56/63/64/119/120/255/256/257/512 block and octet boundaries) both one-shot and streamed. Expect bit-for-bit
/// equality with `sha1-checked`.
#[test]
fn golden_and_boundary_lengths_match_oracle() {
  assert_eq!(
    to_hex(&hash(b"").unwrap()),
    "da39a3ee5e6b4b0d3255bfef95601890afd80709"
  );
  assert_eq!(
    to_hex(&hash(b"abc").unwrap()),
    "a9993e364706816aba3e25717850c26c9cd0d89d"
  );

  let mut buf = Vec::with_capacity(600);
  let mut seed: u64 = 0x51a7_e501_2026_1125;
  for _ in 0..600 {
    buf.push(next_byte(&mut seed));
  }
  for len in 0..=600 {
    assert_matches_oracle(&buf[..len]);
  }
}

/// A-949 (non-vacuity): do hash 4,096 pseudorandom blocks (256 KiB) plus a 512-byte tail-free octet input.
/// Expect the 64-block bit-sliced path (`bitslice_batches == 64`), the 8-lane SIMD octet path (`octet_batches == 1`
/// on 512 B), the hardware fast path (`fast_blocks > 3000`), and the Stevens recompression slow path
/// (`recompressed_blocks > 20`) all to execute and match `sha1-checked`.
#[test]
fn both_hardware_fast_path_and_recompression_path_execute() {
  let mut seed: u64 = 0x51a7_e501_2026_1125;
  let mut corpus = vec![0u8; 4096 * BLOCK_LEN];
  for byte in &mut corpus {
    *byte = next_byte(&mut seed);
  }
  let mut hasher = Hasher::new();
  hasher.update(&corpus);
  let fast = hasher.fast_blocks();
  let recomp = hasher.recompressed_blocks();
  let batches64 = hasher.bitslice_batches();
  assert_eq!(
    batches64, 64,
    "64-block bit-sliced path count mismatch: {batches64}"
  );
  assert!(fast > 3000, "hardware fast path did not fire: fast={fast}");
  assert!(
    recomp > 20,
    "recompression path did not fire: recomp={recomp}"
  );
  assert_eq!(hasher.finish(), sha1_checked_oracle(&corpus));

  let mut small = Hasher::new();
  small.update(&corpus[..512]);
  assert_eq!(small.octet_batches(), 1, "512 B must drive octet path");
  assert_eq!(
    small.bitslice_batches(),
    0,
    "512 B must not drive 64-block bit-sliced path"
  );
  assert_eq!(small.finish(), sha1_checked_oracle(&corpus[..512]));
}

/// Verifies `cut` triggers `expected_err` both one-shot and under prime chunk splits.
fn assert_shattered_cut(cut: &[u8], expected_err: CollisionAttack) {
  assert_eq!(hash(cut), Err(expected_err));
  for step in [1usize, 7, 31, 63, 64, 65, 192, 256] {
    let mut hasher = Hasher::new();
    for piece in cut.chunks(step) {
      hasher.update(piece);
    }
    assert_eq!(
      hasher.finish(),
      Err(expected_err),
      "missed collision at step {step}"
    );
  }
}

/// A-949 (SHAttered attack vectors, git t0013 / hg sha1dc): do hash both SHAttered 320-byte prefixes across
/// alignments and all-zero dense-UBC blocks. Expect `Err(CollisionAttack)` carrying the exact plain SHA-1 digest
/// `f92d74e3…`, and `Ok` for the 192-byte shared prefix before the colliding blocks.
#[test]
fn shattered_pair_detected_across_all_alignments() {
  assert_ne!(SHATTERED_1, SHATTERED_2);

  let expected_err = sha1_checked_oracle(SHATTERED_1).unwrap_err();
  assert_eq!(
    to_hex(&expected_err.sha1),
    "f92d74e3874587aaf443d1db961d4e26dde13e9c"
  );
  assert_eq!(sha1_checked_oracle(SHATTERED_2), Err(expected_err));
  assert_shattered_cut(SHATTERED_1, expected_err);
  assert_shattered_cut(SHATTERED_2, expected_err);

  assert_eq!(
    hash(&SHATTERED_1[..192]),
    sha1_checked_oracle(&SHATTERED_1[..192])
  );
  assert!(hash(&SHATTERED_1[..192]).is_ok());

  let zeros = [0u8; 640];
  assert_eq!(hash(&zeros), sha1_checked_oracle(&zeros));
}

/// Builds a `320 + suffix_len` colliding pair from `SHATTERED_1`/`SHATTERED_2` and asserts both trigger
/// `CollisionAttack` through the 8-lane SIMD octet path.
fn assert_shattered_octet_collision(suffix_len: usize) {
  let mut suffix = vec![0u8; suffix_len];
  let mut seed: u64 = 0x2026_1125_54a7_7e01;
  for byte in &mut suffix {
    *byte = next_byte(&mut seed);
  }

  let mut msg_1 = Vec::with_capacity(SHATTERED_1.len() + suffix_len);
  msg_1.extend_from_slice(SHATTERED_1);
  msg_1.extend_from_slice(&suffix);

  let mut msg_2 = Vec::with_capacity(SHATTERED_2.len() + suffix_len);
  msg_2.extend_from_slice(SHATTERED_2);
  msg_2.extend_from_slice(&suffix);

  assert!(msg_1.len() >= OCTET_BLOCKS * BLOCK_LEN);
  assert_ne!(msg_1, msg_2);

  let expected = sha1_checked_oracle(&msg_1).unwrap_err();
  assert_eq!(sha1_checked_oracle(&msg_2), Err(expected));

  for msg in [&msg_1, &msg_2] {
    let mut hasher = Hasher::new();
    hasher.update(msg);
    let octets = hasher.octet_batches();
    let fast = hasher.fast_blocks();
    let recomp = hasher.recompressed_blocks();
    assert_eq!(hasher.finish(), Err(expected));
    assert!(octets >= 1, "octet path did not fire for len {}", msg.len());
    assert!(fast > 0, "hardware fast path did not fire");
    assert!(recomp > 0, "recompression slow path did not fire");
  }
}

/// A-949 (SHAttered `>= 512` bytes on 8-lane SIMD path): do extend both SHAttered prefixes with identical suffixes
/// to 576 bytes (1 full octet + 1 trailing block) and 1,024 bytes (2 full octets, 0 trailing blocks) so the colliding
/// blocks at bytes `192..320` execute inside `process_octets` / `ubc::check_octet`. Expect `Err(CollisionAttack)`
/// matching `sha1-checked` and non-vacuous execution of the octet, fast, and recompression paths.
#[test]
fn shattered_over_512_bytes_drives_octet_simd_path_and_detects_collision() {
  assert_shattered_octet_collision(256);
  assert_shattered_octet_collision(704);
}

/// A-949 (32-DV table oracle): do compare every one of the 32 compressed `DVS[0..32]` entries (`dm[80]` and test
/// step `58`/`65`) against the full reference `oracle::SHA1_DVS` table. Expect bit-for-bit equality on all 32 DVs.
#[test]
fn all_32_disturbance_vectors_match_reference_tables() {
  for (index, info) in oracle::SHA1_DVS.iter().enumerate() {
    assert_eq!(info.mask_bit, index);
    let (dm, step) = recompress::dv_entry(info.mask_bit).unwrap_or_else(|| {
      panic!(
        "missing DVS entry for bit {} (type {} K={} b={})",
        info.mask_bit, info.dv_type, info.dv_k, info.dv_b
      )
    });
    assert_eq!(
      step, info.test_step,
      "test step mismatch at bit {} (type {} K={} b={})",
      info.mask_bit, info.dv_type, info.dv_k, info.dv_b
    );
    assert_eq!(
      dm, &info.dm,
      "dm[80] mismatch at bit {} (type {} K={} b={})",
      info.mask_bit, info.dv_type, info.dv_k, info.dv_b
    );
  }
}

/// Builds the 1,026 structured UBC edge blocks: all-zero, all-0xff, every single-1-bit, and every single-0-bit block.
fn structured_edge_blocks() -> Vec<[u8; BLOCK_LEN]> {
  let mut blocks = Vec::with_capacity(2 + 2 * 512);
  blocks.push([0u8; BLOCK_LEN]);
  blocks.push([0xffu8; BLOCK_LEN]);
  for bit in 0..512usize {
    let mut one_hot = [0u8; BLOCK_LEN];
    one_hot[bit / 8] = 0x80 >> (bit % 8);
    blocks.push(one_hot);
    let mut one_cold = [0xffu8; BLOCK_LEN];
    one_cold[bit / 8] ^= 0x80 >> (bit % 8);
    blocks.push(one_cold);
  }
  blocks
}

/// A-949 (full 32-bit UBC differential oracle): do compare `ubc::check_one` and `ubc::check_octet` bit-for-bit
/// against the independent reference `oracle::ubc_check` across all-zero, all-0xff, all 1,024 single-bit blocks, and
/// seeded random blocks until every one of the 32 disturbance-vector mask bits (`0..32`) has fired non-vacuously.
#[test]
fn ubc_one_and_octet_match_reference_oracle_covering_all_32_bits() {
  let mut rng = SplitMix64(0x5eed_0005_1dc0_2026);
  let mut structured = structured_edge_blocks().into_iter();
  let mut scratch = ubc::OctetScratch::new();
  let mut seen_bits: u32 = 0;
  let mut blocks_checked: u64 = 0;
  let min_blocks: u64 = 16_384;
  let max_blocks: u64 = 2_000_000;

  while blocks_checked < max_blocks && (blocks_checked < min_blocks || seen_bits != u32::MAX) {
    let mut octet = [[0u8; BLOCK_LEN]; OCTET_BLOCKS];
    for lane in &mut octet {
      *lane = structured.next().unwrap_or_else(|| rng.next_block());
    }
    let octet_masks = ubc::check_octet(&octet, &mut scratch);
    for (lane, block) in octet.iter().enumerate() {
      let ref_mask = oracle::ubc_check(&oracle::expand_ref(block));
      let one_mask = ubc::check_one(block);
      assert_eq!(
        one_mask, ref_mask,
        "check_one mismatch vs reference at block {blocks_checked} lane {lane}"
      );
      assert_eq!(
        octet_masks[lane], ref_mask,
        "check_octet mismatch vs reference at block {blocks_checked} lane {lane}"
      );
      seen_bits |= ref_mask;
      blocks_checked += 1;
    }
  }
  assert_eq!(
    seen_bits,
    u32::MAX,
    "not all 32 UBC mask bits fired within {blocks_checked} blocks: missing {:#010x}",
    !seen_bits
  );
}

/// A-949 (recompression identity & Miri scalar parity): do run unperturbed `recompress_58`, `recompress_65`,
/// `recompress::compress_block`, hardware `sha1::block_api::compress` (outside Miri), and `compress_and_check` with
/// all 32 DVs forced on seeded random `(ihv, block)` pairs. Expect every state to match `oracle::compress_ref` and
/// zero false-positive collisions.
#[test]
fn unperturbed_recompress_58_and_65_rebuild_post_compression_state() {
  let mut rng = SplitMix64(0x7e57_5865_c0de_2026);
  for step in 0..1024usize {
    let ihv = [
      rng.next_u32(),
      rng.next_u32(),
      rng.next_u32(),
      rng.next_u32(),
      rng.next_u32(),
    ];
    let block = rng.next_block();
    let mut expected = ihv;
    oracle::compress_ref(&mut expected, &block);

    let (compressed, r58, r65) = recompress::probe_unperturbed_recompress(ihv, &block);
    assert_eq!(
      compressed, expected,
      "compress_with_states mismatch at {step}"
    );
    assert_eq!(
      r58, expected,
      "unperturbed recompress_58 mismatch at {step}"
    );
    assert_eq!(
      r65, expected,
      "unperturbed recompress_65 mismatch at {step}"
    );

    let mut scalar = ihv;
    recompress::compress_block(&mut scalar, &block);
    assert_eq!(scalar, expected, "scalar compress_block mismatch at {step}");

    #[cfg(not(miri))]
    {
      let mut hardware = ihv;
      sha1::block_api::compress(&mut hardware, core::slice::from_ref(&block));
      assert_eq!(hardware, expected, "hardware compress mismatch at {step}");
    }

    if step < 256 {
      let mut checked = ihv;
      let hit = recompress::compress_and_check(&mut checked, &block, !0);
      assert!(!hit, "false-positive collision at step {step}");
      assert_eq!(
        checked, expected,
        "compress_and_check state mismatch at {step}"
      );
    }
  }
}

/// Verifies that `recompress::compress_and_check` evaluates every disturbance vector `0..32` on `(ihv, block)` and
/// produces the bit-for-bit identical candidate state as `oracle::reference_dv_candidate`.
fn assert_all_32_dvs_dispatched(step: usize, ihv: super::State, block: &[u8; BLOCK_LEN]) {
  let ref_states = oracle::compress_states_ref(ihv, block);
  let mut actual_ihv = ihv;
  let (hit, observed) = recompress::observe_dv_checks(|| {
    recompress::compress_and_check(&mut actual_ihv, block, u32::MAX)
  });
  assert!(!hit, "false-positive collision at step {step}");
  assert_eq!(actual_ihv, ref_states.ihv, "ihv mismatch at step {step}");
  assert_eq!(
    observed.len(),
    32,
    "expected 32 DV evaluations at step {step}, got {}",
    observed.len()
  );

  let mut seen_bits = 0u32;
  for &(bit, candidate) in &observed {
    assert!(bit < 32, "out-of-range DV bit {bit} at step {step}");
    seen_bits |= 1u32 << bit;
    let index = usize::try_from(bit).unwrap();
    let expected_candidate = oracle::reference_dv_candidate(
      index,
      &ref_states.w,
      &ref_states.state_58,
      &ref_states.state_65,
    );
    assert_eq!(
      candidate, expected_candidate,
      "DV bit {bit} candidate mismatch at step {step}"
    );
  }
  assert_eq!(
    seen_bits,
    u32::MAX,
    "missing DV bits at step {step}: {:#010x}",
    !seen_bits
  );
}

/// A-949 (32-DV `compress_and_check` dispatch oracle): do run `recompress::compress_and_check` with `ubc_mask = !0`
/// across seeded `(ihv, block)` pairs while observing every `(bit, candidate)` evaluated in the dispatch loop, and
/// cross-check SHAttered-1's colliding block against `oracle::reference_dv_candidate`. Expect all 32 bits `0..32` to
/// execute per block and every candidate to match the independent oracle bit-for-bit.
#[test]
fn compress_and_check_dispatches_all_32_disturbance_vectors_matching_oracle() {
  let mut rng = SplitMix64(0xd150_a7c4_32d0_2026);
  for step in 0..32usize {
    let ihv = [
      rng.next_u32(),
      rng.next_u32(),
      rng.next_u32(),
      rng.next_u32(),
      rng.next_u32(),
    ];
    let block = rng.next_block();
    assert_all_32_dvs_dispatched(step, ihv, &block);
  }

  let mut state = super::INITIAL_STATE;
  for block in SHATTERED_1[..256].as_chunks::<BLOCK_LEN>().0 {
    oracle::compress_ref(&mut state, block);
  }
  let colliding_block: &[u8; BLOCK_LEN] = SHATTERED_1[256..320].try_into().unwrap();
  let ref_states = oracle::compress_states_ref(state, colliding_block);
  assert_eq!(
    oracle::reference_dv_candidate(
      27,
      &ref_states.w,
      &ref_states.state_58,
      &ref_states.state_65
    ),
    ref_states.ihv,
    "oracle reference_dv_candidate did not match SHAttered-1 block 5 at bit 27"
  );
}

/// Independently pads `message` into 64-byte blocks per FIPS 180-4 §5.1.1.
fn oracle_padded_blocks(message: &[u8]) -> Vec<[u8; BLOCK_LEN]> {
  let mut padded = Vec::with_capacity(message.len() + 2 * BLOCK_LEN);
  padded.extend_from_slice(message);
  padded.push(0x80);
  while padded.len() % BLOCK_LEN != 56 {
    padded.push(0);
  }
  let bit_len = u64::try_from(message.len()).unwrap() * 8;
  padded.extend_from_slice(&bit_len.to_be_bytes());
  let (blocks, remainder) = padded.as_chunks::<BLOCK_LEN>();
  assert!(remainder.is_empty(), "padded message not block-aligned");
  blocks.to_vec()
}

/// Appends `(bit, candidate)` in ascending bit order for every bit set in `mask`.
fn append_expected_dv_candidates(
  ref_states: &oracle::RefStates,
  mut mask: u32,
  out: &mut Vec<(u32, super::State)>,
) {
  while mask != 0 {
    let bit = mask.trailing_zeros();
    mask &= mask.wrapping_sub(1);
    let index = usize::try_from(bit).unwrap();
    let candidate = oracle::reference_dv_candidate(
      index,
      &ref_states.w,
      &ref_states.state_58,
      &ref_states.state_65,
    );
    out.push((bit, candidate));
  }
}

/// Independently computes the FIPS 180-4 SHA-1 digest and the per-block `(bit, candidate)` checks
/// `oracle::ubc_check` triggers across all padded blocks of `message`.
fn oracle_expected_dv_checks(message: &[u8]) -> ([u8; DIGEST_LEN], Vec<Vec<(u32, super::State)>>) {
  let blocks = oracle_padded_blocks(message);
  let mut state = super::INITIAL_STATE;
  let mut expected = Vec::with_capacity(blocks.len());
  for block in &blocks {
    let ref_states = oracle::compress_states_ref(state, block);
    state = ref_states.ihv;
    let mask = oracle::ubc_check(&ref_states.w);
    let mut block_checks = Vec::new();
    append_expected_dv_candidates(&ref_states, mask, &mut block_checks);
    expected.push(block_checks);
  }
  let mut digest = [0u8; DIGEST_LEN];
  for (dst, word) in digest.as_chunks_mut::<4>().0.iter_mut().zip(state) {
    *dst = word.to_be_bytes();
  }
  (digest, expected)
}

/// Compares observed flat `(bit, candidate)` evaluations against per-block oracle expectations, enforcing block order,
/// candidate multiplicity, and exact candidate states while remaining independent of intra-block DV evaluation order.
fn dv_checks_match_per_block(
  observed: &[(u32, super::State)],
  expected_blocks: &[Vec<(u32, super::State)>],
) -> Result<(), String> {
  let expected_total: usize = expected_blocks.iter().map(Vec::len).sum();
  if observed.len() != expected_total {
    return Err(format!(
      "total DV check count mismatch: observed {}, expected {expected_total}",
      observed.len()
    ));
  }
  let mut offset = 0usize;
  for (block_index, expected) in expected_blocks.iter().enumerate() {
    if expected.is_empty() {
      continue;
    }
    let end = offset + expected.len();
    let mut got = observed[offset..end].to_vec();
    let mut want = expected.clone();
    got.sort_unstable();
    want.sort_unstable();
    if got != want {
      return Err(format!(
        "block {block_index} DV checks diverged: observed {got:?}, expected {want:?}"
      ));
    }
    offset = end;
  }
  Ok(())
}

/// Finds a deterministic seeded `tail_len`-byte message (`tail_len < BLOCK_LEN`) whose first FIPS 180-4 padding block
/// (`padded[0]`) triggers a non-zero `oracle::ubc_check` mask.
fn find_triggered_padding_message(tail_len: usize, seed: u64) -> Vec<u8> {
  let mut rng = SplitMix64(seed);
  for _ in 0..200_000usize {
    let block = rng.next_block();
    let candidate = &block[..tail_len];
    let padded = oracle_padded_blocks(candidate);
    if oracle::ubc_check(&oracle::expand_ref(&padded[0])) != 0 {
      return candidate.to_vec();
    }
  }
  panic!("failed to find triggered {tail_len}-byte padding block within 200_000 seeded blocks");
}

/// Verifies that a seeded `tail_len`-byte message whose padding block (`padded[0]`) has an explicitly asserted
/// non-zero `oracle::ubc_check` mask drives `Hasher::finish`'s padding recompression path matching the oracle.
fn assert_finish_padding_seam(tail_len: usize, expected_pad_blocks: usize, seed: u64) {
  let message = find_triggered_padding_message(tail_len, seed);
  let padded = oracle_padded_blocks(&message);
  assert_eq!(
    padded.len(),
    expected_pad_blocks,
    "unexpected padded block count for {tail_len}-byte message"
  );
  let pad_mask = oracle::ubc_check(&oracle::expand_ref(&padded[0]));
  assert_ne!(
    pad_mask, 0,
    "padding block for {tail_len}-byte message must have a non-zero UBC mask"
  );

  let (expected_digest, expected_blocks) = oracle_expected_dv_checks(&message);
  let (result, observed) = recompress::observe_dv_checks(|| hash(&message));
  assert_eq!(result, Ok(expected_digest));
  assert!(
    observed.len() >= usize::try_from(pad_mask.count_ones()).unwrap(),
    "padding block ({tail_len} bytes) dispatched fewer DV checks than its UBC mask"
  );
  dv_checks_match_per_block(&observed, &expected_blocks).unwrap_or_else(|reason| {
    panic!("padding block ({tail_len} bytes) DV checks diverged from oracle: {reason}");
  });
}

/// Builds a deterministic seeded corpus (~4,096 blocks plus any missing rare-bit blocks and an unaligned 29-byte tail)
/// guaranteeing every one of the 32 Stevens DV bits triggers at least once across the corpus.
fn build_full_32_bit_seam_corpus() -> Vec<u8> {
  let mut rng = SplitMix64(0x5ea3_0001_51dc_2026);
  let mut corpus = Vec::with_capacity(4_128 * BLOCK_LEN);
  let mut seen_bits = 0u32;
  for _ in 0..4_096usize {
    let block = rng.next_block();
    seen_bits |= oracle::ubc_check(&oracle::expand_ref(&block));
    corpus.extend_from_slice(&block);
  }
  let mut scanned = 0u64;
  while seen_bits != u32::MAX && scanned < 2_000_000 {
    let block = rng.next_block();
    let mask = oracle::ubc_check(&oracle::expand_ref(&block));
    if mask & !seen_bits != 0 {
      corpus.extend_from_slice(&block);
      seen_bits |= mask;
    }
    scanned += 1;
  }
  assert_eq!(
    seen_bits,
    u32::MAX,
    "corpus failed to cover all 32 DV bits: missing {:#010x}",
    !seen_bits
  );
  let tail = rng.next_block();
  corpus.extend_from_slice(&tail[..29]);
  corpus
}

/// A-949 (public `Hasher -> process_triggered` 32-DV seam oracle): do stream a seeded ~262 KiB corpus covering all 32
/// Stevens DV bits through public `Hasher::update`/`finish` in odd chunk splits driving the 8-lane octet, mixed-octet,
/// trailing, and single-block stitch paths, plus seeded 55-byte (single final padding block, tail < 56 bytes) and
/// 60-byte (overflow padding block, tail 56..63 bytes) messages whose `oracle::ubc_check` padding masks are explicitly
/// asserted non-zero, all under `recompress::observe_dv_checks`. Expect exact digests, non-vacuous execution of every
/// path and all 32 DV bits (`distinct_bits == u32::MAX`), and per-block equality with the independent FIPS 180-4 /
/// 32-DV oracle (preserving block order, multiplicity, and exact candidate states while remaining independent of
/// intra-block DV evaluation order).
#[test]
fn hasher_public_seam_dispatches_all_32_dvs_matching_oracle() {
  let corpus = build_full_32_bit_seam_corpus();
  let (expected_digest, expected_blocks) = oracle_expected_dv_checks(&corpus);
  assert!(
    expected_blocks.iter().any(|block| block.len() >= 2),
    "corpus must include multi-DV blocks so per-block comparison is non-vacuous"
  );
  let splits = [13usize, 73, 199, 577, 1_117, 1_613];

  let ((result, octets, fast, recomp), observed) = recompress::observe_dv_checks(|| {
    let mut hasher = Hasher::new();
    let mut pos = 0usize;
    let mut split_idx = 0usize;
    while pos < corpus.len() {
      let step = splits[split_idx % splits.len()];
      let end = pos.saturating_add(step).min(corpus.len());
      hasher.update(&corpus[pos..end]);
      pos = end;
      split_idx += 1;
    }
    let octets = hasher.octet_batches();
    let fast = hasher.fast_blocks();
    let recomp = hasher.recompressed_blocks();
    (hasher.finish(), octets, fast, recomp)
  });

  assert!(octets > 0, "8-lane octet path did not fire");
  assert!(fast > 0, "hardware fast path did not fire");
  assert!(recomp > 0, "recompression slow path did not fire");
  assert_eq!(result, Ok(expected_digest));
  assert!(!observed.is_empty(), "observer recorded zero DV checks");
  dv_checks_match_per_block(&observed, &expected_blocks).unwrap_or_else(|reason| {
    panic!("public Hasher seam DV checks diverged from independent oracle: {reason}");
  });
  let distinct_bits = observed
    .iter()
    .fold(0u32, |acc, &(bit, _)| acc | (1u32 << bit));
  assert_eq!(
    distinct_bits,
    u32::MAX,
    "not all 32 DV bits executed through public Hasher seam: missing {:#010x}",
    !distinct_bits
  );

  assert_finish_padding_seam(55, 1, 0x0bad_5eed_0000_0055);
  assert_finish_padding_seam(60, 2, 0x0bad_5eed_0000_0060);
}

proptest! {
  #![proptest_config(slates_test_seeds::unseeded(proptest::test_runner::Config::default()))]

  /// A-949 (differential oracle): do hash any byte sequence in arbitrary chunk splits through `Hasher` and through
  /// `sha1-checked`. Expect identical digest and collision verdict every time.
  #[test]
  fn arbitrary_inputs_and_splits_match_sha1_checked(
    data in proptest::collection::vec(any::<u8>(), 0..1024),
    splits in proptest::collection::vec(1usize..128, 1..16),
  ) {
    let expected = sha1_checked_oracle(&data);
    prop_assert_eq!(hash(&data), expected);

    let mut streamed = Hasher::new();
    let mut pos = 0usize;
    let mut idx = 0usize;
    while pos < data.len() {
      let step = splits[idx % splits.len()];
      let end = pos.saturating_add(step).min(data.len());
      streamed.update(&data[pos..end]);
      pos = end;
      idx += 1;
    }
    prop_assert_eq!(streamed.finish(), expected);
  }
}

proptest! {
  // Derived: 32 cases keep `cargo test` sub-second while exercising single-chunk (4 KiB), double-chunk (8 KiB),
  // triple-chunk (12 KiB), unaligned, and tail splits across `process_bitsliced`, `process_octets`, and `check_one`,
  // while still honoring `PROPTEST_CASES` overrides through `slates_test_seeds::cases`.
  #![proptest_config(slates_test_seeds::unseeded(
    proptest::test_runner::Config::with_cases(slates_test_seeds::cases(32))
  ))]

  /// A-949 (differential oracle over `>= 4 KiB` bit-sliced inputs): do hash arbitrary `4,096..=12,288` byte inputs
  /// one-shot and across arbitrary split sizes `1..=5,000` through `Hasher` and `sha1-checked`. Expect identical
  /// digest and collision verdict every time and non-vacuous execution of `process_bitsliced`.
  #[test]
  fn arbitrary_bitslice_inputs_and_splits_match_sha1_checked(
    data in proptest::collection::vec(any::<u8>(), 4_096..=12_288),
    splits in proptest::collection::vec(1usize..=5_000, 1..16),
  ) {
    let expected = sha1_checked_oracle(&data);
    let mut oneshot = Hasher::new();
    oneshot.update(&data);
    prop_assert!(oneshot.bitslice_batches() >= 1);
    prop_assert_eq!(oneshot.finish(), expected);

    let mut streamed = Hasher::new();
    let mut pos = 0usize;
    let mut idx = 0usize;
    while pos < data.len() {
      let step = splits[idx % splits.len()];
      let end = pos.saturating_add(step).min(data.len());
      streamed.update(&data[pos..end]);
      pos = end;
      idx += 1;
    }
    prop_assert_eq!(streamed.finish(), expected);
  }
}

/// A-949 (64-block bit-sliced UBC oracle across all 64 lanes & all 32 DV bits): do compare `bitslice::check_64`
/// bit-for-bit against `oracle::ubc_check` across structured edge blocks and seeded random batches until every DV
/// bit `0..32` has fired at least once and every lane `0..64` has fired at least once.
#[test]
fn bitslice_64_matches_reference_oracle_across_all_32_dvs_and_64_lanes() {
  let mut rng = SplitMix64(0x64b1_751c_e026_1207);
  let mut structured = structured_edge_blocks().into_iter();
  let mut scratch = bitslice::BitSliceScratch::new();
  let mut seen_bits: u32 = 0;
  let mut seen_lanes: u64 = 0;
  let mut blocks_checked: u64 = 0;
  let min_blocks: u64 = 16_384;
  let max_blocks: u64 = 2_000_000;

  while blocks_checked < max_blocks
    && (blocks_checked < min_blocks || seen_bits != u32::MAX || seen_lanes != u64::MAX)
  {
    let mut batch = [[0u8; BLOCK_LEN]; bitslice::BITSLICE_BLOCKS];
    for slot in &mut batch {
      *slot = structured.next().unwrap_or_else(|| rng.next_block());
    }
    let (dv, any) = bitslice::check_64(&batch, &mut scratch);
    for (lane, block) in batch.iter().enumerate() {
      let ref_mask = oracle::ubc_check(&oracle::expand_ref(block));
      let lane_u32 = u32::try_from(lane).unwrap();
      let got_mask = bitslice::lane_mask(&dv, lane_u32);
      assert_eq!(
        got_mask, ref_mask,
        "bitslice check_64 mismatch at block {blocks_checked} lane {lane}"
      );
      let any_bit = ((any >> lane_u32) & 1) != 0;
      assert_eq!(
        any_bit,
        ref_mask != 0,
        "bitslice any_triggered mismatch at block {blocks_checked} lane {lane}"
      );
      seen_bits |= ref_mask;
      if ref_mask != 0 {
        seen_lanes |= 1u64 << lane_u32;
      }
      blocks_checked += 1;
    }
  }
  assert_eq!(seen_bits, u32::MAX, "missing DV bits: {:#010x}", !seen_bits);
  assert_eq!(
    seen_lanes,
    u64::MAX,
    "missing lane offsets: {:#018x}",
    !seen_lanes
  );
}

/// Verifies `slice` one-shot (checking exact non-vacuity batch & block counters) and across streaming chunk splits
/// against `sha1-checked`.
fn assert_boundary_slice(slice: &[u8]) {
  let expected = sha1_checked_oracle(slice);
  let mut oneshot = Hasher::new();
  oneshot.update(slice);

  let full_blocks = slice.len() / BLOCK_LEN;
  let want_batches64 = u64::try_from(full_blocks / bitslice::BITSLICE_BLOCKS).unwrap();
  let rem_blocks = full_blocks % bitslice::BITSLICE_BLOCKS;
  let want_octets = u64::try_from(rem_blocks / OCTET_BLOCKS).unwrap();
  assert_eq!(
    oneshot.bitslice_batches(),
    want_batches64,
    "bitslice batch count mismatch at len {}",
    slice.len()
  );
  assert_eq!(
    oneshot.octet_batches(),
    want_octets,
    "octet batch count mismatch at len {}",
    slice.len()
  );
  let padded_blocks = u64::try_from(oracle_padded_blocks(slice).len()).unwrap();
  let pre_finish_blocks = oneshot.fast_blocks() + oneshot.recompressed_blocks();
  assert_eq!(
    pre_finish_blocks,
    u64::try_from(full_blocks).unwrap(),
    "block accounting mismatch before finish at len {}",
    slice.len()
  );
  assert_eq!(
    oneshot.finish(),
    expected,
    "one-shot mismatch at len {}",
    slice.len()
  );
  assert!(padded_blocks > pre_finish_blocks);

  for step in [1usize, 63, 64, 65, 255, 513, 4_097] {
    let mut streamed = Hasher::new();
    for piece in slice.chunks(step) {
      streamed.update(piece);
    }
    assert_eq!(
      streamed.finish(),
      expected,
      "streamed mismatch at len {} step {step}",
      slice.len()
    );
  }
}

/// A-949 (multi-quad & multi-64-block boundary lengths + non-vacuity): do hash `256 B`, `512 B`,
/// `4,096 B ± {0, 1, 64} B`, `4,608 B`, `8,192 B ± {0, 1, 64} B`, and `16,384 B + 128 B` both one-shot and under
/// prime streaming splits. Expect bit-for-bit equality with `sha1-checked` and exact non-vacuity counts for
/// `bitslice_batches`, `octet_batches`, and total compressed blocks.
#[test]
fn multi_quad_and_64_block_boundaries_match_oracle_with_non_vacuity() {
  let max_len = 16_512usize;
  let mut buf = Vec::with_capacity(max_len);
  let mut seed: u64 = 0x4096_8192_2026_1207;
  for _ in 0..max_len {
    buf.push(next_byte(&mut seed));
  }
  let lengths = [
    256usize, 512, 4_032, 4_095, 4_096, 4_097, 4_160, 4_608, 8_128, 8_191, 8_192, 8_193, 8_256,
    16_384, 16_512,
  ];
  for len in lengths {
    assert_boundary_slice(&buf[..len]);
  }
}

/// Verifies a single colliding message triggers `expected` both one-shot (hitting `min_batches64` bit-sliced batches)
/// and across cross-boundary streaming chunk splits.
fn assert_shattered_bitslice_one(msg: &[u8], expected: CollisionAttack, min_batches64: u64) {
  let mut hasher = Hasher::new();
  hasher.update(msg);
  let batches64 = hasher.bitslice_batches();
  let fast = hasher.fast_blocks();
  let recomp = hasher.recompressed_blocks();
  assert_eq!(hasher.finish(), Err(expected));
  assert!(
    batches64 >= min_batches64,
    "bitslice path count {batches64} < {min_batches64} for len {}",
    msg.len()
  );
  assert!(fast > 0, "hardware fast path did not fire");
  assert!(recomp > 0, "recompression slow path did not fire");

  for step in [63usize, 513, 4_095, 4_097] {
    let mut streamed = Hasher::new();
    for piece in msg.chunks(step) {
      streamed.update(piece);
    }
    assert_eq!(
      streamed.finish(),
      Err(expected),
      "missed collision for len {} step {step}",
      msg.len()
    );
  }
}

/// Builds a `320 + suffix_len` colliding pair from `SHATTERED_1`/`SHATTERED_2` and asserts both trigger
/// `CollisionAttack` through `process_bitsliced` both one-shot and under cross-boundary streaming splits.
fn assert_shattered_bitslice_collision(total_len: usize, min_batches64: u64) {
  let suffix_len = total_len.saturating_sub(SHATTERED_1.len());
  let mut suffix = vec![0u8; suffix_len];
  let mut seed: u64 = 0x2026_1207_54a7_4096;
  for byte in &mut suffix {
    *byte = next_byte(&mut seed);
  }
  let mut msg_1 = Vec::with_capacity(total_len);
  msg_1.extend_from_slice(SHATTERED_1);
  msg_1.extend_from_slice(&suffix);
  let mut msg_2 = Vec::with_capacity(total_len);
  msg_2.extend_from_slice(SHATTERED_2);
  msg_2.extend_from_slice(&suffix);
  assert_ne!(msg_1, msg_2);

  let expected = sha1_checked_oracle(&msg_1).unwrap_err();
  assert_eq!(sha1_checked_oracle(&msg_2), Err(expected));
  assert_shattered_bitslice_one(&msg_1, expected, min_batches64);
  assert_shattered_bitslice_one(&msg_2, expected, min_batches64);
}

/// A-949 (SHAttered padded past 4 KiB & 8 KiB): do extend both SHAttered prefixes with identical suffixes to
/// `4,096 B`, `4,160 B`, `4,672 B`, `8,192 B`, and `8,256 B` so the colliding blocks execute inside
/// `process_bitsliced` (1 and 2 full 64-block chunks, with and without octet/trailing remainders). Expect
/// `Err(CollisionAttack)` matching `sha1-checked` and non-vacuous execution of every path.
#[test]
fn shattered_padded_past_4kib_and_8kib_detected_via_bitslice_path() {
  assert_shattered_bitslice_collision(4_096, 1);
  assert_shattered_bitslice_collision(4_160, 1);
  assert_shattered_bitslice_collision(4_672, 1);
  assert_shattered_bitslice_collision(8_192, 2);
  assert_shattered_bitslice_collision(8_256, 2);
}

/// Finds one clean block (`ubc_mask == 0`) and 32 witness blocks where witness `bit` has `(ubc_mask >> bit) & 1 == 1`.
fn find_clean_and_32_dv_witnesses() -> ([u8; BLOCK_LEN], [([u8; BLOCK_LEN], u32); 32]) {
  let mut rng = SplitMix64(0x32d7_0064_1a4e_2026);
  let mut clean = None;
  let mut witnesses: [Option<([u8; BLOCK_LEN], u32)>; 32] = [None; 32];
  let mut found_mask: u32 = 0;

  for _ in 0..2_000_000usize {
    if clean.is_some() && found_mask == u32::MAX {
      break;
    }
    let block = rng.next_block();
    let mask = oracle::ubc_check(&oracle::expand_ref(&block));
    if mask == 0 && clean.is_none() {
      clean = Some(block);
      continue;
    }
    let mut newly = mask & !found_mask;
    while newly != 0 {
      let bit = newly.trailing_zeros();
      newly &= newly.wrapping_sub(1);
      witnesses[usize::try_from(bit).unwrap()] = Some((block, mask));
      found_mask |= 1u32 << bit;
    }
  }
  assert_eq!(
    found_mask,
    u32::MAX,
    "missing DV witnesses: {:#010x}",
    !found_mask
  );
  let clean_block = clean.expect("clean block not found");
  let table = witnesses.map(|entry| entry.expect("witness missing"));
  (clean_block, table)
}

/// Places `witness` at every lane offset `0..64` inside a clean 64-block batch and asserts `bitslice::check_64`
/// reports `expected_mask` at that lane alone and zero at the other 63 lanes.
fn assert_witness_at_all_64_lanes(
  dv_bit: usize,
  clean: [u8; BLOCK_LEN],
  witness: [u8; BLOCK_LEN],
  expected_mask: u32,
  scratch: &mut bitslice::BitSliceScratch,
) {
  assert_ne!((expected_mask >> dv_bit) & 1, 0);
  for lane in 0..bitslice::BITSLICE_BLOCKS {
    let mut batch = [clean; bitslice::BITSLICE_BLOCKS];
    batch[lane] = witness;
    let (dv, any) = bitslice::check_64(&batch, scratch);
    let lane_u32 = u32::try_from(lane).unwrap();
    assert_eq!(
      any,
      1u64 << lane_u32,
      "unexpected any_triggered for DV bit {dv_bit} at lane {lane}"
    );
    assert_eq!(
      bitslice::lane_mask(&dv, lane_u32),
      expected_mask,
      "lane_mask mismatch for DV bit {dv_bit} at lane {lane}"
    );
  }
}

/// Builds a 140-block (`8,960 B`) multi-64-block message containing all 32 DV witnesses across two 64-block batches
/// plus a trailing octet and asserts public `Hasher` dispatches every DV bit matching the independent oracle.
fn assert_multi_64_block_public_dv_seam(
  clean: [u8; BLOCK_LEN],
  witnesses: &[([u8; BLOCK_LEN], u32); 32],
) {
  let mut msg = Vec::with_capacity(140 * BLOCK_LEN);
  for idx in 0..140usize {
    if idx < 32 {
      msg.extend_from_slice(&witnesses[idx].0);
    } else if (64..96).contains(&idx) {
      msg.extend_from_slice(&witnesses[idx - 64].0);
    } else {
      msg.extend_from_slice(&clean);
    }
  }
  let (expected_digest, expected_blocks) = oracle_expected_dv_checks(&msg);
  let ((result, batches64, octets, fast, recomp), observed) = recompress::observe_dv_checks(|| {
    let mut hasher = Hasher::new();
    hasher.update(&msg);
    let b64 = hasher.bitslice_batches();
    let oct = hasher.octet_batches();
    let fb = hasher.fast_blocks();
    let rc = hasher.recompressed_blocks();
    (hasher.finish(), b64, oct, fb, rc)
  });
  assert_eq!(result, Ok(expected_digest));
  assert_eq!(batches64, 2, "expected 2 full 64-block batches");
  assert_eq!(octets, 1, "expected 1 trailing 8-block octet");
  assert!(
    fast > 0 && recomp == 64,
    "unexpected fast={fast} recomp={recomp}"
  );
  dv_checks_match_per_block(&observed, &expected_blocks).unwrap();
  let distinct = observed
    .iter()
    .fold(0u32, |acc, &(bit, _)| acc | (1u32 << bit));
  assert_eq!(distinct, u32::MAX);
}

/// A-949 (exhaustive 32 DVs × 64 lane offsets): do place a witness block for every one of the 32 Stevens DV bits at
/// every single lane offset `0..64` (2,048 single-lane placements) inside a clean 64-block batch, verifying
/// `bitslice::check_64` produces the exact 32-bit `oracle::ubc_check` mask at that lane and zero at all other 63
/// lanes, and stream all 32 witnesses across a multi-64-block (> 8 KiB) message through public `Hasher` under
/// `observe_dv_checks`.
#[test]
fn all_32_dv_bits_detected_at_every_lane_offset_0_to_63() {
  let (clean, witnesses) = find_clean_and_32_dv_witnesses();
  let mut scratch = bitslice::BitSliceScratch::new();
  for (dv_bit, &(witness, expected_mask)) in witnesses.iter().enumerate() {
    assert_witness_at_all_64_lanes(dv_bit, clean, witness, expected_mask, &mut scratch);
  }
  assert_multi_64_block_public_dv_seam(clean, &witnesses);
}
